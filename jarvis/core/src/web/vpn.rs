use super::{App, bad, ok};
use crate::{settings::Settings, vpn::Route};
use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
    response::Response,
};
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

const PROBE_TIMEOUT: Duration = Duration::from_secs(12);

struct Probe {
    id: &'static str,
    route_svc: &'static str,
    url: String,
    header: Option<(&'static str, String)>,
}

pub async fn put(State(app): State<App>, Json(input): Json<Value>) -> Response {
    let Some(link) = input.get("link").and_then(Value::as_str) else {
        return bad("Нужен параметр link");
    };
    match app.proxy.set_link(&app.plugins, link).await {
        Ok(()) => ok(),
        Err(e) => bad(e),
    }
}

fn select_probes(s: &Settings, youtube_available: bool) -> Vec<Probe> {
    let mut probes = Vec::new();
    if crate::chatgpt::signed_in(&s.chatgpt) {
        probes.push(Probe {
            id: "chatgpt",
            route_svc: "chatgpt",
            url: "https://auth.openai.com/.well-known/openid-configuration".into(),
            header: None,
        });
    }
    if !s.openai_key.is_empty() {
        probes.push(Probe {
            id: "openai",
            route_svc: "openai",
            url: "https://api.openai.com/v1/models".into(),
            header: Some(("Authorization", format!("Bearer {}", s.openai_key))),
        });
    }
    if !s.gemini_key.is_empty() {
        probes.push(Probe {
            id: "gemini",
            route_svc: "gemini",
            url: "https://generativelanguage.googleapis.com/v1beta/models?pageSize=1".into(),
            header: Some(("x-goog-api-key", s.gemini_key.clone())),
        });
    }
    if !s.grok_key.is_empty() {
        probes.push(Probe {
            id: "grok",
            route_svc: "grok",
            url: "https://api.x.ai/v1/models".into(),
            header: Some(("Authorization", format!("Bearer {}", s.grok_key))),
        });
    }
    if !s.elevenlabs_key.is_empty() {
        probes.push(Probe {
            id: "elevenlabs",
            route_svc: "elevenlabs",
            url: "https://api.elevenlabs.io/v2/voices?page_size=1".into(),
            header: Some(("xi-api-key", s.elevenlabs_key.clone())),
        });
    }
    if youtube_available {
        probes.push(Probe {
            id: "youtube",
            route_svc: "youtube",
            url: "https://www.youtube.com/generate_204".into(),
            header: None,
        });
    }
    if probes.is_empty() && !s.vless.trim().is_empty() {
        probes.push(Probe {
            id: "vpn",
            route_svc: "",
            url: "https://www.gstatic.com/generate_204".into(),
            header: None,
        });
    }
    probes
}

pub(super) fn route_client(route: &Route, timeout: Duration) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(crate::net::user_agent())
        .connect_timeout(Duration::from_secs(10))
        .timeout(timeout);
    match route {
        Route::Direct => builder = builder.dns_resolver(std::sync::Arc::new(jarvis_cloud::RouterDns::new())),
        Route::Tunnel(t) => {
            let proxy = reqwest::Proxy::all(format!("socks5h://{}", t.socks))
                .map_err(|e| e.to_string())?
                .basic_auth(&t.user, &t.pass);
            builder = builder.proxy(proxy);
        }
        Route::Blocked(reason) => return Err(reason.clone()),
    }
    builder.build().map_err(|e| e.to_string())
}

fn gemini_key_invalid(body: &[u8]) -> bool {
    if let Ok(value) = serde_json::from_slice::<Value>(body) {
        let details_invalid = value["error"]["details"]
            .as_array()
            .is_some_and(|details| details.iter().any(|detail| detail["reason"] == "API_KEY_INVALID"));
        let message_invalid = value["error"]["message"]
            .as_str()
            .is_some_and(|message| message.to_ascii_lowercase().contains("api key not valid"));
        return details_invalid || message_invalid;
    }
    let text = String::from_utf8_lossy(body);
    text.contains("API_KEY_INVALID") || text.to_ascii_lowercase().contains("api key not valid")
}

