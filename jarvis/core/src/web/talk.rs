//! Разговор из панели: «Поговорить», «Стоп», переписка последних реплик.

use super::{App, ok, reply};
use axum::{extract::State, http::StatusCode, response::Response};
use serde_json::json;

pub async fn preview(
    State(app): State<App>,
    axum::Json(request): axum::Json<crate::engine::voice_preview::Request>,
) -> Response {
    match app.engine.clone().preview(request).await {
        Ok(cached) => reply(StatusCode::OK, json!({"ok": true, "cached": cached})),
        Err(error) if error == crate::engine::INTERRUPTED =>
            reply(StatusCode::OK, json!({"ok": true, "interrupted": true})),
        Err(error) => super::bad(error),
    }
}

pub async fn preview_status(State(app): State<App>) -> Response {
    reply(StatusCode::OK, app.engine.preview_status())
}

pub async fn preview_cancel(State(app): State<App>) -> Response {
    app.engine.preview_cancel();
    ok()
}

type ProfileQuery = axum::extract::Query<std::collections::HashMap<String, String>>;

fn profile_arg(query: &ProfileQuery) -> &str {
    query.get("profile").map(String::as_str).unwrap_or("")
}

pub async fn wake_replies(State(app): State<App>, query: ProfileQuery) -> Response {
    reply(StatusCode::OK, app.engine.wake_reply_status_for(profile_arg(&query)))
}

pub async fn wake_replies_generate(State(app): State<App>, query: ProfileQuery) -> Response {
    match app.engine.clone().start_wake_reply_generation(profile_arg(&query)) {
        Ok(status) => reply(StatusCode::OK, status),
        Err(error) => super::bad(error),
    }
}

pub async fn wake_replies_cancel(State(app): State<App>, query: ProfileQuery) -> Response {
    app.engine.cancel_wake_reply_generation();
    reply(StatusCode::OK, app.engine.wake_reply_status_for(profile_arg(&query)))
}

pub async fn wake_replies_clear(State(app): State<App>, query: ProfileQuery) -> Response {
    let removed = app.engine.clear_wake_reply_cache(profile_arg(&query));
    let mut status = app.engine.wake_reply_status_for(profile_arg(&query));
    if let Some(obj) = status.as_object_mut() {
        obj.insert("removed".into(), json!(removed));
    }
    reply(StatusCode::OK, status)
}
pub async fn say(State(app):State<App>,axum::Json(value):axum::Json<serde_json::Value>)->Response {
    let Some(text)=value["text"].as_str().map(str::trim).filter(|t|!t.is_empty() && t.len()<=16000)else{return super::bad("Текст: от 1 до 16000 байт");};
    let text=text.to_string();let speak=value["speak"].as_bool().unwrap_or(true);let engine=app.engine.clone();
    tokio::spawn(async move{engine.text_turn(text,speak).await;});ok()
}

pub async fn talk(State(app): State<App>) -> Response {
    if app.engine.mic.is_muted() { return super::bad("Микрофон выключен"); }
    app.engine.trigger("кнопка в настройках", 1.0);
    ok()
}

pub async fn stop(State(app): State<App>) -> Response {
    let e = app.engine.clone();
    let _ = tokio::task::spawn_blocking(move || e.stop("кнопка в настройках")).await;
    ok()
}

/// Громкость колонки 0..10 из панели.
pub async fn volume(State(app): State<App>, body: axum::body::Bytes) -> Response {
    let input: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    let Some(lvl) = input.get("level").or(input.get("Level")).and_then(|v| v.as_i64()) else {
        return super::bad("пустой запрос");
    };
    let lvl = lvl.clamp(0, 10);
    match tokio::task::spawn_blocking(move || crate::speakervol::set_alice_volume(lvl)).await.unwrap_or_else(|e| Err(e.to_string())) {
        Ok(()) => {
            app.engine.volume_button_feedback(lvl);
            reply(StatusCode::OK, json!({"volume": lvl}))
        }
        Err(e) => super::bad(e),
    }
}

pub async fn journal(State(app): State<App>) -> Response {
    let (vol, sys) = tokio::join!(
        async { tokio::task::spawn_blocking(super::vol).await.unwrap_or(-1) },
        app.telemetry.live_system(),
    );
    let e = &app.engine;
    let talking = e.talking();
    let phase = if talking { e.leds.phase().name() } else { "" };
    reply(
        StatusCode::OK,
        json!({"items": e.journal.items(50), "mic": e.mic.online(), "mic_why": e.mic.why(), "muted": e.mic.is_muted(), "talking": talking, "phase": phase,
               "active": app.store.with(|s| s.active.clone()), "sys": sys, "volume": vol, "version": crate::version()}),
    )
}
