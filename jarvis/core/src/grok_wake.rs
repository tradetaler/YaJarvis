//! Слово «Грок» без отдельной модели: короткий кусок речи уходит в STT.
//! Штатная модель слышит только «Джарвис», поэтому её одного мало.

use crate::plugins::Host;
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use serde_json::json;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const RATE: usize = 16_000;
const MIN_MS: u32 = 280;
const MAX_MS: u32 = 8000;
const QUIET_MS: u32 = 340;

pub struct Ear {
    buf: VecDeque<i16>,
    voiced_ms: u32,
    quiet_ms: u32,
    hot: bool,
    busy_until: Instant,
}

impl Default for Ear {
    fn default() -> Self {
        Self {
            buf: VecDeque::with_capacity(RATE * 2),
            voiced_ms: 0,
            quiet_ms: 0,
            hot: false,
            busy_until: Instant::now(),
        }
    }
}

impl Ear {
    pub fn reset(&mut self) {
        self.voiced_ms = 0;
        self.quiet_ms = 0;
        self.hot = false;
    }

    /// Конец короткой фразы. None — ещё рано или это уже не слово, а речь.
    pub fn poll(&mut self, pcm: &[i16], now: Instant) -> Option<Vec<i16>> {
        if now < self.busy_until {
            return None;
        }
        let frame_ms = (pcm.len() * 1000 / RATE).max(1) as u32;
        let loud = voiced(pcm);
        for &s in pcm {
            self.buf.push_back(s);
        }
        while self.buf.len() > RATE * 9 {
            self.buf.pop_front();
        }
        if loud {
            self.voiced_ms = self.voiced_ms.saturating_add(frame_ms).min(MAX_MS + 400);
            self.quiet_ms = 0;
            self.hot = true;
            return None;
        }
        if !self.hot {
            return None;
        }
        self.quiet_ms = self.quiet_ms.saturating_add(frame_ms);
        if self.quiet_ms < QUIET_MS {
            return None;
        }
        let voiced = self.voiced_ms;
        self.reset();
        if !(MIN_MS..=MAX_MS).contains(&voiced) {
            return None;
        }
        self.busy_until = now + Duration::from_millis(600);
        let n = ((voiced + QUIET_MS) as usize * RATE / 1000).min(self.buf.len());
        Some(self.buf.iter().skip(self.buf.len() - n).copied().collect())
    }
}

#[derive(Debug)]
pub enum Heard {
    Ignore,
    Wake,
    Ask(String),
    /// Запрос до сервера не дошёл или сервер ответил ошибкой.
    Fail(String),
}

fn voiced(pcm: &[i16]) -> bool {
    // Один громкий щелчок не считается. 800 — речь на уже очищенном микрофоне станции,
    // 1400 её отсекал и запрос не уходил.
    pcm.iter().filter(|s| s.unsigned_abs() > 800).count() >= 4
}

/// `follow` — колонка уже услышала имя и ждёт сам вопрос.
pub fn interpret(text: &str, follow: bool) -> Heard {
    let t = crate::fastcmd::norm_text(text);
    if t.is_empty() {
        return Heard::Ignore;
    }
    let mut parts: Vec<&str> = t.split_whitespace().collect();
    while parts.first().is_some_and(|w| matches!(*w, "эй" | "слушай" | "ну" | "так")) {
        parts.remove(0);
    }
    let named = parts.first().is_some_and(|w| matches!(*w, "грок" | "grok" | "грокк" | "джарвис" | "жарвис" | "jarvis"));
    if named {
        parts.remove(0);
    } else if !follow {
        return Heard::Ignore;
    }
    if parts.is_empty() {
        if named || follow { Heard::Wake } else { Heard::Ignore }
    } else {
        Heard::Ask(parts.join(" "))
    }
}

/// Хватит ли уже ждать конец фразы после слова.
pub fn utterance_done(started: bool, quiet_for: Duration, waited: Duration) -> bool {
    if waited >= Duration::from_secs(12) {
        return true;
    }
    if started && quiet_for >= Duration::from_millis(650) {
        return true;
    }
    !started && waited >= Duration::from_millis(2200)
}

/// Голос готового файла. Неизвестное имя из других провайдеров заменяется на ara.
pub fn tts_voice(voice: &str) -> &'static str {
    match voice.trim().to_ascii_lowercase().as_str() {
        "eve" => "eve",
        "ara" => "ara",
        "leo" => "leo",
        "rex" => "rex",
        "sal" => "sal",
        "luna" => "luna",
        "iris" => "iris",
        "carina" => "carina",
        "zagan" => "zagan",
        _ => "ara",
    }
}

pub async fn hear(host: &Host, key: &str, pcm: &[i16], follow: bool) -> Heard {
    if key.is_empty() || pcm.len() < RATE / 5 {
        return Heard::Ignore;
    }
    let audio = B64.encode(wav_bytes(pcm));
    let Ok(provider) = host.provider("grok") else {
        log::info!("грок: нет подключения");
        return Heard::Ignore;
    };
    let response = match provider
        .request(
            "grok",
            json!({
                "op": "stt",
                "key": key,
                "model": "grok-voice-transcribe-2.0",
                "format": "wav",
                "language": "ru",
                "audio": audio
            }),
            Duration::from_secs(20),
        )
        .await
    {
        Ok(response) => response,
        Err(err) => {
            log::info!("грок: распознавание не ответило: {err}");
            return Heard::Fail(err);
        }
    };
    let text = response["text"]
        .as_str()
        .or_else(|| response["transcript"].as_str())
        .or_else(|| response.as_str())
        .unwrap_or("");
    if !text.is_empty() {
        log::info!("грок: распознано «{text}»");
    }
    let heard = interpret(text, follow);
    heard
}

