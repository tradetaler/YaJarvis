//! Двусторонний мост Home Assistant → YaJarvis (/api/ha/*).
//! Защищён Bearer-токеном (`ha_bridge_token`) или сессионной cookie панели; всегда подчиняется `lan_only`.

use super::{App, bad, reply};
use crate::{
    led::Mode,
    settings::{DEFAULT_HA_PHRASE_VOLUME, HaPhrase, Profile, Settings, rand_hex},
    sounds::Sound,
    timers::Kind,
};
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::Response,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;

/// Границы ползунка «Громкость голоса» в панели.
const VOICE_MIN: i64 = 10;
const VOICE_MAX: i64 = 100;

/// Где хранится громкость голоса, которую сейчас слышно: у активного ассистента своя
/// (если задана) или общая. Возвращает индекс профиля (None — общая) и значение без ночного режима.
fn voice_volume_target(s: &crate::settings::Settings) -> (Option<usize>, i64) {
    let idx = s
        .profiles
        .iter()
        .position(|p| p.id == s.active)
        .or(if s.profiles.is_empty() { None } else { Some(0) });
    match idx {
        Some(i) if s.profiles[i].volume > 0 => (Some(i), s.profiles[i].volume),
        _ => (None, s.volume),
    }
}

pub async fn status(State(app): State<App>) -> Json<Value> {
    let (vol, music, sys) = tokio::join!(
        async { tokio::task::spawn_blocking(super::vol).await.unwrap_or(-1) },
        app.engine.music.snapshot(&app.plugins),
        app.telemetry.live_system(),
    );
    let s = app.store.get();
    let tz = app.store.timezone();
    let active_prof = s.active_profile();
    let model = crate::hardware::station_model();
    let e = &app.engine;
    let talking = e.talking();
    let phase = if talking { e.leds.phase().name() } else { "idle" };
    let last_turn = e.journal.items(1).into_iter().next();
    let profiles: Vec<Value> = s
        .profiles
        .iter()
        .map(|p| json!({"id": p.id, "name": p.name}))
        .collect();
    Json(json!({
        "ok": true,
        "version": crate::version(),
        "model": model.name,
        "model_id": model.id,
        "speaker_room": s.speaker_room,
        "talking": talking,
        "phase": phase,
        "mic_online": e.mic.online(),
        "muted": e.mic.is_muted(),
        "volume": vol,
        "voice_volume": s.voice_volume_in(&tz),
        "voice_volume_set": voice_volume_target(&s).1,
        "night_mode": s.is_night_in(&tz),
        "wake_enabled": s.wake_enabled,
        "active_profile": active_prof.id,
        "active_profile_name": active_prof.name,
        "profiles": profiles,
        "music": {
            "playing": music["playing"].as_bool().unwrap_or(false),
            "paused": music["paused"].as_bool().unwrap_or(false),
            "title": music["cur"]["title"].as_str().unwrap_or(""),
            "author": music["cur"]["author"].as_str().unwrap_or(""),
            "source": music["source"].as_str().unwrap_or(""),
        },
        "timers_count": app.timers.list().into_iter().filter(|i| i.enabled).count(),
        "timers_ringing": app.timers.is_ringing(),
        "uptime_s": app.started.elapsed().as_secs(),
        "sys": sys,
        "last_user_text": last_turn.as_ref().map(|t| t.text.as_str()).unwrap_or(""),
        "last_jarvis_answer": last_turn.as_ref().map(|t| t.answer.as_str()).unwrap_or(""),
    }))
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct AnnounceReq {
    pub phrase_id: String,
    pub text: String,
    pub profile: String,
    pub cache: Option<bool>,
    pub chime: Option<bool>,
    pub sound: String,
    pub volume: Option<i64>,
    pub led_color: String,
    pub led_seconds: Option<f64>,
    pub respect_night: Option<bool>,
    pub rewrite_as_jarvis: bool,
    pub force: bool,
    pub wait: bool,
}

fn sound_from_name(name: &str) -> Option<Sound> {
    match name.trim() {
        "" => None,
        "turn_on" => Some(Sound::TurnOn),
        "turn_off" => Some(Sound::TurnOff),
        "error" => Some(Sound::Error),
        "volume" => Some(Sound::Volume),
        "timer" => Some(Sound::Timer),
        _ => None,
    }
}

fn valid_hex_color(s: &str) -> Option<String> {
    let t = s.trim();
    if t.len() == 7 && t.starts_with('#') && t.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit) {
        Some(t.to_string())
    } else {
        None
    }
}

fn resolve_announce_saved(app: &App, s: &Settings, req: &AnnounceReq) -> Option<HaPhrase> {
    let phrase_id = req.phrase_id.trim().to_lowercase();
    if !phrase_id.is_empty() {
        return s.ha_phrases.iter().find(|p| p.id == phrase_id).cloned();
    }
    if !req.profile.trim().is_empty() || req.cache == Some(false) {
        return None;
    }
    let wanted = req.text.trim();
    if wanted.is_empty() {
        return None;
    }
    s.ha_phrases
        .iter()
        .filter(|p| p.text.trim() == wanted)
        .rev()
        .max_by_key(|p| {
            (
                phrase_cache_info_and_file(app, s, p).is_some(),
                !p.profile_id.trim().is_empty(),
            )
        })
        .cloned()
}

fn resolve_announce_cached_file(
    app: &App,
    s: &Settings,
    saved: Option<&HaPhrase>,
    text: &str,
    profile_query: &str,
    explicit_req_profile: &str,
    use_ha_cache: bool,
    rewrite_as_jarvis: bool,
) -> Option<String> {
    if !use_ha_cache || rewrite_as_jarvis {
        return None;
    }
    let target_prof = if profile_query.is_empty() {
        Some(s.active_profile())
    } else {
        s.find_profile(profile_query)
    };
    if let Some(ref p) = target_prof
        && app.engine.ha_phrase_cache_info(p, text).is_some()
        && let Some(file) = app.engine.ha_phrase_cache_filename(p, text)
    {
        return Some(file);
    }
    if let Some(ph) = saved
        && ph.text.trim() == text
        && !ph.cache_file.is_empty()
        && app.engine.ha_phrase_file_info(&ph.cache_file).is_some()
    {
        let req_p = explicit_req_profile.trim();
        let saved_p = ph.profile_id.trim();
        let same_saved_profile = req_p.is_empty()
            || (!saved_p.is_empty()
                && (saved_p.eq_ignore_ascii_case(req_p)
                    || s.find_profile(req_p).is_some_and(|p| p.id == saved_p)));
        if same_saved_profile {
            return Some(ph.cache_file.clone());
        }
    }
    None
}

