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
const MIN_MS: u32 = 160;
const MAX_MS: u32 = 8000;
const QUIET_MS: u32 = 600;

pub struct Ear {
    buf: VecDeque<i16>,
    voiced_ms: u32,
    quiet_ms: u32,
    hot: bool,
    busy_until: Instant,
    /// Тихий фон. Слово «Грок» на станции часто тише флага `loud`, поэтому порог свой.
    floor: f32,
    raised: u32,
}

impl Default for Ear {
    fn default() -> Self {
        Self {
            buf: VecDeque::with_capacity(RATE * 2),
            voiced_ms: 0,
            quiet_ms: 0,
            hot: false,
            busy_until: Instant::now(),
            floor: 18.0,
            raised: 0,
        }
    }
}

impl Ear {
    /// Кольцо можно зажигать: это уже не щелчок, а начало слова.
    pub fn listening(&self) -> bool {
        self.hot && self.voiced_ms >= MIN_MS
    }

    pub fn reset(&mut self) {
        self.voiced_ms = 0;
        self.quiet_ms = 0;
        self.hot = false;
    }

    /// Конец короткой фразы. None — ещё рано.
    /// `loud` — кадр уже признан речью снаружи. На станции слово тише этого флага,
    /// поэтому свой порог над фоном тоже открывает фразу.
    pub fn poll(&mut self, pcm: &[i16], now: Instant, loud: bool) -> Option<Vec<i16>> {
        if now < self.busy_until {
            return None;
        }
        let frame_ms = (pcm.len() * 1000 / RATE).max(1) as u32;
        let mean = frame_mean(pcm);
        let thresh = (self.floor * 1.8).max(70.0);
        let speech = loud || mean > thresh;
        if speech {
            self.raised = self.raised.saturating_add(1);
            if self.raised > 80 {
                self.floor = (self.floor * 0.97 + mean * 0.03).clamp(8.0, 2000.0);
            }
        } else {
            self.raised = 0;
            self.floor = (self.floor * 0.9 + mean * 0.1).clamp(8.0, 2000.0);
        }
        push_raw(&mut self.buf, pcm);
        while self.buf.len() > RATE * 9 {
            self.buf.pop_front();
        }
        let force = self.hot && self.voiced_ms >= MAX_MS;
        if speech && !force {
            self.voiced_ms = self.voiced_ms.saturating_add(frame_ms).min(MAX_MS);
            self.quiet_ms = 0;
            self.hot = true;
            return None;
        }
        if !self.hot {
            return None;
        }
        if !force {
            self.quiet_ms = self.quiet_ms.saturating_add(frame_ms);
            if self.quiet_ms < QUIET_MS {
                return None;
            }
        }
        let voiced = self.voiced_ms;
        self.reset();
        if voiced < MIN_MS {
            return None;
        }
        self.busy_until = now + Duration::from_millis(600);
        let n = ((voiced + QUIET_MS) as usize * RATE / 1000).min(self.buf.len());
        Some(self.buf.iter().skip(self.buf.len() - n).copied().collect())
    }
}

fn frame_mean(pcm: &[i16]) -> f32 {
    if pcm.is_empty() {
        return 0.0;
    }
    pcm.iter().map(|sample| f32::from(sample.unsigned_abs())).sum::<f32>() / pcm.len() as f32
}

fn push_raw(buf: &mut VecDeque<i16>, pcm: &[i16]) {
    buf.extend(pcm.iter().copied());
}

