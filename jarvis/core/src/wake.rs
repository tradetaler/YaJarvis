//! Слово активации «Джарвис» прямо на колонке. Модели — файлы в папке настроек:
//! openWakeWord (oww.bin + wake_oww.bin), если не выключена файлом disable-oww, иначе wake.bin (KWS).
//! Нет модели — Джарвиса можно позвать кнопкой «Поговорить» в панели.

use crate::settings::Store;
use jarvis_dsp::{Wake, kws::Kws, oww::Oww};
use std::path::Path;

struct NoWake;

impl Wake for NoWake {
    fn feed(&mut self, _: &[i16]) -> bool {
        false
    }
    fn reset(&mut self) {}
    fn last_prob(&self) -> f32 {
        0.0
    }
}

pub struct Loaded {
    pub det: Box<dyn Wake>,
    pub ready: bool,
    pub phrase: String,
    pub custom: bool,
}

fn load(data: &Path, store: &Store, training: bool) -> Loaded {
    use crate::wake_profiles::{self, DEFAULT_PHRASE};
    if training {
        let selected = store.with(|s| s.wake_profile.clone());
        if !selected.is_empty() {
            let custom = wake_profiles::get(data, &selected).and_then(|(phrase, bytes)| {
                Ok(Loaded { det: wake_profiles::model(data, &bytes, store)?, ready: true, phrase, custom: true })
            });
            match custom {
                Ok(loaded) => return loaded,
                Err(error) => log::warn!("Слово активации: {error}. Загружаю штатную модель"),
            }
        }
        if let Ok(bin) = std::fs::read(data.join(wake_profiles::TUNED_MODEL)) {
            match wake_profiles::model(data, &bin, store) {
                Ok(det) => return Loaded { det, ready: true, phrase: DEFAULT_PHRASE.into(), custom: true },
                Err(error) => log::warn!("Дообученное слово активации: {error}"),
            }
        }
    }
    let sens = |store: &Store| {
        let s = store.clone();
        Box::new(move || s.wake_sensitivity()) as Box<dyn Fn() -> i64 + Send>
    };
    if !data.join("disable-oww").exists() {
        if let (Ok(feat), Ok(head)) = (std::fs::read(data.join("oww.bin")), std::fs::read(data.join("wake_oww.bin"))) {
            match Oww::load(&feat, &head, sens(store)) {
                Ok(mut m) => {
                    match std::fs::read(data.join("wake.bin"))
                        .map_err(|e| e.to_string())
                        .and_then(|bytes| Kws::load(&bytes, sens(store)))
                    {
                        Ok(kws) => {
                            m.enable_confirmation(kws);
                            log::info!("слово активации: доступна дополнительная проверка KWS");
                        }
                        Err(err) => log::warn!("слово активации: дополнительная проверка KWS недоступна: {err}"),
                    }
                    log::info!("слово активации: модель openWakeWord загружена ({} КБ)", (feat.len() + head.len()) / 1024);
                    return Loaded { det: Box::new(m), ready: true, phrase: DEFAULT_PHRASE.into(), custom: false };
                }
                Err(e) => log::info!("слово активации: openWakeWord: {e} — беру прежнюю модель"),
            }
        }
    }
    let path = data.join("wake.bin");
    let Ok(bin) = std::fs::read(&path) else {
        log::info!("слово активации: модели {} нет — только кнопка в настройках", path.display());
        return Loaded { det: Box::new(NoWake), ready: false, phrase: DEFAULT_PHRASE.into(), custom: false };
    };
    match Kws::load(&bin, sens(store)) {
        Ok(m) => {
            log::info!("слово активации: модель загружена ({} КБ)", bin.len() / 1024);
            Loaded { det: Box::new(m), ready: true, phrase: DEFAULT_PHRASE.into(), custom: false }
        }
        Err(e) => {
            log::info!("слово активации: {e}");
            Loaded { det: Box::new(NoWake), ready: false, phrase: DEFAULT_PHRASE.into(), custom: false }
        }
    }
}