async fn run_probe(route: Route, probe: Probe) -> (&'static str, Value) {
    let client = match route_client(&route, PROBE_TIMEOUT) {
        Ok(client) => client,
        Err(error) => return (probe.id, json!({"ok": false, "error": error})),
    };
    let started = Instant::now();
    let mut request = client.get(&probe.url);
    if let Some((name, value)) = probe.header {
        request = request.header(name, value);
    }
    let mut resp = match request.send().await {
        Ok(resp) => resp,
        Err(e) => return (probe.id, json!({"ok": false, "error": crate::net::short(&e)})),
    };
    let code = resp.status().as_u16();
    let ms = started.elapsed().as_millis() as u64;
    let ok = (200..300).contains(&code);
    let key_invalid = if probe.id == "gemini" && code == 400 {
        let mut body = Vec::new();
        while body.len() < 16 * 1024 {
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    let remaining = (16 * 1024) - body.len();
                    body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                }
                Ok(None) | Err(_) => break,
            }
        }
        gemini_key_invalid(&body)
    } else {
        false
    };
    let mut res = json!({"ok": ok, "code": code, "ms": ms});
    if code == 401 || (probe.id == "gemini" && code == 400 && key_invalid) {
        res["error"] = json!("ключ не подошёл");
    } else if code == 403 {
        res["error"] = json!("доступ запрещён — похоже, сервис видит российский/белорусский адрес, нужен VLESS");
    } else if !ok {
        res["error"] = json!(format!("ответ {code}"));
    }
    (probe.id, res)
}

/// Проверить доступность настроенных сервисов (и VPN при отсутствии сервисов) через текущие маршруты.
pub async fn test_net(State(app): State<App>) -> Response {
    let s = app.store.get();
    let youtube = app.plugins.provider("youtube").is_ok();
    let probes = select_probes(&s, youtube);
    let order: Vec<&'static str> = probes.iter().map(|p| p.id).collect();
    let mut set = tokio::task::JoinSet::new();
    for probe in probes {
        let route = app.proxy.route(probe.route_svc);
        set.spawn(run_probe(route, probe));
    }
    let mut results = HashMap::with_capacity(order.len());
    while let Some(joined) = set.join_next().await {
        if let Ok((id, value)) = joined {
            results.insert(id, value);
        }
    }
    let mut out = Map::with_capacity(order.len());
    for id in order {
        if let Some(value) = results.remove(id) {
            out.insert(id.to_string(), value);
        }
    }
    super::reply(StatusCode::OK, Value::Object(out))
}

fn sanitize_sub_error(err: String, url: &str) -> String {
    if url.len() >= 6 && err.contains(url) {
        err.replace(url, "[REDACTED]")
    } else {
        err
    }
}

pub async fn add_subscription(State(app): State<App>, Json(input): Json<Value>) -> Response {
    let url = input
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let custom_name = input
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .chars()
        .take(80)
        .collect::<String>();
    let send_hwid = input.get("send_hwid").and_then(Value::as_bool).unwrap_or(false);

    if let Err(e) = crate::vpn_sub::validate_sub_url(url) {
        return bad(e);
    }

    let existing = app.store.with(|s| {
        (
            s.vpn_subscriptions.len(),
            s.vpn_subscriptions.iter().any(|sub| sub.url == url),
        )
    });
    if existing.1 {
        return bad("Эта подписка уже добавлена");
    }
    if existing.0 >= crate::vpn_sub::MAX_SUBSCRIPTIONS {
        return bad(format!(
            "Можно сохранить не больше {} подписок",
            crate::vpn_sub::MAX_SUBSCRIPTIONS
        ));
    }

    let headers = send_hwid.then(|| app.store.with(|s| crate::vpn_sub::device_headers(&s.session_key)));
    let (default_name, header_title, parsed) =
        match crate::vpn_sub::fetch_subscription(url, &app.proxy, headers.as_ref()).await {
            Ok(res) => res,
            Err(e) => return bad(sanitize_sub_error(e, url)),
        };
    let nodes = crate::vpn_sub::validate_nodes(&app.plugins, parsed.links, Default::default()).await;
    let name = if !custom_name.is_empty() {
        custom_name
    } else if let Some(t) = header_title {
        t
    } else {
        default_name
    };
    let sub = crate::settings::VpnSubscription {
        id: crate::vpn_sub::new_sub_id(),
        name,
        url: url.to_string(),
        updated_at: jiff::Timestamp::now().as_second(),
        error: String::new(),
        send_hwid,
        fingerprint: Default::default(),
        nodes,
    };
    let view = app.store.with(|s| crate::vpn_sub::subscription_view(&sub, s.vless.trim()));
    if let Err(e) = app.store.update(|s| -> Result<(), std::io::Error> {
        if s.vpn_subscriptions.iter().any(|x| x.url == sub.url) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Эта подписка уже добавлена",
            ));
        }
        if s.vpn_subscriptions.len() >= crate::vpn_sub::MAX_SUBSCRIPTIONS {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "Можно сохранить не больше {} подписок",
                    crate::vpn_sub::MAX_SUBSCRIPTIONS
                ),
            ));
        }
        s.vpn_subscriptions.push(sub.clone());
        Ok(())
    }) {
        return bad(e.to_string());
    }
    super::reply(
        StatusCode::OK,
        json!({
            "ok": true,
            "subscription": view,
            "skipped_other": parsed.skipped_other,
        }),
    )
}

