//! Standalone HTTP API для локальных подсистем без Алисы: таймеры/будильники, Bluetooth, Wi-Fi, биометрия, VQE и режим «Без Алисы».

use super::{App, bad, ok, reply};
use crate::timers::Kind;
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::Response,
};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

fn parse_hhmm(s: &str) -> Option<(u8, u8)> {
    let (a, b) = s.trim().split_once(':')?;
    let h = a.trim().parse::<u8>().ok()?;
    let m = b.trim().parse::<u8>().ok()?;
    (h < 24 && m < 60).then_some((h, m))
}

fn next_clock_fire(now: &jiff::Zoned, hour: u8, minute: u8) -> Option<i64> {
    let base = now.date();
    let time = jiff::civil::time(hour as i8, minute as i8, 0, 0);
    let dt = base.at(time.hour(), time.minute(), 0, 0);
    let cand = now.time_zone().to_ambiguous_zoned(dt).compatible().ok()?;
    if cand.timestamp().as_second() > now.timestamp().as_second() {
        Some(cand.timestamp().as_second())
    } else {
        let next = base.tomorrow().ok()?.at(hour as i8, minute as i8, 0, 0);
        Some(now.time_zone().to_ambiguous_zoned(next).compatible().ok()?.timestamp().as_second())
    }
}

pub async fn timers_list(State(app): State<App>) -> Json<Value> {
    let now_u = app.store.with(|s| s.now().timestamp().as_second());
    Json(json!({
        "ringing": app.timers.ringing_item(),
        "items": app.timers.list(),
        "now": now_u,
    }))
}

pub async fn timers_add(State(app): State<App>, Json(v): Json<Value>) -> Response {
    let now_z = app.store.with(|s| s.now());
    let now_u = now_z.timestamp().as_second();
    let kind_str = v["kind"].as_str().unwrap_or("");
    let label = v["label"].as_str().unwrap_or("").trim().to_string();

    if kind_str == "alarm" || (kind_str.is_empty() && v["time"].is_string()) {
        let Some((h, m)) = v["time"].as_str().and_then(parse_hhmm) else {
            return bad("Укажите время будильника ЧЧ:ММ");
        };
        let days: Vec<u8> = v["repeat_days"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|d| d.as_u64().and_then(|x| u8::try_from(x).ok()).filter(|x| *x < 7))
            .collect();
        let Some(fire_at) = next_clock_fire(&now_z, h, m) else {
            return bad("Не удалось вычислить время будильника");
        };
        let item = app.timers.add(Kind::Alarm, fire_at, 0, label, days);
        return reply(StatusCode::OK, json!({"item": item, "items": app.timers.list()}));
    }

    if kind_str == "reminder" {
        let fire_at = if let Some(mins) = v["in_minutes"].as_i64().filter(|m| *m > 0) {
            now_u + mins * 60
        } else if let Some((h, m)) = v["time"].as_str().and_then(parse_hhmm) {
            let Some(ts) = next_clock_fire(&now_z, h, m) else {
                return bad("Не удалось вычислить время напоминания");
            };
            ts
        } else {
            return bad("Укажите time (ЧЧ:ММ) или in_minutes");
        };
        let item = app.timers.add(Kind::Reminder, fire_at, 0, label, vec![]);
        return reply(StatusCode::OK, json!({"item": item, "items": app.timers.list()}));
    }

    let secs = v["seconds"].as_i64().unwrap_or(0)
        + v["minutes"].as_i64().unwrap_or(0) * 60
        + v["hours"].as_i64().unwrap_or(0) * 3600;
    if !(1..=86400).contains(&secs) {
        return bad("Укажите длительность таймера от 1 секунды до 24 часов");
    }
    let item = app.timers.add(Kind::Timer, now_u + secs, secs, label, vec![]);
    reply(StatusCode::OK, json!({"item": item, "items": app.timers.list()}))
}

pub async fn timers_delete(State(app): State<App>, Path(id): Path<String>) -> Response {
    if app.timers.remove(&id) {
        ok()
    } else {
        bad("Таймер или будильник не найден")
    }
}

pub async fn timers_dismiss(State(app): State<App>) -> Json<Value> {
    let dismissed = app.engine.dismiss_timer("панель");
    Json(json!({"dismissed": dismissed}))
}

pub async fn bt_get(State(app): State<App>) -> Json<Value> {
    let st = tokio::task::spawn_blocking(crate::bluetooth::status)
        .await
        .unwrap_or_default();
    let mut v = json!(st);
    v["name"] = json!(app.store.with(|s| s.bt_name.clone()));
    Json(v)
}