/// Проверка на колонке без микрофона: прогнать WAV (16 кГц моно) через модель и замерить скорость.
pub fn check_file(data: &Path, wav: &Path, store: &Store) -> Result<(), String> {
    let raw = std::fs::read(wav).map_err(|e| e.to_string())?;
    let pcm: Vec<i16> = if raw.len() > 44 && &raw[..4] == b"RIFF" {
        raw[44..].chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect()
    } else {
        raw.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect()
    };
    let mut w = load(data, store, true);
    let t0 = std::time::Instant::now();
    let mut hits = vec![];
    let mut peak = 0f32;
    if pcm.is_empty() {
        return Err("Пустая запись для проверки слова".into());
    }
    let mut activity = crate::engine::InputActivity::default();
    let mut evidence = crate::engine::WakeEvidence::default();
    let mut far = crate::audio::FarField::default();
    // На колонке детектор уже прогрет и продолжает получать кадры после
    // фразы. Короткий файл без этих полей заканчивается до ответа сети.
    let samples = pcm.len();
    let mut signal = vec![0i16; 3 * 16000];
    signal.extend(pcm);
    signal.resize(signal.len() + 2 * 16000, 0);
    for (i, chunk) in signal.chunks_mut(160).enumerate() {
        if store.far_field() {
            far.process(chunk, store.mic_gain_db());
        }
        jarvis_dsp::audio::gain_pcm(chunk, store.mic_gain_db());
        let heard = activity.observe(chunk, false, store.mic_boost_db());
        let speech = evidence.observe_frame(true, heard, chunk, store.mic_gain_db());
        let guard = evidence.guard_for_frame(store.wake_guard(), store.far_field() && w.phrase == crate::wake_profiles::DEFAULT_PHRASE);
        w.det.set_guard(guard);
        if w.det.feed(chunk) {
            if evidence.accept_detection(speech, guard, w.det.as_ref()) {
                hits.push(format!("{:.2} с ({:.2})", i.saturating_sub(300) as f64 * 0.01, w.det.wake_prob()));
            } else {
                w.det.reject_hit();
            }
        }
        peak = peak.max(w.det.last_prob());
    }
    let el = t0.elapsed();
    let secs = samples as f64 / 16000.0;
    println!(
        "{:.1} с звука за {:?} ({:.1}% реального времени), пик {:.3}, срабатываний {}: {}",
        secs,
        el,
        100.0 * el.as_secs_f64() / (secs + 5.0),
        peak,
        hits.len(),
        hits.join(", ")
    );
    Ok(())
}

/// Только счётчики за последние 15 с ожидания слова, без записи звука.
#[derive(Default)]
struct WakeStats {
    samples: usize,
    voiced: usize,
    peak: u16,
    score: f32,
    hits: usize,
    accepted: usize,
}

impl WakeStats {
    fn add(&mut self, pcm: &[i16], heard: bool, score: f32, hit: bool, accepted: bool) {
        self.samples += pcm.len();
        if heard { self.voiced += pcm.len(); }
        self.peak = self.peak.max(pcm.iter().map(|x| x.unsigned_abs()).max().unwrap_or(0));
        self.score = self.score.max(score);
        self.hits += usize::from(hit);
        self.accepted += usize::from(accepted);
    }
}

/// Состояние слова для панели; сам детектор крутится в цикле движка разговора.
pub struct Listener {
    pub ready: std::sync::atomic::AtomicBool,
    stats: std::sync::Mutex<std::collections::VecDeque<(std::time::Instant, WakeStats)>>,
    pub last_prob: std::sync::atomic::AtomicU32,
    reload: std::sync::atomic::AtomicBool,
    training: std::sync::atomic::AtomicBool,
    loaded_custom: std::sync::atomic::AtomicBool,
    default_phrase: std::sync::atomic::AtomicBool,
    phrase: std::sync::RwLock<String>,
}

impl Listener {
    pub fn new(data: &Path, store: &Store, training: bool) -> (std::sync::Arc<Listener>, Box<dyn Wake>) {
        let w = load(data, store, training);
        let default_phrase = w.phrase == crate::wake_profiles::DEFAULT_PHRASE;
        store.with(|s| log::info!(
            "wake_config: ready={} custom={} enabled={} sensitivity={} guard={} far={} gain_db={} boost_db={} check={} interrupt={} barge={} reply={}",
            w.ready, w.custom, s.wake_enabled, s.wake_sensitivity, s.wake_guard, s.far_field,
            s.mic_gain_db, s.mic_boost_db, s.wake_check, s.wake_interrupt, s.voice_barge_in, s.wake_reply_enabled
        ));
        let me = std::sync::Arc::new(Listener {
            ready: w.ready.into(),
            stats: Default::default(),
            last_prob: 0.into(),
            reload: false.into(),
            training: training.into(),
            loaded_custom: w.custom.into(),
            default_phrase: default_phrase.into(),
            phrase: w.phrase.into(),
        });
        (me, w.det)
    }
    pub fn observe_idle(&self, pcm: &[i16], heard: bool, score: f32, hit: bool, accepted: bool) {
        let now = std::time::Instant::now();
        let mut stats = self.stats.lock().unwrap();
        if stats.back().is_none_or(|(t, _)| now.duration_since(*t).as_secs() >= 1) {
            if stats.len() >= 15 { stats.pop_front(); }
            stats.push_back((now, WakeStats::default()));
        }
        stats.back_mut().unwrap().1.add(pcm, heard, score, hit, accepted);
    }