pub async fn refresh_subscription(
    State(app): State<App>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let opt_json = if body.is_empty() {
        None
    } else {
        serde_json::from_slice::<Value>(&body).ok()
    };
    let Some(sub) = app
        .store
        .with(|s| s.vpn_subscriptions.iter().find(|x| x.id == id).cloned())
    else {
        return super::reply(StatusCode::NOT_FOUND, json!({"ok": false, "error": "Подписка не найдена"}));
    };

    let req_send_hwid = opt_json
        .as_ref()
        .and_then(|v| v.get("send_hwid"))
        .and_then(Value::as_bool);
    let send_hwid = req_send_hwid.unwrap_or(sub.send_hwid);
    let headers = send_hwid.then(|| app.store.with(|s| crate::vpn_sub::device_headers(&s.session_key)));
    let (default_name, header_title, parsed) =
        match crate::vpn_sub::fetch_subscription(&sub.url, &app.proxy, headers.as_ref()).await {
            Ok(res) => res,
            Err(e) => {
                let safe_err = sanitize_sub_error(e, &sub.url);
                let _ = app.store.update(|s| -> Result<(), std::io::Error> {
                    if let Some(entry) = s.vpn_subscriptions.iter_mut().find(|x| x.id == id) {
                        entry.error = safe_err.clone();
                        if let Some(flag) = req_send_hwid {
                            entry.send_hwid = flag;
                        }
                    }
                    Ok(())
                });
                return bad(safe_err);
            }
        };
    let nodes = crate::vpn_sub::validate_nodes(&app.plugins, parsed.links, sub.fingerprint).await;
    let now = jiff::Timestamp::now().as_second();
    let mut updated_view = Value::Null;
    if let Err(e) = app.store.update(|s| -> Result<(), std::io::Error> {
        let active_link = s.vless.trim().to_string();
        if let Some(entry) = s.vpn_subscriptions.iter_mut().find(|x| x.id == id) {
            if entry.fingerprint != sub.fingerprint {
                return Err(std::io::Error::other("Профиль TLS изменился; обновите подписку снова"));
            }
            entry.nodes = nodes.clone();
            entry.updated_at = now;
            entry.error.clear();
            entry.send_hwid = send_hwid;
            if (entry.name.is_empty() || entry.name == default_name)
                && let Some(t) = &header_title
            {
                entry.name = t.clone();
            }
            updated_view = crate::vpn_sub::subscription_view(entry, &active_link);
        }
        Ok(())
    }) {
        return bad(e.to_string());
    }
    super::reply(
        StatusCode::OK,
        json!({
            "ok": true,
            "subscription": updated_view,
            "skipped_other": parsed.skipped_other,
        }),
    )
}

pub async fn delete_subscription(State(app): State<App>, Path(id): Path<String>) -> Response {
    let mut removed = false;
    if let Err(e) = app.store.update(|s| -> Result<(), std::io::Error> {
        let before = s.vpn_subscriptions.len();
        s.vpn_subscriptions.retain(|x| x.id != id);
        removed = s.vpn_subscriptions.len() < before;
        Ok(())
    }) {
        return bad(e.to_string());
    }
    if !removed {
        return super::reply(StatusCode::NOT_FOUND, json!({"ok": false, "error": "Подписка не найдена"}));
    }
    ok()
}