pub async fn announce(State(app): State<App>, Json(req): Json<AnnounceReq>) -> Response {
    let s = app.store.get();
    let phrase_id = req.phrase_id.trim().to_lowercase();
    let saved = resolve_announce_saved(&app, &s, &req);

    if !phrase_id.is_empty() && saved.is_none() && req.text.trim().is_empty() {
        return reply(
            StatusCode::NOT_FOUND,
            json!({"error": format!("Заготовленная фраза «{phrase_id}» не найдена")}),
        );
    }

    let text = if !req.text.trim().is_empty() {
        req.text.trim().to_string()
    } else if let Some(ref ph) = saved {
        ph.text.trim().to_string()
    } else {
        String::new()
    };
    if text.is_empty() || text.len() > 4000 {
        return bad("Текст объявления: от 1 до 4000 байт");
    }

    let profile_query = if !req.profile.trim().is_empty() {
        req.profile.trim().to_string()
    } else if let Some(ref ph) = saved {
        ph.profile_id.trim().to_string()
    } else {
        String::new()
    };
    let use_ha_cache = req.cache.unwrap_or(!phrase_id.is_empty() || saved.is_some());
    let cached_file = resolve_announce_cached_file(
        &app,
        &s,
        saved.as_ref(),
        &text,
        &profile_query,
        &req.profile,
        use_ha_cache,
        req.rewrite_as_jarvis,
    );
    let (resolved_profile_name, profile_ref) = if profile_query.is_empty() {
        (s.active_profile().name, None)
    } else if let Some(p) = s.find_profile(&profile_query) {
        (p.name, Some(p.id))
    } else if cached_file.is_some() {
        (profile_query.clone(), None)
    } else {
        return bad(format!("Ассистент «{profile_query}» не найден"));
    };

    let respect_night = req
        .respect_night
        .unwrap_or_else(|| saved.as_ref().is_none_or(|p| p.respect_night));
    if respect_night && app.store.is_night() {
        return reply(
            StatusCode::OK,
            json!({"ok": true, "skipped": "night_mode"}),
        );
    }
    if app.engine.actively_talking() && !req.force {
        return reply(
            StatusCode::OK,
            json!({"ok": false, "busy": true, "error": "Колонка сейчас разговаривает"}),
        );
    }

    let slot = match app.ha_announce_slots.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            return reply(
                StatusCode::TOO_MANY_REQUESTS,
                json!({"ok": false, "busy": true, "error": "Очередь объявлений заполнена"}),
            );
        }
    };

    let final_text = if req.rewrite_as_jarvis {
        let prompt = format!(
            "Коротко, в 1-2 фразах, в своём стиле озвучь хозяину уведомление от умного дома: {text}"
        );
        app.engine
            .clone()
            .text_turn_reply(prompt, false, None)
            .await
            .unwrap_or_else(|_| text.clone())
    } else {
        text.clone()
    };

    let chime = req
        .chime
        .unwrap_or_else(|| saved.as_ref().is_some_and(|p| p.chime));
    let chime_kind = sound_from_name(&req.sound).or_else(|| chime.then_some(Sound::TurnOn));
    let led_color = valid_hex_color(&req.led_color);
    let led_dur = Duration::from_secs_f64(req.led_seconds.unwrap_or(3.0).clamp(0.2, 30.0))
        .max(Duration::from_secs(25));
    let target_vol = req
        .volume
        .or_else(|| saved.as_ref().map(|p| p.volume))
        .or_else(|| (!phrase_id.is_empty() || req.cache == Some(true) || saved.is_some()).then_some(DEFAULT_HA_PHRASE_VOLUME))
        .filter(|&v| v != 0)
        .map(|v| v.clamp(1, 10));
    let force = req.force;
    let rewrite_as_jarvis = req.rewrite_as_jarvis;
    let saved_phrase_id = saved.as_ref().map(|p| p.id.clone());

    struct RestoreLed<'a>(&'a super::Web);
    impl Drop for RestoreLed<'_> {
        fn drop(&mut self) {
            self.0.engine.leds.configure(&self.0.store.led_for());
        }
    }
    struct RestoreVol(Option<i64>);
    impl Drop for RestoreVol {
        fn drop(&mut self) {
            if let Some(old) = self.0.take() {
                let _ = crate::speakervol::set_alice_volume(old);
            }
        }
    }
    enum AnnounceOutcome {
        Spoken { cached: bool },
        Busy,
    }

    let app_run = app.clone();
    let spoken = final_text.clone();
    let raw_for_journal = text.clone();
    let profile_for_say = profile_ref.clone();
    let generation = app.engine.speech_generation();
    let task = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        let _announce_guard = app_run.ha_announce_lock.blocking_lock();
        let engine = &app_run.engine;
        if engine.speech_generation() != generation {
            return Err(crate::engine::INTERRUPTED.to_string());
        }
        if engine.actively_talking() && !force {
            return Ok(AnnounceOutcome::Busy);
        }
        if !force && engine.player.playing() {
            for _ in 0..16 {
                if !engine.player.playing() || engine.actively_talking() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            if engine.actively_talking() {
                return Ok(AnnounceOutcome::Busy);
            }
        }
        let _led_guard = if let Some(color) = led_color
            && engine.leds.available()
        {
            let bright = app_run.store.led_for().brightness;
            engine.leds.show(Mode::Speaking, &color, bright, led_dur);
            Some(RestoreLed(&app_run))
        } else {
            None
        };
        let _vol_guard = if let Some(v) = target_vol {
            let old = crate::speakervol::speaker_volume();
            let _ = crate::speakervol::set_alice_volume(v);
            Some(RestoreVol(old))
        } else {
            None
        };
        if let Some(kind) = chime_kind {
            engine.play_sound(kind);
        }
        let mut played_cached = false;
        if let Some(ref file) = cached_file {
            match engine.play_cached_ha_file(file) {
                Ok(true) => played_cached = true,
                Ok(false) => {}
                Err(e) => return Err(e),
            }
        }
        let cached = if played_cached {
            true
        } else {
            let was_cached = engine.say_aloud_with_profile(
                &spoken,
                Duration::from_secs(30),
                profile_for_say.as_deref(),
                use_ha_cache,
            )?;
            if use_ha_cache
                && !rewrite_as_jarvis
                && let Some(ref id) = saved_phrase_id
            {
                let s_now = app_run.store.get();
                let prof = match profile_for_say.as_deref() {
                    Some(q) => s_now.find_profile(q),
                    None => Some(s_now.active_profile()),
                };
                if let Some(p) = prof
                    && let Some(new_file) = engine.ha_phrase_cache_filename(&p, &spoken)
                    && engine.ha_phrase_file_info(&new_file).is_some()
                {
                    persist_phrase_cache_file(&app_run, id, &spoken, &new_file);
                }
            }
            was_cached
        };
        engine.journal.note("Home Assistant", &raw_for_journal, &spoken);
        Ok(AnnounceOutcome::Spoken { cached })
    });

    if req.wait {
        match task.await {
            Ok(Ok(AnnounceOutcome::Spoken { cached })) => reply(
                StatusCode::OK,
                json!({
                    "ok": true,
                    "spoken_text": final_text,
                    "profile": resolved_profile_name,
                    "volume": target_vol,
                    "cached": cached,
                }),
            ),
            Ok(Ok(AnnounceOutcome::Busy)) => reply(
                StatusCode::OK,
                json!({"ok": false, "busy": true, "error": "Колонка сейчас разговаривает"}),
            ),
            Ok(Err(e)) => bad(e),
            Err(e) => bad(e.to_string()),
        }
    } else {
        drop(task);
        reply(
            StatusCode::OK,
            json!({
                "ok": true,
                "queued": true,
                "spoken_text": final_text,
                "profile": resolved_profile_name,
                "volume": target_vol,
            }),
        )
    }
}