pub fn wav_bytes(pcm: &[i16]) -> Vec<u8> {
    let data_len = pcm.len() * 2;
    let mut v = Vec::with_capacity(44 + data_len);
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&(36 + data_len as u32).to_le_bytes());
    v.extend_from_slice(b"WAVEfmt ");
    v.extend_from_slice(&16u32.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&16000u32.to_le_bytes());
    v.extend_from_slice(&32000u32.to_le_bytes());
    v.extend_from_slice(&2u16.to_le_bytes());
    v.extend_from_slice(&16u16.to_le_bytes());
    v.extend_from_slice(b"data");
    v.extend_from_slice(&(data_len as u32).to_le_bytes());
    for s in pcm {
        v.extend_from_slice(&s.to_le_bytes());
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn question_after_grok_is_asked_verbatim() {
        match interpret("Грок, какая погода", false) {
            Heard::Ask(q) => assert_eq!(q, "какая погода"),
            other => panic!("не вопрос: {other:?}"),
        }
        assert!(matches!(interpret("Грок", false), Heard::Wake));
        assert!(matches!(interpret("Grok", false), Heard::Wake));
        assert!(matches!(interpret("джарвис", false), Heard::Wake));
        match interpret("Джарвис, который час", false) {
            Heard::Ask(q) => assert_eq!(q, "который час"),
            other => panic!("не вопрос: {other:?}"),
        }
        match interpret("эй джарвис какая погода", false) {
            Heard::Ask(q) => assert_eq!(q, "какая погода"),
            other => panic!("не вопрос: {other:?}"),
        }
        assert!(matches!(interpret("громче", false), Heard::Ignore));
        match interpret("который час", true) {
            Heard::Ask(q) => assert_eq!(q, "который час"),
            other => panic!("не продолжение: {other:?}"),
        }
        assert!(matches!(interpret("который час", false), Heard::Ignore));
    }

    #[test]
    fn unknown_voice_falls_back_to_ara() {
        assert_eq!(tts_voice("Ara"), "ara");
        assert_eq!(tts_voice("alloy"), "ara");
        assert_eq!(tts_voice("eve"), "eve");
        assert_eq!(tts_voice(""), "ara");
    }

    #[test]
    fn quiet_room_does_not_capture() {
        let mut ear = Ear::default();
        let now = Instant::now();
        let noise = vec![300i16; 320];
        for i in 0..100 {
            assert!(ear.poll(&noise, now + Duration::from_millis(i * 20)).is_none());
        }
        for i in 0..40 {
            assert!(ear.poll(&[0; 320], now + Duration::from_millis(2000 + i * 20)).is_none());
        }
    }

    #[test]
    fn speech_after_a_pause_is_one_question() {
        assert!(!utterance_done(true, Duration::from_millis(200), Duration::from_secs(1)));
        assert!(utterance_done(true, Duration::from_millis(650), Duration::from_secs(2)));
        assert!(!utterance_done(false, Duration::from_secs(1), Duration::from_secs(1)));
        assert!(utterance_done(false, Duration::from_secs(2), Duration::from_millis(2200)));
        assert!(utterance_done(false, Duration::ZERO, Duration::from_secs(12)));
    }

    #[test]
    fn long_phrase_keeps_its_beginning() {
        let mut ear = Ear::default();
        let now = Instant::now();
        let frame = vec![4000i16; 320];
        for i in 0..200 {
            assert!(ear.poll(&frame, now + Duration::from_millis(i * 20)).is_none());
        }
        let mut got = None;
        for i in 0..40 {
            if let Some(clip) = ear.poll(&[0; 320], now + Duration::from_millis(4000 + i * 20)) {
                got = Some(clip);
                break;
            }
        }
        let clip = got.expect("фраза обрезана");
        assert!(clip.len() > 3 * RATE, "в распознавание ушло только {} сэмплов", clip.len());
    }

    #[test]
    fn quiet_station_speech_is_still_sent() {
        let mut ear = Ear::default();
        let now = Instant::now();
        let frame = vec![900i16; 320];
        for i in 0..30 {
            assert!(ear.poll(&frame, now + Duration::from_millis(i * 20)).is_none());
        }
        let mut got = None;
        for i in 0..30 {
            if let Some(clip) = ear.poll(&[0; 320], now + Duration::from_millis(600 + i * 20)) {
                got = Some(clip);
                break;
            }
        }
        assert!(got.is_some(), "речь тише 1400 не ушла на сервер");
        assert!(!voiced(&[300; 320]));
        assert!(voiced(&[900; 320]));
    }

    #[test]
    fn wav_header_matches_pcm16() {
        let wav = wav_bytes(&[1, -1, 2]);
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(wav.len(), 44 + 6);
    }
}