    pub fn recent_stats(&self) -> String {
        let mut total = WakeStats::default();
        for (t, part) in self.stats.lock().unwrap().iter() {
            if t.elapsed().as_secs() >= 15 { continue; }
            total.samples += part.samples;
            total.voiced += part.voiced;
            total.peak = total.peak.max(part.peak);
            total.score = total.score.max(part.score);
            total.hits += part.hits;
            total.accepted += part.accepted;
        }
        format!("idle_ms={} voice_ms={} peak={} score={:.3} hits={} accepted={}",
            total.samples / 16, total.voiced / 16, total.peak, total.score, total.hits, total.accepted)
    }

    pub fn is_default_phrase(&self) -> bool { self.default_phrase.load(std::sync::atomic::Ordering::Acquire) }
    pub fn phrase(&self) -> String { self.phrase.read().unwrap().clone() }
    pub fn request_reload(&self){self.reload.store(true,std::sync::atomic::Ordering::Release);}
    pub fn take_reload(&self,data:&Path,store:&Store,training:bool)->Option<Box<dyn Wake>>{
        let forced = self.reload.swap(false, std::sync::atomic::Ordering::AcqRel);
        let changed = self.training.swap(training, std::sync::atomic::Ordering::Relaxed) != training;
        if !forced && !changed {
            return None;
        }
        if !forced {
            let had_custom = self.loaded_custom.load(std::sync::atomic::Ordering::Acquire);
            let wants_custom = training
                && (!store.with(|s| s.wake_profile.is_empty())
                    || data.join(crate::wake_profiles::TUNED_MODEL).is_file());
            if !had_custom && !wants_custom {
                return None;
            }
        }
        let loaded = load(data, store, training);
        let default_phrase = loaded.phrase == crate::wake_profiles::DEFAULT_PHRASE;
        *self.phrase.write().unwrap() = loaded.phrase;
        self.loaded_custom.store(loaded.custom, std::sync::atomic::Ordering::Release);
        self.default_phrase.store(default_phrase, std::sync::atomic::Ordering::Release);
        self.ready.store(loaded.ready,std::sync::atomic::Ordering::Release);
        self.last_prob.store(0,std::sync::atomic::Ordering::Relaxed);
        Some(loaded.det)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_stats_exclude_expired_input_and_distinguish_rejected_hits() {
        let dir = std::env::temp_dir().join(format!("jarvis-probe-{}", crate::settings::rand_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let store = crate::settings::Store::open(dir.join("settings.json")).unwrap();
        let (listener, _) = super::Listener::new(&dir, &store, false);
        listener.observe_idle(&[i16::MIN; 160], true, 0.92, true, false);
        assert_eq!(listener.recent_stats(), "idle_ms=10 voice_ms=10 peak=32768 score=0.920 hits=1 accepted=0");
        listener.stats.lock().unwrap()[0].0 -= std::time::Duration::from_secs(16);
        listener.observe_idle(&[0; 320], false, 0.01, false, false);
        assert_eq!(listener.recent_stats(), "idle_ms=20 voice_ms=0 peak=0 score=0.010 hits=0 accepted=0");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bundled_jarvis_models_work_with_grok_provider_and_ignore_silence() {
        let dir = std::env::temp_dir().join(format!("jarvis-oww-{}", crate::settings::rand_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(dir.join("settings.json")).unwrap();
        store.update(|s| -> Result<(), std::io::Error> {
            s.profiles[0].engine = "grok".into();
            Ok(())
        }).unwrap();
        std::fs::write(dir.join("oww.bin"), include_bytes!("../../../models/oww.bin")).unwrap();
        std::fs::write(dir.join("wake_oww.bin"), include_bytes!("../../../models/wake_oww.bin")).unwrap();
        for fallback in [false, true] {
            if fallback {
                std::fs::write(dir.join("wake_oww.bin"), b"bad").unwrap();
                std::fs::write(dir.join("wake.bin"), include_bytes!("../../../models/wake.bin")).unwrap();
            }
            let mut model = load(&dir, &store, true);
            assert!(model.ready && !model.custom);
            assert_eq!(model.phrase, "Джарвис");
            for _ in 0..200 {
                assert!(!model.det.feed(&[0; 160]));
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn training_toggle_without_custom_model_does_not_reload_default_detector() {
        let dir = std::env::temp_dir().join(format!("jarvis-wake-noreload-{}", crate::settings::rand_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(dir.join("settings.json")).unwrap();
        let (listener, _) = Listener::new(&dir, &store, false);
        assert!(listener.take_reload(&dir, &store, true).is_none());
        assert!(listener.take_reload(&dir, &store, false).is_none());
        listener.request_reload();
        assert!(listener.take_reload(&dir, &store, true).is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