pub async fn subscription_fingerprint(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(input): Json<Value>,
) -> Response {
    let Ok(fingerprint) = serde_json::from_value::<crate::settings::SubscriptionFingerprint>(
        input["fingerprint"].clone(),
    ) else {
        return bad("Укажите профиль TLS");
    };
    let (sub, active) = app.store.with(|s| {
        (s.vpn_subscriptions.iter().find(|sub| sub.id == id).cloned(), s.vless.clone())
    });
    let Some(sub) = sub else {
        return super::reply(StatusCode::NOT_FOUND, json!({"ok": false, "error": "Подписка не найдена"}));
    };
    if fingerprint == sub.fingerprint {
        return ok();
    }
    let next = sub.nodes.iter()
        .find(|node| crate::vpn_sub::effective_link(&node.link, sub.fingerprint) == active.trim())
        .map(|node| crate::vpn_sub::effective_link(&node.link, fingerprint))
        .filter(|link| link != active.trim());
    if let Some(link) = &next {
        let provider = match crate::vpn::vpn_provider(&app.plugins) {
            Ok(provider) => provider,
            Err(error) => return bad(error),
        };
        if let Err(error) = provider.request("vpn.validate", json!({"link": link}), Duration::from_secs(5)).await {
            return bad(sanitize_sub_error(error, link));
        }
    }
    let links: Vec<_> = sub.nodes.iter().map(|node| node.link.clone()).collect();
    let nodes = crate::vpn_sub::validate_nodes(&app.plugins, links, fingerprint).await;
    if let Err(error) = app.store.update(|s| -> Result<(), std::io::Error> {
        let entry = s.vpn_subscriptions.iter_mut().find(|sub| sub.id == id)
            .ok_or_else(|| std::io::Error::other("Подписка не найдена"))?;
        if entry.fingerprint != sub.fingerprint || entry.updated_at != sub.updated_at
            || !entry.nodes.iter().map(|n| &n.link).eq(sub.nodes.iter().map(|n| &n.link))
            || s.vless != active
        {
            return Err(std::io::Error::other("Настройки изменились; повтори"));
        }
        entry.fingerprint = fingerprint;
        entry.nodes = nodes;
        if let Some(link) = &next {
            s.vless = link.to_string();
        }
        Ok(())
    }) {
        return bad(error.to_string());
    }
    if next.is_some() {
        app.proxy.refresh(&app.plugins).await;
    }
    ok()
}

pub async fn select_subscription_node(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(input): Json<Value>,
) -> Response {
    let node_id = input
        .get("node_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if node_id.is_empty() {
        return bad("Нужен параметр node_id");
    }
    let found = app.store.with(|s| {
        s.vpn_subscriptions
            .iter()
            .find(|sub| sub.id == id)
            .and_then(|sub| sub.nodes.iter().find(|n| n.id == node_id).map(|node| {
                (node.clone(), crate::vpn_sub::effective_link(&node.link, sub.fingerprint).into_owned())
            }))
    });
    let Some((node, link)) = found else {
        return super::reply(StatusCode::NOT_FOUND, json!({"ok": false, "error": "Узел не найден"}));
    };
    if !node.supported {
        let reason = if node.error.is_empty() {
            "Этот узел не поддерживается плагином VPN".to_string()
        } else {
            node.error.clone()
        };
        return bad(reason);
    }
    match app.proxy.set_link(&app.plugins, &link).await {
        Ok(()) => ok(),
        Err(e) => bad(sanitize_sub_error(e, &link)),
    }
}

async fn tcp_latency(host: &str, port: u16, timeout: Duration) -> Value {
    if host.trim().is_empty() || port == 0 {
        return json!({"ok": false, "error": "неверный адрес узла"});
    }
    let started = Instant::now();
    match tokio::time::timeout(timeout, tokio::net::TcpStream::connect((host, port))).await {
        Ok(Ok(_)) => json!({"ok": true, "ms": started.elapsed().as_millis() as u64, "mode": "tcp"}),
        Ok(Err(e)) => json!({"ok": false, "error": format!("TCP: {e}")}),
        Err(_) => json!({"ok": false, "error": "таймаут"}),
    }
}

async fn probe_sub_node(
    provider: Option<crate::plugins::Runtime>,
    node: crate::settings::VpnSubNode,
) -> (String, Value) {
    if !node.supported {
        return (
            node.id,
            json!({
                "ok": false,
                "error": if node.error.is_empty() { "не поддерживается".to_string() } else { node.error },
            }),
        );
    }
    if let Some(p) = provider {
        match p
            .request(
                "vpn.probe",
                json!({"link": node.link, "timeout_ms": 5000}),
                Duration::from_secs(6),
            )
            .await
        {
            Ok(val) => {
                let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);
                let mut res = json!({"ok": ok});
                if let Some(ms) = val.get("ms").and_then(Value::as_u64) {
                    res["ms"] = json!(ms);
                }
                if let Some(mode) = val.get("mode").and_then(Value::as_str) {
                    res["mode"] = json!(mode);
                }
                if let Some(err) = val.get("error").and_then(Value::as_str)
                    && !err.is_empty()
                {
                    res["error"] = json!(sanitize_sub_error(err.to_string(), &node.link));
                }
                return (node.id, res);
            }
            Err(_) => {}
        }
    }
    let res = tcp_latency(&node.host, node.port, Duration::from_secs(4)).await;
    (node.id, res)
}