pub async fn ask(State(app): State<App>, Json(v): Json<Value>) -> Response {
    let Some(text) = v["text"]
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty() && t.len() <= 16000)
    else {
        return bad("Текст: от 1 до 16000 байт");
    };
    let speak = v["speak"].as_bool().unwrap_or(false);
    match app
        .engine
        .clone()
        .text_turn_reply(text.to_string(), speak, None)
        .await
    {
        Ok(answer) => reply(StatusCode::OK, json!({"ok": true, "answer": answer})),
        Err(e) => bad(e),
    }
}

pub async fn action(State(app): State<App>, Json(v): Json<Value>) -> Response {
    let act = v["action"].as_str().unwrap_or("").trim();
    match act {
        "volume" => {
            let level = v["level"].as_i64();
            let delta = v["delta"].as_i64();
            if level.is_none() && delta.is_none() {
                return bad("Укажите level от 0 до 10 или delta (например, 1 или -1)");
            }
            let leds = app.engine.leds.clone();
            match tokio::task::spawn_blocking(move || {
                let lvl = match level {
                    Some(l) => l,
                    None => {
                        let cur = crate::speakervol::speaker_volume()
                            .ok_or_else(|| "Не удалось узнать текущую громкость колонки".to_string())?;
                        cur + delta.unwrap_or(0)
                    }
                }
                .clamp(0, 10);
                crate::speakervol::set_alice_volume(lvl)?;
                leds.flash_volume(lvl);
                Ok::<i64, String>(lvl)
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()))
            {
                Ok(lvl) => reply(StatusCode::OK, json!({"ok": true, "volume": lvl})),
                Err(e) => bad(e),
            }
        }
        "voice_volume" => {
            let level = v["level"].as_i64();
            let delta = v["delta"].as_i64();
            if level.is_none() && delta.is_none() {
                return bad("Укажите level от 10 до 100 или delta (например, 10 или -10)");
            }
            let mut set = 0;
            if let Err(e) = app.store.update(|s| -> Result<(), std::io::Error> {
                let (idx, cur) = voice_volume_target(s);
                set = level.unwrap_or(cur + delta.unwrap_or(0)).clamp(VOICE_MIN, VOICE_MAX);
                match idx {
                    Some(i) => s.profiles[i].volume = set,
                    None => s.volume = set,
                }
                Ok(())
            }) {
                return bad(e.to_string());
            }
            reply(
                StatusCode::OK,
                json!({"ok": true, "voice_volume_set": set, "voice_volume": app.store.voice_volume()}),
            )
        }
        "mute" => {
            let Some(muted) = v["muted"].as_bool() else {
                return bad("Укажите muted: true/false");
            };
            let e = app.engine.clone();
            match tokio::task::spawn_blocking(move || {
                e.set_mic_muted(muted);
                let _ = crate::speakervol::set_mute(muted);
            })
            .await
            {
                Ok(()) => reply(StatusCode::OK, json!({"ok": true, "muted": muted})),
                Err(e) => bad(e.to_string()),
            }
        }
        "talk" => {
            app.engine.trigger("Home Assistant", 1.0);
            reply(StatusCode::OK, json!({"ok": true, "action": "talk"}))
        }
        "stop" => {
            let e = app.engine.clone();
            let _ = tokio::task::spawn_blocking(move || e.stop("Home Assistant")).await;
            reply(StatusCode::OK, json!({"ok": true, "action": "stop"}))
        }
        "profile" => {
            let prof = v["profile"].as_str().unwrap_or("").trim();
            if prof.is_empty() {
                return bad("Укажите profile (id или название)");
            }
            match app.engine.tools.switch_profile(prof) {
                Ok(msg) => reply(StatusCode::OK, json!({"ok": true, "message": msg})),
                Err(e) => bad(e),
            }
        }
        "led" => {
            if !app.engine.leds.available() {
                return bad("У этой колонки нет управляемой подсветки");
            }
            let mode_str = v["mode"].as_str().unwrap_or("thinking");
            if mode_str == "off" {
                app.engine.leds.set(Mode::Off);
                return reply(StatusCode::OK, json!({"ok": true, "mode": "off"}));
            }
            let mode = match mode_str {
                "listening" => Mode::Listening,
                "thinking" => Mode::Thinking,
                "speaking" => Mode::Speaking,
                "alarm" => Mode::Alarm,
                "error" => Mode::Error,
                "bluetooth" => Mode::Bluetooth,
                _ => return bad("Неизвестный режим подсветки"),
            };
            let palette = app.store.led_for();
            let style = v["style"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(st) = style
                && !crate::settings::LED_STYLES.contains(&st)
            {
                return bad("Неизвестный стиль подсветки");
            }
            let color = valid_hex_color(v["color"].as_str().unwrap_or(""))
                .unwrap_or_else(|| palette.thinking.clone());
            let brightness = v["brightness"]
                .as_i64()
                .filter(|b| *b > 0)
                .map(|b| b.min(100))
                .unwrap_or(palette.brightness);
            let secs = v["seconds"]
                .as_f64()
                .filter(|s| s.is_finite() && *s > 0.0)
                .unwrap_or(3.0)
                .clamp(0.1, 30.0);
            app.engine
                .leds
                .show_with_style(mode, &color, brightness, style, Duration::from_secs_f64(secs));
            reply(StatusCode::OK, json!({"ok": true, "mode": mode_str, "color": color}))
        }
        "sound" => {
            let kind = match sound_from_name(v["kind"].as_str().unwrap_or("turn_on")) {
                Some(k) => k,
                None => return bad("Неизвестный звук (turn_on, turn_off, error, volume, timer)"),
            };
            let e = app.engine.clone();
            let _ = tokio::task::spawn_blocking(move || e.play_sound(kind)).await;
            reply(StatusCode::OK, json!({"ok": true}))
        }
        "music" => {
            let op = v["op"].as_str().unwrap_or("").trim();
            let query = v["query"].as_str().unwrap_or("").trim();
            let source = v["source"].as_str().map(str::trim).filter(|s| !s.is_empty());
            let (music_op, args) = match op {
                "play" | "enqueue" | "queue" => {
                    if query.is_empty() {
                        return bad("Укажите query для воспроизведения");
                    }
                    (if op == "play" { "play" } else { "enqueue" }, json!({"query": query}))
                }
                "pause" | "resume" | "next" | "prev" | "stop" => (op, Value::Null),
                _ => return bad("Неизвестная операция music"),
            };
            match app
                .engine
                .music
                .transport_with_source(&app.plugins, source, music_op, args)
                .await
            {
                Ok(_) => reply(
                    StatusCode::OK,
                    json!({"ok": true, "music": app.engine.music.snapshot(&app.plugins).await}),
                ),
                Err(e) => bad(e),
            }
        }
        "timer" => {
            let op = v["op"].as_str().unwrap_or("list").trim();
            match op {
                "dismiss" => {
                    let dismissed = app.engine.dismiss_timer("Home Assistant");
                    reply(StatusCode::OK, json!({"ok": true, "dismissed": dismissed}))
                }
                "delete" => {
                    let id = v["id"].as_str().unwrap_or("").trim();
                    if id.is_empty() {
                        return bad("Укажите id таймера");
                    }
                    reply(StatusCode::OK, json!({"ok": true, "removed": app.timers.remove(id)}))
                }
                "add" => {
                    let now_u = app.store.with(|s| s.now().timestamp().as_second());
                    let secs = v["seconds"].as_i64().unwrap_or(0)
                        + v["minutes"].as_i64().unwrap_or(0) * 60
                        + v["hours"].as_i64().unwrap_or(0) * 3600;
                    if !(1..=86400).contains(&secs) {
                        return bad("Укажите длительность таймера от 1 секунды до 24 часов");
                    }
                    let label = v["label"].as_str().unwrap_or("").trim().to_string();
                    let item = app.timers.add(Kind::Timer, now_u + secs, secs, label, vec![]);
                    reply(StatusCode::OK, json!({"ok": true, "item": item}))
                }
                _ => reply(StatusCode::OK, json!({"ok": true, "items": app.timers.list()})),
            }
        }
        "night" => {
            let Some(enabled) = v["enabled"].as_bool() else {
                return bad("Укажите enabled: true/false");
            };
            if let Err(e) = app.store.update(|s| -> Result<(), std::io::Error> {
                s.night.enabled = enabled;
                Ok(())
            }) {
                return bad(e.to_string());
            }
            app.engine.leds.configure(&app.store.led_for());
            reply(StatusCode::OK, json!({"ok": true, "night_mode": enabled}))
        }
        "wake" => {
            let Some(enabled) = v["enabled"].as_bool() else {
                return bad("Укажите enabled: true/false");
            };
            if let Err(e) = app.store.update(|s| -> Result<(), std::io::Error> {
                s.wake_enabled = enabled;
                Ok(())
            }) {
                return bad(e.to_string());
            }
            reply(StatusCode::OK, json!({"ok": true, "wake_enabled": enabled}))
        }
        _ => bad("Неизвестное действие моста Home Assistant"),
    }
}

fn valid_phrase_id(raw: &str) -> Option<String> {
    let t = raw.trim().to_lowercase();
    if t.is_empty() || t.len() > 64 {
        return None;
    }
    if t.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-') {
        Some(t)
    } else {
        None
    }
}