#[derive(Debug)]
pub enum Heard {
    Ignore,
    Wake,
    Ask(String),
    /// Запрос до сервера не дошёл или сервер ответил ошибкой.
    Fail(String),
    /// Сервер ничего не разобрал. Короткий кусок ещё может быть словом «Грок».
    Empty,
    /// Это обращение к Алисе, не к Гроку.
    Alice,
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
    let named_at = parts.iter().take(3).position(|w| crate::fastcmd::grok_name(w));
    let for_alice = named_at.is_none()
        && parts.iter().take(4).any(|w| w.starts_with("алис"));
    if for_alice {
        return Heard::Alice;
    }
    if let Some(index) = named_at {
        parts.drain(..=index);
    } else if !follow {
        return Heard::Ignore;
    }
    if parts.is_empty() {
        if named_at.is_some() || follow { Heard::Wake } else { Heard::Ignore }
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
    !started && waited >= Duration::from_millis(4500)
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
    let peak = pcm.iter().map(|sample| sample.unsigned_abs()).max().unwrap_or(0);
    let speech = speech_for_stt(pcm);
    if key.is_empty() {
        return Heard::Fail("нет ключа".into());
    }
    if speech.len() < RATE / 5 {
        log::info!("грок: микрофон тихий, пик {peak}");
        if peak == 0 {
            return Heard::Fail(
                "микрофон выключен. Наверху колонки горит красная кнопка — нажмите её один раз, красный погаснет"
                    .into(),
            );
        }
        return Heard::Fail(format!("микрофон тихий, пик {peak}"));
    }
    let audio = B64.encode(wav_bytes(&speech));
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
    let text = transcript(&response);
    if text.is_empty() {
        log::info!(
            "грок: сервер вернул пусто, пик {peak}, {:.1} с",
            speech.len() as f32 / RATE as f32
        );
        return Heard::Empty;
    }
    log::info!("грок: распознано «{text}»");
    interpret(&text, follow)
}

/// Неразобранный кусок, который ещё можно склеить со следующей фразой.
pub struct WakeCarry {
    pub pcm: Vec<i16>,
    pub at: Instant,
}

impl Default for WakeCarry {
    fn default() -> Self {
        Self {
            pcm: Vec::new(),
            at: Instant::now(),
        }
    }
}

/// Короткий кусок перед паузой похож на одно слово «Грок», а не на шум или крик.
pub fn looks_like_name(pcm: &[i16]) -> bool {
    let secs = pcm.len() as f32 / RATE as f32;
    let peak = pcm.iter().map(|sample| sample.unsigned_abs()).max().unwrap_or(0);
    (0.25..1.4).contains(&secs) && (200..20_000).contains(&peak)
}

/// Склеить неразобранное имя со следующей фразой. Длиннее 8 секунд не держим.
pub fn join_wake_audio(previous: &[i16], next: &[i16]) -> Vec<i16> {
    let mut out = Vec::with_capacity(previous.len() + next.len());
    out.extend_from_slice(previous);
    out.extend_from_slice(next);
    if out.len() > RATE * 8 {
        out.split_off(out.len() - RATE * 8)
    } else {
        out
    }
}

fn transcript(response: &serde_json::Value) -> String {
    if let Some(text) = response["text"].as_str().map(str::trim).filter(|text| !text.is_empty()) {
        return text.to_string();
    }
    if let Some(text) = response["transcript"].as_str().map(str::trim).filter(|text| !text.is_empty()) {
        return text.to_string();
    }
    response["words"]
        .as_array()
        .map(|words| {
            words
                .iter()
                .filter_map(|word| word["text"].as_str())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default()
}

/// Тихий канал VQE поднимаем до нормальной громкости и отрезаем тишину по краям.
pub fn speech_for_stt(pcm: &[i16]) -> Vec<i16> {
    if pcm.len() < 160 {
        return Vec::new();
    }
    let mut hot: Vec<u32> = pcm
        .chunks(160)
        .map(|frame| frame.iter().map(|sample| u32::from(sample.unsigned_abs())).sum::<u32>() / frame.len() as u32)
        .filter(|level| *level >= 15)
        .collect();
    if hot.len() < 3 {
        return Vec::new();
    }
    let speech_level = hot.iter().copied().max().unwrap_or(1).max(1);
    let gain = (6_000.0 / speech_level as f32).clamp(1.0, 16.0);
    let boosted: Vec<i16> = pcm
        .iter()
        .map(|sample| ((*sample as f32) * gain).clamp(-32767.0, 32767.0) as i16)
        .collect();
    let thresh = 160u16;
    let Some(start) = boosted.iter().position(|sample| sample.unsigned_abs() > thresh) else {
        return Vec::new();
    };
    let end = boosted
        .iter()
        .rposition(|sample| sample.unsigned_abs() > thresh)
        .unwrap_or(start);
    let pad = RATE / 25;
    let from = start.saturating_sub(pad);
    let to = (end + 1 + pad).min(boosted.len());
    boosted[from..to].to_vec()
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
        assert!(matches!(interpret("грек, который час", false), Heard::Ask(_)));
        assert!(matches!(interpret("срок", false), Heard::Ignore));
        assert!(matches!(interpret("друг как дела", false), Heard::Ignore));
        assert!(matches!(interpret("джарвис", false), Heard::Ignore));
        assert!(matches!(interpret("Джарвис, который час", false), Heard::Ignore));
        match interpret("эй грок какая погода", false) {
            Heard::Ask(q) => assert_eq!(q, "какая погода"),
            other => panic!("не вопрос: {other:?}"),
        }
        assert!(matches!(interpret("алиса поставь музыку", false), Heard::Alice));
        assert!(matches!(interpret("алиса поставь музыку", true), Heard::Alice));
        assert!(matches!(interpret("громче", false), Heard::Ignore));
        match interpret("который час", true) {
            Heard::Ask(q) => assert_eq!(q, "который час"),
            other => panic!("не продолжение: {other:?}"),
        }
        assert!(matches!(interpret("который час", false), Heard::Ignore));
        match interpret("привет грок который час", false) {
            Heard::Ask(q) => assert_eq!(q, "который час"),
            other => panic!("имя не в первом слове: {other:?}"),
        }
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
        let noise = vec![12i16; 320];
        for i in 0..100 {
            assert!(ear.poll(&noise, now + Duration::from_millis(i * 20), false).is_none());
        }
        for i in 0..40 {
            assert!(ear.poll(&[0; 320], now + Duration::from_millis(2000 + i * 20), false).is_none());
        }
    }

    #[test]
    fn quiet_grok_without_loud_flag_is_sent() {
        let mut ear = Ear::default();
        let now = Instant::now();
        let frame = vec![120i16; 320];
        for i in 0..15 {
            assert!(ear.poll(&frame, now + Duration::from_millis(i * 20), false).is_none());
        }
        assert!(ear.listening());
        let mut got = None;
        for i in 0..30 {
            if let Some(clip) = ear.poll(&[0; 320], now + Duration::from_millis(300 + i * 20), false) {
                got = Some(clip);
                break;
            }
        }
        let clip = got.expect("тихое «Грок» не ушло на сервер");
        let peak = clip.iter().map(|sample| sample.unsigned_abs()).max().unwrap_or(0);
        assert!((100..400).contains(&peak), "тихое слово искажено усилением: {peak}");
    }

    #[test]
    fn speech_after_a_pause_is_one_question() {
        assert!(!utterance_done(true, Duration::from_millis(200), Duration::from_secs(1)));
        assert!(utterance_done(true, Duration::from_millis(650), Duration::from_secs(2)));
        assert!(!utterance_done(false, Duration::from_secs(1), Duration::from_secs(1)));
        assert!(utterance_done(false, Duration::from_secs(2), Duration::from_millis(4500)));
        assert!(utterance_done(false, Duration::ZERO, Duration::from_secs(12)));
    }

    #[test]
    fn quiet_station_speech_is_boosted_for_stt() {
        let mut pcm = vec![8i16; RATE];
        for sample in pcm.iter_mut().skip(RATE / 2).take(RATE / 4) {
            *sample = 90;
        }
        let speech = speech_for_stt(&pcm);
        assert!(speech.len() > RATE / 5, "речь обрезалась: {}", speech.len());
        let peak = speech.iter().map(|sample| sample.unsigned_abs()).max().unwrap_or(0);
        assert!(peak > 1000, "тихое слово не усилено: {peak}");
        assert!(speech_for_stt(&vec![10i16; RATE]).is_empty());
        let mut loud = vec![20i16; RATE * 2];
        for sample in loud.iter_mut().skip(RATE).take(RATE / 5) {
            *sample = 2500;
        }
        let kept = speech_for_stt(&loud);
        let kept_peak = kept.iter().map(|sample| sample.unsigned_abs()).max().unwrap_or(0);
        assert!((2000..16000).contains(&kept_peak), "громкое слово зашкалило: {kept_peak}");
    }

    #[test]
    fn long_phrase_keeps_its_beginning() {
        let mut ear = Ear::default();
        let now = Instant::now();
        let frame = vec![4000i16; 320];
        for i in 0..200 {
            assert!(ear.poll(&frame, now + Duration::from_millis(i * 20), true).is_none());
        }
        let mut got = None;
        for i in 0..40 {
            if let Some(clip) = ear.poll(&[0; 320], now + Duration::from_millis(4000 + i * 20), false) {
                got = Some(clip);
                break;
            }
        }
        let clip = got.expect("фраза обрезана");
        assert!(clip.len() > 3 * RATE, "в распознавание ушло только {} сэмплов", clip.len());
    }

    #[test]
    fn short_name_is_not_dropped() {
        let mut ear = Ear::default();
        let now = Instant::now();
        let frame = vec![2500i16; 320];
        for i in 0..10 {
            assert!(ear.poll(&frame, now + Duration::from_millis(i * 20), true).is_none());
        }
        assert!(ear.listening());
        let mut got = None;
        for i in 0..30 {
            if let Some(clip) = ear.poll(&[0; 320], now + Duration::from_millis(200 + i * 20), false) {
                got = Some(clip);
                break;
            }
        }
        assert!(got.is_some(), "короткое «Грок» не ушло на сервер");
    }

    #[test]
    fn quiet_station_speech_is_still_sent() {
        let mut ear = Ear::default();
        let now = Instant::now();
        let frame = vec![80i16; 320];
        for i in 0..30 {
            assert!(ear.poll(&frame, now + Duration::from_millis(i * 20), true).is_none());
        }
        let mut got = None;
        for i in 0..30 {
            if let Some(clip) = ear.poll(&[0; 320], now + Duration::from_millis(600 + i * 20), false) {
                got = Some(clip);
                break;
            }
        }
        assert!(got.is_some(), "тихая речь станции не ушла на сервер");
    }

    #[test]
    fn quiet_name_is_kept_and_joined_with_the_question() {
        let name = vec![400i16; RATE / 2];
        let question = vec![800i16; RATE];
        assert!(looks_like_name(&name));
        assert!(!looks_like_name(&vec![32_000i16; RATE / 2]));
        assert!(!looks_like_name(&vec![400i16; RATE * 2]));
        let joined = join_wake_audio(&name, &question);
        assert_eq!(joined.len(), name.len() + question.len());
        assert_eq!(joined[0], 400);
        assert_eq!(*joined.last().unwrap(), 800);
    }

    #[test]
    fn wav_header_matches_pcm16() {
        let wav = wav_bytes(&[1, -1, 2]);
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(wav.len(), 44 + 6);
    }
}