pub async fn ping_subscription(State(app): State<App>, Path(id): Path<String>, body: Bytes) -> Response {
    let filter: Option<HashSet<String>> = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|v| v.get("node_ids").and_then(Value::as_array).cloned())
        .map(|arr| {
            arr.into_iter()
                .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect()
        });
    let Some(sub) = app
        .store
        .with(|s| s.vpn_subscriptions.iter().find(|x| x.id == id).cloned())
    else {
        return super::reply(StatusCode::NOT_FOUND, json!({"ok": false, "error": "Подписка не найдена"}));
    };

    let fingerprint = sub.fingerprint;
    let targets: Vec<_> = sub
        .nodes
        .into_iter()
        .filter(|n| filter.as_ref().is_none_or(|f| f.contains(&n.id)))
        .map(|mut n| {
            n.link = crate::vpn_sub::effective_link(&n.link, fingerprint).into_owned();
            n
        })
        .collect();
    let provider = crate::vpn::vpn_provider(&app.plugins).ok();
    let sem = Arc::new(Semaphore::new(4));
    let mut set = tokio::task::JoinSet::new();
    for node in targets {
        let permit = sem.clone();
        let prov = provider.clone();
        set.spawn(async move {
            let _guard = permit.acquire_owned().await.ok();
            probe_sub_node(prov, node).await
        });
    }
    let mut results = Map::new();
    while let Some(joined) = set.join_next().await {
        if let Ok((node_id, res)) = joined {
            results.insert(node_id, res);
        }
    }
    super::reply(StatusCode::OK, json!({"ok": true, "results": Value::Object(results)}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn select_probes_covers_configured_services_and_vpn_fallback() {
        let mut s = Settings::default();
        assert!(select_probes(&s, false).is_empty());

        s.vless = "vless://00112233-4455-6677-8899-aabbccddeeff@example.com:443".into();
        let vpn_only = select_probes(&s, false);
        assert_eq!(vpn_only.len(), 1);
        assert_eq!(vpn_only[0].id, "vpn");
        assert_eq!(vpn_only[0].route_svc, "");

        s.chatgpt = json!({"refresh": "rt", "account": "acc"});
        s.gemini_key = "gem-key".into();
        let partial = select_probes(&s, true);
        let partial_ids: Vec<_> = partial.iter().map(|p| p.id).collect();
        assert_eq!(partial_ids, vec!["chatgpt", "gemini", "youtube"]);
        assert!(!partial_ids.contains(&"openai"));

        s.openai_key = "oa-key".into();
        s.grok_key = "grok-key".into();
        s.elevenlabs_key = "el-key".into();
        let all = select_probes(&s, true);
        let all_ids: Vec<_> = all.iter().map(|p| p.id).collect();
        assert_eq!(
            all_ids,
            vec!["chatgpt", "openai", "gemini", "grok", "elevenlabs", "youtube"]
        );
    }

    #[tokio::test]
    async fn run_probe_reports_blocked_route_without_network() {
        let probe = Probe {
            id: "openai",
            route_svc: "openai",
            url: "http://127.0.0.1:1/unreachable".into(),
            header: None,
        };
        let (id, res) = run_probe(Route::Blocked("плагин VPN запускается".into()), probe).await;
        assert_eq!(id, "openai");
        assert_eq!(res["ok"], false);
        assert_eq!(res["error"], "плагин VPN запускается");
    }

    #[tokio::test]
    async fn run_probe_maps_http_statuses_and_headers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let responses = [
                ("HTTP/1.1 200 OK", "{}"),
                ("HTTP/1.1 204 No Content", ""),
                ("HTTP/1.1 401 Unauthorized", "{}"),
                ("HTTP/1.1 403 Forbidden", "{}"),
                (
                    "HTTP/1.1 400 Bad Request",
                    r#"{"error":{"details":[{"reason":"API_KEY_INVALID"}]}}"#,
                ),
                ("HTTP/1.1 500 Internal Server Error", "err"),
            ];
            for (idx, (status_line, body)) in responses.into_iter().enumerate() {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut raw = Vec::new();
                while !raw.ends_with(b"\r\n\r\n") {
                    raw.push(socket.read_u8().await.unwrap());
                    assert!(raw.len() < 8192);
                }
                if idx == 0 {
                    let headers = String::from_utf8(raw).unwrap().to_ascii_lowercase();
                    assert!(headers.contains("authorization: bearer test-token\r\n"));
                }
                let payload = format!(
                    "{status_line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(payload.as_bytes()).await.unwrap();
                socket.shutdown().await.unwrap();
            }
        });

        let base = format!("http://{addr}");

        let (id, ok_res) = run_probe(
            Route::Direct,
            Probe {
                id: "openai",
                route_svc: "openai",
                url: format!("{base}/ok"),
                header: Some(("Authorization", "Bearer test-token".into())),
            },
        )
        .await;
        assert_eq!(id, "openai");
        assert_eq!(ok_res["ok"], true);
        assert_eq!(ok_res["code"], 200);
        assert!(ok_res["ms"].is_u64());
        assert!(ok_res.get("error").is_none());

        let (id, no_content) = run_probe(
            Route::Direct,
            Probe {
                id: "youtube",
                route_svc: "youtube",
                url: format!("{base}/204"),
                header: None,
            },
        )
        .await;
        assert_eq!(id, "youtube");
        assert_eq!(no_content["ok"], true);
        assert_eq!(no_content["code"], 204);
        assert!(no_content.get("error").is_none());

        let (_, unauth) = run_probe(
            Route::Direct,
            Probe {
                id: "openai",
                route_svc: "openai",
                url: format!("{base}/401"),
                header: None,
            },
        )
        .await;
        assert_eq!(unauth["ok"], false);
        assert_eq!(unauth["code"], 401);
        assert_eq!(unauth["error"], "ключ не подошёл");

        let (_, forbidden) = run_probe(
            Route::Direct,
            Probe {
                id: "grok",
                route_svc: "grok",
                url: format!("{base}/403"),
                header: None,
            },
        )
        .await;
        assert_eq!(forbidden["ok"], false);
        assert_eq!(forbidden["code"], 403);
        assert!(forbidden["error"].as_str().unwrap().contains("VLESS"));

        let (_, gem_invalid) = run_probe(
            Route::Direct,
            Probe {
                id: "gemini",
                route_svc: "gemini",
                url: format!("{base}/400"),
                header: Some(("x-goog-api-key", "bad".into())),
            },
        )
        .await;
        assert_eq!(gem_invalid["ok"], false);
        assert_eq!(gem_invalid["code"], 400);
        assert_eq!(gem_invalid["error"], "ключ не подошёл");

        let (_, server_err) = run_probe(
            Route::Direct,
            Probe {
                id: "elevenlabs",
                route_svc: "elevenlabs",
                url: format!("{base}/500"),
                header: None,
            },
        )
        .await;
        assert_eq!(server_err["ok"], false);
        assert_eq!(server_err["code"], 500);
        assert_eq!(server_err["error"], "ответ 500");

        server.await.unwrap();
    }

    #[tokio::test]
    async fn tcp_latency_and_probe_sub_node_never_expose_links() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept = tokio::spawn(async move {
            let _ = listener.accept().await;
        });

        let secret_link = format!(
            "vless://secret-uuid-999@127.0.0.1:{}?type=tcp&security=none#MyNode",
            addr.port()
        );
        let node = crate::settings::VpnSubNode {
            id: "node1".into(),
            link: secret_link.clone(),
            name: "MyNode".into(),
            host: "127.0.0.1".into(),
            port: addr.port(),
            network: "tcp".into(),
            security: "none".into(),
            sni: String::new(),
            supported: true,
            error: String::new(),
        };
        let (nid, res) = probe_sub_node(None, node).await;
        assert_eq!(nid, "node1");
        assert_eq!(res["ok"], true);
        assert!(res["ms"].is_u64());
        assert_eq!(res["mode"], "tcp");
        assert!(!res.to_string().contains("secret-uuid-999"));
        assert!(!res.to_string().contains("vless://"));
        let _ = accept.await;
    }
}