fn resolve_phrase_profile(s: &Settings, profile_id: &str) -> (Profile, String, bool) {
    let q = profile_id.trim();
    if q.is_empty() {
        let active = s.active_profile();
        let label = format!("Активный ({})", active.name);
        return (active, label, true);
    }
    match s.find_profile(q) {
        Some(p) => {
            let name = p.name.clone();
            (p, name, true)
        }
        None => {
            let active = s.active_profile();
            (active, format!("Не найден ({q})"), false)
        }
    }
}

fn phrase_cache_info_and_file(app: &App, s: &Settings, phrase: &HaPhrase) -> Option<(String, u64, u64)> {
    let (profile, _, profile_found) = resolve_phrase_profile(s, &phrase.profile_id);
    if profile_found
        && let Some((ms, bytes)) = app.engine.ha_phrase_cache_info(&profile, &phrase.text)
        && let Some(filename) = app.engine.ha_phrase_cache_filename(&profile, &phrase.text)
    {
        return Some((filename, ms, bytes));
    }
    if !phrase.cache_file.is_empty()
        && let Some((ms, bytes)) = app.engine.ha_phrase_file_info(&phrase.cache_file)
    {
        return Some((phrase.cache_file.clone(), ms, bytes));
    }
    None
}

fn cache_file_in_use(app: &App, s: &Settings, remaining: &[HaPhrase], filename: &str) -> bool {
    remaining.iter().any(|p| {
        if p.cache_file == filename {
            return true;
        }
        let (rp, _, rf) = resolve_phrase_profile(s, &p.profile_id);
        rf && app.engine.ha_phrase_cache_filename(&rp, &p.text).as_deref() == Some(filename)
    })
}

fn persist_phrase_cache_file(app: &App, phrase_id: &str, expected_text: &str, filename: &str) {
    if filename.is_empty() {
        return;
    }
    let _ = app.store.update(|st| -> Result<(), std::io::Error> {
        if let Some(ph) = st.ha_phrases.iter_mut().find(|p| p.id == phrase_id && p.text.trim() == expected_text)
            && ph.cache_file != filename
        {
            ph.cache_file = filename.to_string();
        }
        Ok(())
    });
}