pub async fn bt_post(State(app): State<App>, Json(v): Json<Value>) -> Response {
    let action = v["action"].as_str().unwrap_or("").to_string();
    let name = v["name"].as_str().map(str::to_string);
    if action == "name" {
        let Some(name) = name.as_deref().and_then(crate::bluetooth::clean_name) else {
            return bad("Имя должно быть от 1 до 32 символов");
        };
        if let Err(e) = app.store.update(|s| -> Result<(), std::io::Error> {
            s.bt_name.clone_from(&name);
            Ok(())
        }) {
            return bad(e.to_string());
        }
    }
    let act_copy = action.clone();
    let res = tokio::task::spawn_blocking(move || match act_copy.as_str() {
        "pair" | "on" => crate::bluetooth::enable_pairing(name.as_deref()),
        "name" => crate::bluetooth::set_alias(name.as_deref().unwrap_or_default()),
        "off" => crate::bluetooth::disable(),
        _ => Err("Неизвестное действие Bluetooth".into()),
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    match res {
        Ok(msg) => {
            if matches!(action.as_str(), "pair" | "on") {
                app.engine.leds.flash_bluetooth();
            }
            let st = tokio::task::spawn_blocking(crate::bluetooth::status)
                .await
                .unwrap_or_default();
            reply(StatusCode::OK, json!({"ok": true, "message": msg, "status": st}))
        }
        Err(e) => bad(e),
    }
}

pub async fn wifi_get() -> Json<Value> {
    let (status, networks) = tokio::task::spawn_blocking(|| {
        (
            crate::wifi::status(),
            crate::wifi::list_networks().unwrap_or_default(),
        )
    })
    .await
    .unwrap_or_default();
    Json(json!({"status": status, "networks": networks}))
}

pub async fn wifi_scan() -> Response {
    match tokio::task::spawn_blocking(crate::wifi::scan).await {
        Ok(Ok(list)) => reply(StatusCode::OK, json!({"networks": list})),
        Ok(Err(e)) => bad(e),
        Err(e) => bad(e.to_string()),
    }
}

pub async fn wifi_connect(Json(v): Json<Value>) -> Response {
    let ssid = v["ssid"].as_str().unwrap_or("").to_string();
    let psk = v["psk"].as_str().unwrap_or("").to_string();
    match tokio::task::spawn_blocking(move || crate::wifi::connect(&ssid, &psk)).await {
        Ok(Ok(msg)) => reply(StatusCode::OK, json!({"ok": true, "message": msg})),
        Ok(Err(e)) => bad(e),
        Err(e) => bad(e.to_string()),
    }
}

pub async fn wifi_delete(Path(id): Path<u32>) -> Response {
    match tokio::task::spawn_blocking(move || crate::wifi::remove(id)).await {
        Ok(Ok(())) => ok(),
        Ok(Err(e)) => bad(e),
        Err(e) => bad(e.to_string()),
    }
}

pub async fn bio_list(State(app): State<App>) -> Json<Value> {
    Json(app.bio.list_view())
}

pub async fn bio_enroll(State(app): State<App>, Json(v): Json<Value>) -> Response {
    let name = v["name"].as_str().unwrap_or("").trim().to_string();
    let profile_id = v["profile_id"].as_str().unwrap_or("").trim().to_string();
    if name.is_empty() {
        return bad("Введите имя");
    }
    if !app.bio.available() {
        return bad("Модуль биометрии jarvis-bio недоступен на этой системе");
    }
    let res = tokio::task::spawn_blocking(move || {
        let (sub_id, rx) = app.engine.mic.subscribe(300);
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut pcm: Vec<i16> = Vec::with_capacity(48000);
        while pcm.len() < 40000 && Instant::now() < deadline {
            if let Ok(frame) = rx.recv_timeout(Duration::from_millis(200)) {
                pcm.extend_from_slice(&frame);
            }
        }
        app.engine.mic.unsubscribe(sub_id);
        let Some(analysis) = app.bio.analyze(&pcm) else {
            return Err("Не удалось снять голосовой слепок — говорите 2–3 секунды во время записи".into());
        };
        app.bio.enroll(&name, &profile_id, analysis.emb)
    })
    .await;
    match res {
        Ok(Ok(view)) => reply(StatusCode::OK, json!({"ok": true, "voiceprint": view})),
        Ok(Err(e)) => bad(e),
        Err(e) => bad(e.to_string()),
    }
}

pub async fn bio_delete(State(app): State<App>, Path(id): Path<String>) -> Response {
    if app.bio.remove(&id) {
        ok()
    } else {
        bad("Слепок не найден")
    }
}

pub async fn vqe_get() -> Json<Value> {
    let st = tokio::task::spawn_blocking(crate::vqe_ctl::status)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    Json(json!(st))
}

pub async fn hw_loopback() -> Response {
    match tokio::task::spawn_blocking(crate::vqe_ctl::loopback_test).await {
        Ok(Ok(v)) => reply(StatusCode::OK, v),
        Ok(Err(e)) => bad(e),
        Err(e) => bad(e.to_string()),
    }
}

pub async fn no_alice(State(app): State<App>, Json(v): Json<Value>) -> Response {
    let Some(enabled) = v["enabled"].as_bool() else {
        return bad("Нужно enabled: true/false");
    };
    // Микрофон без Алисы ведёт jarvis-vqe; без него колонка осталась бы совсем без микрофона.
    if enabled && cfg!(unix) && app.data_dir.join("jarvisd.sh").is_file() && !app.data_dir.join("jarvis-vqe").is_file() {
        return bad("Режим без Алисы пока недоступен на этой колонке: нет модуля микрофона jarvis-vqe. Без Алисы Джарвис перестал бы слышать.");
    }
    if let Err(e) = app.store.update(|s| -> Result<(), std::io::Error> {
        s.standalone_no_alice = enabled;
        Ok(())
    }) {
        return bad(e.to_string());
    }
    #[cfg(unix)]
    {
        let script = app.data_dir.join("jarvisd.sh");
        if script.is_file() {
            let arg = if enabled { "on" } else { "off" };
            let _ = std::process::Command::new("sh")
                .arg(script)
                .args(["no-alice", arg])
                .spawn();
        }
    }
    reply(StatusCode::OK, json!({"ok": true, "standalone_no_alice": enabled}))
}
