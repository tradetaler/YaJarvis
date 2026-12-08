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
const MAX_MS: u32 = 2500;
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
        let loud = pcm.iter().any(|s| s.unsigned_abs() > 1600);
        for &s in pcm {
            self.buf.push_back(s);
        }
        while self.buf.len() > RATE * 2 {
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
        self.busy_until = now + Duration::from_secs(3);
        let n = ((voiced + QUIET_MS) as usize * RATE / 1000).min(self.buf.len());
        Some(self.buf.iter().skip(self.buf.len() - n).copied().collect())
    }
}

pub fn is_wake(text: &str) -> bool {
    let t = crate::fastcmd::norm_text(text);
    let word = t.split_whitespace().next().unwrap_or("");
    matches!(word, "грок" | "grok" | "грокк")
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

pub async fn heard_grok(host: &Host, key: &str, pcm: &[i16]) -> bool {
    if key.is_empty() || pcm.len() < RATE / 5 {
        return false;
    }
    let audio = B64.encode(wav_bytes(pcm));
    let Ok(provider) = host.provider("grok") else { return false };
    let Ok(response) = provider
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
            Duration::from_secs(8),
        )
        .await
    else {
        return false;
    };
    let text = response["text"].as_str().or_else(|| response.as_str()).unwrap_or("");
    let hit = is_wake(text);
    if hit {
        log::info!("слово «грок»: {text}");
    }
    hit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_word_is_only_grok() {
        assert!(is_wake("Грок"));
        assert!(is_wake("грок, какая погода"));
        assert!(is_wake("Grok"));
        assert!(!is_wake("джарвис"));
        assert!(!is_wake("громче"));
        assert!(!is_wake(""));
    }

    #[test]
    fn wav_header_matches_pcm16() {
        let wav = wav_bytes(&[1, -1, 2]);
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(wav.len(), 44 + 6);
    }
}