fn delete_unreferenced_phrase_files(app: &App, s: &Settings, remaining: &[HaPhrase], old: &HaPhrase) {
    let mut candidates: Vec<String> = Vec::new();
    let (old_prof, _, old_found) = resolve_phrase_profile(s, &old.profile_id);
    if old_found && let Some(name) = app.engine.ha_phrase_cache_filename(&old_prof, &old.text) {
        candidates.push(name);
    }
    if !old.cache_file.is_empty() && !candidates.iter().any(|c| c == &old.cache_file) {
        candidates.push(old.cache_file.clone());
    }
    for name in candidates {
        if !cache_file_in_use(app, s, remaining, &name) {
            app.engine.delete_ha_phrase_file(&name);
        }
    }
}

fn phrase_view(app: &App, s: &Settings, phrase: &HaPhrase) -> Value {
    let (_, profile_name, _) = resolve_phrase_profile(s, &phrase.profile_id);
    let cache_info = phrase_cache_info_and_file(app, s, phrase);
    json!({
        "id": phrase.id,
        "name": phrase.name,
        "text": phrase.text,
        "profile_id": phrase.profile_id,
        "profile_name": profile_name,
        "volume": phrase.volume.clamp(0, 10),
        "chime": phrase.chime,
        "respect_night": phrase.respect_night,
        "ready": cache_info.is_some(),
        "duration_ms": cache_info.as_ref().map(|(_, ms, _)| *ms).unwrap_or(0),
        "size_bytes": cache_info.as_ref().map(|(_, _, bytes)| *bytes).unwrap_or(0),
    })
}

fn profiles_view(s: &Settings) -> Vec<Value> {
    s.profiles
        .iter()
        .map(|p| {
            json!({
                "id": p.id,
                "name": p.name,
                "mode": p.mode,
                "engine": p.engine,
                "tts_engine": p.effective_tts_engine(),
                "active": p.id == s.active,
            })
        })
        .collect()
}

pub async fn phrases_list(State(app): State<App>) -> Json<Value> {
    let s = app.store.get();
    let phrases: Vec<Value> = s
        .ha_phrases
        .iter()
        .map(|p| phrase_view(&app, &s, p))
        .collect();
    Json(json!({
        "ok": true,
        "default_volume": DEFAULT_HA_PHRASE_VOLUME,
        "phrases": phrases,
        "profiles": profiles_view(&s),
    }))
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct UpsertPhraseReq {
    pub id: String,
    pub name: String,
    pub text: String,
    pub profile_id: String,
    pub volume: Option<i64>,
    pub chime: Option<bool>,
    pub respect_night: Option<bool>,
    pub generate: bool,
    pub force: bool,
}

async fn synthesize_and_persist_phrase(
    app: &App,
    target_prof: &Profile,
    phrase: &HaPhrase,
    force: bool,
) -> Result<bool, String> {
    let engine = app.engine.clone();
    let text_for_gen = phrase.text.clone();
    let prof_for_gen = target_prof.clone();
    let was_cached = tokio::task::spawn_blocking(move || {
        engine.synthesize_ha_phrase(&prof_for_gen, &text_for_gen, force, Duration::from_secs(30))
    })
    .await
    .map_err(|e| e.to_string())??;
    if let Some(new_file) = app.engine.ha_phrase_cache_filename(target_prof, &phrase.text)
        && app.engine.ha_phrase_file_info(&new_file).is_some()
    {
        persist_phrase_cache_file(app, &phrase.id, &phrase.text, &new_file);
    }
    Ok(was_cached)
}

pub async fn phrases_upsert(State(app): State<App>, Json(req): Json<UpsertPhraseReq>) -> Response {
    let text = req.text.trim().to_string();
    let text_len = text.chars().count();
    if text_len == 0 || text_len > 300 {
        return bad("Текст фразы: от 1 до 300 символов");
    }
    let id = if req.id.trim().is_empty() {
        format!("phrase_{}", rand_hex(4))
    } else if let Some(valid) = valid_phrase_id(&req.id) {
        valid
    } else {
        return bad("ID фразы: только латиница, цифры, '_' и '-' (1–64 символа)");
    };

    let s = app.store.get();
    let prof_q = req.profile_id.trim();
    let canonical_profile_id = if prof_q.is_empty() {
        String::new()
    } else if let Some(p) = s.find_profile(prof_q) {
        p.id
    } else {
        return bad(format!("Ассистент «{prof_q}» не найден"));
    };

    let existing_cache_file = s
        .ha_phrases
        .iter()
        .find(|p| p.id == id && p.text.trim() == text && p.profile_id == canonical_profile_id)
        .map(|p| p.cache_file.clone())
        .unwrap_or_default();
    let cache_file = if !existing_cache_file.is_empty()
        && app.engine.ha_phrase_file_info(&existing_cache_file).is_some()
    {
        existing_cache_file
    } else {
        let (target_prof, _, found) = resolve_phrase_profile(&s, &canonical_profile_id);
        if found && app.engine.ha_phrase_cache_info(&target_prof, &text).is_some() {
            app.engine.ha_phrase_cache_filename(&target_prof, &text).unwrap_or_default()
        } else {
            String::new()
        }
    };

    let name = if req.name.trim().is_empty() {
        text.chars().take(48).collect()
    } else {
        req.name.trim().to_string()
    };
    let phrase = HaPhrase {
        id: id.clone(),
        name,
        text: text.clone(),
        profile_id: canonical_profile_id,
        cache_file,
        volume: req.volume.unwrap_or(DEFAULT_HA_PHRASE_VOLUME).clamp(0, 10),
        chime: req.chime.unwrap_or(false),
        respect_night: req.respect_night.unwrap_or(true),
    };

    let mut old_phrase: Option<HaPhrase> = None;
    let mut remaining: Vec<HaPhrase> = Vec::new();
    if let Err(e) = app.store.update(|st| -> Result<(), std::io::Error> {
        if let Some(existing) = st.ha_phrases.iter_mut().find(|p| p.id == id) {
            old_phrase = Some(existing.clone());
            *existing = phrase.clone();
        } else {
            st.ha_phrases.push(phrase.clone());
        }
        remaining = st.ha_phrases.clone();
        Ok(())
    }) {
        return bad(e.to_string());
    }

    if let Some(old) = old_phrase
        && (old.text.trim() != phrase.text.trim() || old.profile_id != phrase.profile_id)
    {
        delete_unreferenced_phrase_files(&app, &app.store.get(), &remaining, &old);
    }

    let mut cached = None;
    if req.generate {
        let s_now = app.store.get();
        let (target_prof, _, _) = resolve_phrase_profile(&s_now, &phrase.profile_id);
        match synthesize_and_persist_phrase(&app, &target_prof, &phrase, req.force).await {
            Ok(was_cached) => cached = Some(was_cached),
            Err(e) => return bad(e),
        }
    }

    let s_after = app.store.get();
    let saved = s_after
        .ha_phrases
        .iter()
        .find(|p| p.id == id)
        .unwrap_or(&phrase);
    let mut out = json!({
        "ok": true,
        "phrase": phrase_view(&app, &s_after, saved),
    });
    if let Some(was_cached) = cached {
        out["cached"] = json!(was_cached);
    }
    reply(StatusCode::OK, out)
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct GeneratePhraseReq {
    pub force: bool,
}

pub async fn phrases_generate(
    State(app): State<App>,
    Path(id): Path<String>,
    body: Option<Json<GeneratePhraseReq>>,
) -> Response {
    let force = body.map(|b| b.force).unwrap_or(false);
    let s = app.store.get();
    let Some(phrase) = s.ha_phrases.iter().find(|p| p.id == id).cloned() else {
        return reply(
            StatusCode::NOT_FOUND,
            json!({"error": format!("Заготовленная фраза «{id}» не найдена")}),
        );
    };
    let (target_prof, _, profile_found) = resolve_phrase_profile(&s, &phrase.profile_id);
    if !profile_found {
        return bad(format!("Ассистент «{}» не найден", phrase.profile_id));
    }

    let was_cached = match synthesize_and_persist_phrase(&app, &target_prof, &phrase, force).await {
        Ok(c) => c,
        Err(e) => return bad(e),
    };

    let s_after = app.store.get();
    let current = s_after
        .ha_phrases
        .iter()
        .find(|p| p.id == id)
        .unwrap_or(&phrase);
    reply(
        StatusCode::OK,
        json!({
            "ok": true,
            "cached": was_cached,
            "phrase": phrase_view(&app, &s_after, current),
        }),
    )
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct PlayPhraseReq {
    pub volume: Option<i64>,
    pub force: Option<bool>,
    pub respect_night: Option<bool>,
    pub wait: Option<bool>,
}

pub async fn phrases_play(
    State(app): State<App>,
    Path(id): Path<String>,
    body: Option<Json<PlayPhraseReq>>,
) -> Response {
    let opts = body.map(|b| b.0).unwrap_or_default();
    let req = AnnounceReq {
        phrase_id: id,
        volume: opts.volume,
        force: opts.force.unwrap_or(false),
        respect_night: opts.respect_night,
        wait: opts.wait.unwrap_or(false),
        cache: Some(true),
        ..Default::default()
    };
    announce(State(app), Json(req)).await
}

pub async fn phrases_delete(State(app): State<App>, Path(id): Path<String>) -> Response {
    let mut removed: Option<HaPhrase> = None;
    let mut remaining: Vec<HaPhrase> = Vec::new();
    if let Err(e) = app.store.update(|st| -> Result<(), std::io::Error> {
        if let Some(pos) = st.ha_phrases.iter().position(|p| p.id == id) {
            removed = Some(st.ha_phrases.remove(pos));
            remaining = st.ha_phrases.clone();
        }
        Ok(())
    }) {
        return bad(e.to_string());
    }
    let Some(old) = removed else {
        return reply(
            StatusCode::NOT_FOUND,
            json!({"error": format!("Заготовленная фраза «{id}» не найдена")}),
        );
    };

    let s = app.store.get();
    delete_unreferenced_phrase_files(&app, &s, &remaining, &old);

    reply(StatusCode::OK, json!({"ok": true, "id": id}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use crate::{
        audio::{Mic, Player, RawMicBuf},
        bio::BioStore,
        engine::Engine,
        journal::Journal,
        led::Leds,
        music::Music,
        plugins::{Hooks, Host},
        settings::{Store, default_led, rand_hex},
        timers::Timers,
        tools::Tools,
        vpn::Proxy,
        wake::Listener,
    };
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    fn test_app() -> (App, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("jarvis-ha-bridge-{}", rand_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(dir.join("settings.json")).unwrap();
        store
            .update(|s| -> std::io::Result<()> {
                s.ha_bridge_token = "bridge-secret-token-1234".into();
                s.night.enabled = true;
                s.night.from = "00:00".into();
                s.night.to = "23:59".into();
                Ok(())
            })
            .unwrap();
        let host = Host::new(dir.clone(), Hooks::default());
        let proxy = Proxy::new(store.clone());
        let mic = Mic::new(dir.join("mic.sock"), Box::new(|| 0));
        let player = Player::new(std::path::Path::new(""), Box::new(|| 40), Box::new(|| 1.0));
        let leds = Leds::new(Box::new(default_led));
        let journal = Arc::new(Journal::default());
        let tools = Arc::new(Tools::new(host.clone(), store.clone()));
        let (listener, _) = Listener::new(&dir, &store, false);
        let music = Arc::new(Music::default());
        let timers = Timers::open(dir.join("timers.json"));
        let bio = Arc::new(BioStore::open(&dir));
        let raw_mic = RawMicBuf::new(16000 * 3);
        let engine = Engine::new(
            tokio::runtime::Handle::current(),
            store.clone(),
            host.clone(),
            proxy.clone(),
            mic,
            player,
            leds,
            journal,
            tools,
            listener,
            dir.clone(),
            music,
            timers.clone(),
            bio.clone(),
            raw_mic,
        );
        let app = super::super::Web::new(store, host, proxy, dir.clone(), engine, timers, bio);
        (app, dir)
    }

    #[tokio::test]
    async fn bridge_requires_bearer_enforces_lan_and_handles_status_and_night() {
        let (app, dir) = test_app();
        let router = super::super::router(app.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server_task = tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // Missing auth -> 401
        let unauth = client.get(format!("{base}/api/ha/status")).send().await.unwrap();
        assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

        // Wrong Bearer on POST -> 403 (X-Jarvis / bearer check)
        let bad_post = client
            .post(format!("{base}/api/ha/action"))
            .bearer_auth("wrong-token")
            .json(&json!({"action": "talk"}))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_post.status(), reqwest::StatusCode::FORBIDDEN);

        // Valid Bearer GET /api/ha/status -> 200
        let ok_status = client
            .get(format!("{base}/api/ha/status"))
            .bearer_auth("bridge-secret-token-1234")
            .send()
            .await
            .unwrap();
        assert_eq!(ok_status.status(), reqwest::StatusCode::OK);
        let body: Value = ok_status.json().await.unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["active_profile"], "p1");

        // Announce skips during night mode when respect_night=true
        let skip_res = client
            .post(format!("{base}/api/ha/announce"))
            .bearer_auth("bridge-secret-token-1234")
            .json(&json!({"text": "Проверка ночи", "respect_night": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(skip_res.status(), reqwest::StatusCode::OK);
        let skip_json: Value = skip_res.json().await.unwrap();
        assert_eq!(skip_json["skipped"], "night_mode");

        // Non-LAN IP is rejected by local_ip()
        assert!(!super::super::local_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(super::super::local_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 2, 80))));

        server_task.abort();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn bridge_mute_works_without_alice_and_announce_limits_queue() {
        let (app, dir) = test_app();
        let router = super::super::router(app.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server_task = tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let mute_on = client
            .post(format!("{base}/api/ha/action"))
            .bearer_auth("bridge-secret-token-1234")
            .json(&json!({"action": "mute", "muted": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(mute_on.status(), reqwest::StatusCode::OK);
        let mute_json: Value = mute_on.json().await.unwrap();
        assert_eq!(mute_json["ok"], true);
        assert_eq!(mute_json["muted"], true);
        assert!(app.engine.mic.is_muted());

        let mute_off = client
            .post(format!("{base}/api/ha/action"))
            .bearer_auth("bridge-secret-token-1234")
            .json(&json!({"action": "mute", "muted": false}))
            .send()
            .await
            .unwrap();
        assert_eq!(mute_off.status(), reqwest::StatusCode::OK);
        assert!(!app.engine.mic.is_muted());

        // Громкость голоса: абсолютное значение, шаг и границы панели (10–100)
        let set_voice = |body: Value| {
            let client = client.clone();
            let base = base.clone();
            async move {
                let r = client
                    .post(format!("{base}/api/ha/action"))
                    .bearer_auth("bridge-secret-token-1234")
                    .json(&body)
                    .send()
                    .await
                    .unwrap();
                (r.status(), r.json::<Value>().await.unwrap())
            }
        };
        let (code, body) = set_voice(json!({"action": "voice_volume", "level": 70})).await;
        assert_eq!(code, reqwest::StatusCode::OK);
        assert_eq!(body["voice_volume_set"], 70);
        let (_, body) = set_voice(json!({"action": "voice_volume", "delta": -20})).await;
        assert_eq!(body["voice_volume_set"], 50);
        let (_, body) = set_voice(json!({"action": "voice_volume", "level": 500})).await;
        assert_eq!(body["voice_volume_set"], 100);
        let (_, body) = set_voice(json!({"action": "voice_volume", "delta": -1000})).await;
        assert_eq!(body["voice_volume_set"], 10);
        let (code, _) = set_voice(json!({"action": "voice_volume"})).await;
        assert_eq!(code, reqwest::StatusCode::BAD_REQUEST);
        assert_eq!(app.store.with(|s| voice_volume_target(s).1), 10);
        let st: Value = client
            .get(format!("{base}/api/ha/status"))
            .bearer_auth("bridge-secret-token-1234")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(st["voice_volume_set"], 10);
        let (code, _) = set_voice(json!({"action": "volume"})).await;
        assert_eq!(code, reqwest::StatusCode::BAD_REQUEST);

        let _permits = app.ha_announce_slots.clone().try_acquire_many_owned(4).unwrap();
        let full = client
            .post(format!("{base}/api/ha/announce"))
            .bearer_auth("bridge-secret-token-1234")
            .json(&json!({"text": "Очередь переполнена", "respect_night": false}))
            .send()
            .await
            .unwrap();
        assert_eq!(full.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
        let full_json: Value = full.json().await.unwrap();
        assert_eq!(full_json["ok"], false);
        assert_eq!(full_json["busy"], true);
        drop(_permits);

        server_task.abort();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn ha_phrases_crud_defaults_and_announce_resolution() {
        let (app, dir) = test_app();
        app.store
            .update(|s| -> std::io::Result<()> {
                s.profiles.push(Profile {
                    id: "p_eleven".into(),
                    name: "ElevenLabs".into(),
                    mode: "classic".into(),
                    engine: "classic".into(),
                    tts_engine: "elevenlabs".into(),
                    tts_voice: "EXAVITQu4vr4xnSDxMaL".into(),
                    ..Default::default()
                });
                Ok(())
            })
            .unwrap();

        let router = super::super::router(app.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server_task = tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // Create phrase without explicit volume -> defaults to 6
        let up = client
            .post(format!("{base}/api/ha/phrases"))
            .bearer_auth("bridge-secret-token-1234")
            .json(&json!({
                "id": "door_who_is_there",
                "name": "Дверь: Кто тут?",
                "text": "Кто тут?",
                "profile_id": "ElevenLabs"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(up.status(), reqwest::StatusCode::OK);
        let up_json: Value = up.json().await.unwrap();
        assert_eq!(up_json["ok"], true);
        assert_eq!(up_json["phrase"]["volume"], DEFAULT_HA_PHRASE_VOLUME);
        assert_eq!(up_json["phrase"]["profile_id"], "p_eleven");
        assert_eq!(up_json["phrase"]["ready"], false);

        // Pre-populate cached PCM for this profile + phrase and verify list shows ready=true
        let prof_el = app.store.get().find_profile("p_eleven").unwrap();
        let path = app.engine.ha_phrase_cache_path(&prof_el, "Кто тут?").unwrap();
        app.engine.store_ha_phrase_cache(&prof_el, "Кто тут?", 24_000, 1.0, &vec![2000i16; 24_000]);
        assert!(path.exists());

        let list = client
            .get(format!("{base}/api/ha/phrases"))
            .bearer_auth("bridge-secret-token-1234")
            .send()
            .await
            .unwrap();
        assert_eq!(list.status(), reqwest::StatusCode::OK);
        let list_json: Value = list.json().await.unwrap();
        assert_eq!(list_json["default_volume"], 6);
        assert_eq!(list_json["phrases"][0]["ready"], true);
        assert_eq!(list_json["phrases"][0]["duration_ms"], 1000);
        assert_eq!(list_json["phrases"][0]["profile_name"], "ElevenLabs");

        // generate(force=false) hits existing cache immediately without calling external API
        let gen_cached = client
            .post(format!("{base}/api/ha/phrases/door_who_is_there/generate"))
            .bearer_auth("bridge-secret-token-1234")
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(gen_cached.status(), reqwest::StatusCode::OK);
        let gen_json: Value = gen_cached.json().await.unwrap();
        assert_eq!(gen_json["cached"], true);

        // announce with unknown phrase_id and no fallback text -> 404
        let miss = client
            .post(format!("{base}/api/ha/announce"))
            .bearer_auth("bridge-secret-token-1234")
            .json(&json!({"phrase_id": "no_such_phrase"}))
            .send()
            .await
            .unwrap();
        assert_eq!(miss.status(), reqwest::StatusCode::NOT_FOUND);

        // announce with unknown profile -> 400
        let bad_prof = client
            .post(format!("{base}/api/ha/announce"))
            .bearer_auth("bridge-secret-token-1234")
            .json(&json!({"text": "Привет", "profile": "NoSuchProfile"}))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_prof.status(), reqwest::StatusCode::BAD_REQUEST);

        // announce with fallback text + unknown phrase_id succeeds (night_mode active in test_app)
        // and respects night_mode skip
        let fb = client
            .post(format!("{base}/api/ha/announce"))
            .bearer_auth("bridge-secret-token-1234")
            .json(&json!({"phrase_id": "future_phrase", "text": "Закрой дверь", "profile": "ElevenLabs"}))
            .send()
            .await
            .unwrap();
        assert_eq!(fb.status(), reqwest::StatusCode::OK);
        let fb_json: Value = fb.json().await.unwrap();
        assert_eq!(fb_json["skipped"], "night_mode");

        // DELETE removes phrase and unreferenced PCM file
        let del = client
            .delete(format!("{base}/api/ha/phrases/door_who_is_there"))
            .bearer_auth("bridge-secret-token-1234")
            .send()
            .await
            .unwrap();
        assert_eq!(del.status(), reqwest::StatusCode::OK);
        assert!(!path.exists());

        server_task.abort();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn ha_phrase_offline_deleted_profile_text_fallback_and_invalidation() {
        let (app, dir) = test_app();
        app.store
            .update(|s| -> std::io::Result<()> {
                s.profiles.push(Profile {
                    id: "p_eleven".into(),
                    name: "ElevenLabs".into(),
                    mode: "classic".into(),
                    engine: "classic".into(),
                    tts_engine: "elevenlabs".into(),
                    tts_voice: "EXAVITQu4vr4xnSDxMaL".into(),
                    ..Default::default()
                });
                Ok(())
            })
            .unwrap();

        let router = super::super::router(app.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server_task = tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let phrase_text = "Свет в коридоре включён";
        let prof_el = app.store.get().find_profile("p_eleven").unwrap();
        let cached_path = app.engine.ha_phrase_cache_path(&prof_el, phrase_text).unwrap();
        app.engine.store_ha_phrase_cache(&prof_el, phrase_text, 24_000, 1.0, &vec![2200i16; 24_000]);
        assert!(cached_path.exists());

        // Add an uncached duplicate entry first to verify fallback prefers cached + profiled entry
        let uncached_res = client
            .post(format!("{base}/api/ha/phrases"))
            .bearer_auth("bridge-secret-token-1234")
            .json(&json!({
                "id": "sc_uncached",
                "name": "Без кеша",
                "text": phrase_text,
                "profile_id": ""
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(uncached_res.status(), reqwest::StatusCode::OK);

        // Upsert scenario phrase targeting inactive p_eleven; should pick up existing cached file immediately
        let up = client
            .post(format!("{base}/api/ha/phrases"))
            .bearer_auth("bridge-secret-token-1234")
            .json(&json!({
                "id": "sc_corridor_on",
                "name": "Коридор: свет",
                "text": phrase_text,
                "profile_id": "p_eleven"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(up.status(), reqwest::StatusCode::OK);
        let up_json: Value = up.json().await.unwrap();
        assert_eq!(up_json["phrase"]["ready"], true);

        let stored = app.store.get();
        let sc_saved = stored.ha_phrases.iter().find(|p| p.id == "sc_corridor_on").unwrap();
        assert!(!sc_saved.cache_file.is_empty());

        // Legacy script.yajarvis_say call (text only, no phrase_id, no profile) selects cached ElevenLabs entry
        let legacy_req = AnnounceReq {
            text: phrase_text.into(),
            ..Default::default()
        };
        let resolved_saved = resolve_announce_saved(&app, &stored, &legacy_req).unwrap();
        assert_eq!(resolved_saved.id, "sc_corridor_on");
        let resolved_file = resolve_announce_cached_file(
            &app,
            &stored,
            Some(&resolved_saved),
            phrase_text,
            &resolved_saved.profile_id,
            "",
            true,
            false,
        );
        assert_eq!(resolved_file.as_deref(), Some(sc_saved.cache_file.as_str()));

        // Remove p_eleven completely from settings.profiles (inactive/deleted + no internet)
        app.store
            .update(|s| -> std::io::Result<()> {
                s.profiles.retain(|p| p.id != "p_eleven");
                Ok(())
            })
            .unwrap();

        let list = client
            .get(format!("{base}/api/ha/phrases"))
            .bearer_auth("bridge-secret-token-1234")
            .send()
            .await
            .unwrap();
        assert_eq!(list.status(), reqwest::StatusCode::OK);
        let list_json: Value = list.json().await.unwrap();
        let sc_view = list_json["phrases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == "sc_corridor_on")
            .unwrap();
        assert_eq!(sc_view["ready"], true);

        let stored_after_del = app.store.get();
        let saved_after_del = resolve_announce_saved(&app, &stored_after_del, &legacy_req).unwrap();
        assert_eq!(saved_after_del.id, "sc_corridor_on");
        let fallback_file = resolve_announce_cached_file(
            &app,
            &stored_after_del,
            Some(&saved_after_del),
            phrase_text,
            "p_eleven",
            "p_eleven",
            true,
            false,
        );
        assert_eq!(fallback_file.as_deref(), Some(sc_saved.cache_file.as_str()));

        // Announce with deleted profile still succeeds via pinned cache (respect_night skips playback)
        let ann = client
            .post(format!("{base}/api/ha/announce"))
            .bearer_auth("bridge-secret-token-1234")
            .json(&json!({"phrase_id": "sc_corridor_on", "profile": "p_eleven", "respect_night": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(ann.status(), reqwest::StatusCode::OK);

        // Updating phrase text clears stale cache_file and deletes orphaned PCM file
        let upd = client
            .post(format!("{base}/api/ha/phrases"))
            .bearer_auth("bridge-secret-token-1234")
            .json(&json!({
                "id": "sc_corridor_on",
                "name": "Коридор: свет",
                "text": "Новый текст без кеша",
                "profile_id": ""
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(upd.status(), reqwest::StatusCode::OK);
        let upd_json: Value = upd.json().await.unwrap();
        assert_eq!(upd_json["phrase"]["ready"], false);
        assert!(
            app.store
                .get()
                .ha_phrases
                .iter()
                .find(|p| p.id == "sc_corridor_on")
                .unwrap()
                .cache_file
                .is_empty()
        );
        assert!(!cached_path.exists());

        server_task.abort();
        let _ = std::fs::remove_dir_all(dir);
    }
}
