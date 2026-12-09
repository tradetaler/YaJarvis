//! Плагин «Быстрые фразы»: после «Джарвис» ядро присылает звук пачками по 100 мс, плагин
//! передаёт его Vosk в домашней сети со списком фраз и говорит ядру, когда фраза узнана.
//! Сервер Vosk плагин находит сам: сначала по подсказкам ядра (адрес Home Assistant), потом
//! в своей подсети /24. Найденный адрес запоминает.

use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

pub const PORT: u16 = 2700;
const CONNECT_TIMEOUT: Duration = Duration::from_millis(900);
const SESSION_LIMIT: Duration = Duration::from_secs(15);
const MAX_PHRASES: usize = 400;
const SCAN_TIMEOUT: Duration = Duration::from_millis(350);

/// Фраза для Vosk: строчные, без знаков препинания, но с сохранением «ё»
/// (в словаре Vosk «ушёл» и «ёлка» могут быть отдельными словами без «е»).
pub fn clean_for_vosk(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Фраза для сравнения: строчные, «ё» → «е», без знаков препинания.
pub fn norm(s: &str) -> String {
    clean_for_vosk(s).replace('ё', "е")
}

fn match_phrase_text<'a>(raw: &str, pairs: &'a [(String, String)]) -> Option<(&'a str, &'a str, usize)> {
    if raw.contains("[unk]") {
        return None;
    }
    let t = norm(raw);
    if t.is_empty() {
        return None;
    }
    if let Some((orig, p_norm)) = pairs.iter().find(|(_, pn)| *pn == t) {
        Some((orig.as_str(), p_norm.as_str(), 0))
    } else if let Some(rest) = t
        .strip_prefix("грок ")
        .or_else(|| t.strip_prefix("джарвис "))
        && let Some((orig, p_norm)) = pairs.iter().find(|(_, pn)| *pn == rest)
    {
        Some((orig.as_str(), p_norm.as_str(), 1))
    } else {
        None
    }
}

/// Может ли распознанное начало фразы ещё стать одной из фраз (последнее слово может быть недоговорено).
/// `[unk]` и пустое начало не отвергаем: решит финальный результат.
fn could_become(raw: &str, pairs: &[(String, String)]) -> bool {
    if raw.contains("[unk]") {
        return true;
    }
    let t = norm(raw);
    let t = t
        .strip_prefix("грок")
        .or_else(|| t.strip_prefix("джарвис"))
        .map(str::trim)
        .unwrap_or(&t);
    let words: Vec<&str> = t.split_whitespace().collect();
    let Some((last, head)) = words.split_last() else { return true };
    pairs.iter().any(|(_, pn)| {
        let phrase: Vec<&str> = pn.split_whitespace().collect();
        phrase.len() >= words.len()
            && phrase.iter().zip(head).all(|(a, b)| a == b)
            && phrase[head.len()].starts_with(last)
    })
}

/// Сколько держится начало, которое не ведёт ни к одной фразе, прежде чем сдаться: частичные
/// результаты Vosk иногда переписывают первое слово.
const DOOMED_AFTER: Duration = Duration::from_millis(300);

/// Разбор одного ответа Vosk: только финальный результат `"text"`, без `[unk]`,
/// с точным совпадением фразы (допуская ведущее «джарвис ») и мягким порогом для коротких предлогов (<= 2 букв).
fn judge_detail(msg: &str, pairs: &[(String, String)]) -> Result<Option<String>, String> {
    let Ok(v) = serde_json::from_str::<Value>(msg) else {
        return Ok(None);
    };
    let Some(raw) = v["text"].as_str() else {
        return Ok(None);
    };
    let raw_trimmed = raw.trim();
    if raw_trimmed.is_empty() {
        return Ok(None);
    }
    if raw_trimmed.contains("[unk]") {
        return Err(format!("«{raw_trimmed}» содержит [unk]"));
    }
    let Some((orig, p_norm, skip_first)) = match_phrase_text(raw_trimmed, pairs) else {
        return Err(format!("«{}» не в списке фраз", norm(raw_trimmed)));
    };
    if let Some(words) = v["result"].as_array() {
        let expected_words: Vec<&str> = p_norm.split_whitespace().collect();
        if words.len() != expected_words.len() + skip_first {
            return Err(format!("«{orig}» слов {} вместо {}", words.len(), expected_words.len() + skip_first));
        }
        let mut content_sum = 0.0f64;
        let mut content_cnt = 0usize;
        let mut all_sum = 0.0f64;
        let mut all_cnt = 0usize;
        for (w, exp_word) in words[skip_first..].iter().zip(expected_words.iter()) {
            let conf = w["conf"].as_f64().unwrap_or(0.0);
            let is_short = exp_word.chars().count() <= 2;
            let min_req = if is_short { 0.45 } else { 0.72 };
            if conf < min_req {
                return Err(format!("«{orig}» слово «{exp_word}» conf={conf:.2}"));
            }
            if !is_short {
                content_sum += conf;
                content_cnt += 1;
            }
            all_sum += conf;
            all_cnt += 1;
        }
        let avg = if content_cnt > 0 {
            content_sum / content_cnt as f64
        } else {
            all_sum / all_cnt.max(1) as f64
        };
        if avg < 0.82 {
            return Err(format!("«{orig}» средняя conf={avg:.2}"));
        }
    }
    Ok(Some(orig.to_string()))
}

#[cfg(test)]
fn judge(msg: &str, pairs: &[(String, String)]) -> Option<String> {
    judge_detail(msg, pairs).ok().flatten()
}

enum Cmd {
    Audio(Vec<u8>),
    Finish(oneshot::Sender<()>),
}

struct Session {
    tx: mpsc::Sender<Cmd>,
    hit: Arc<Mutex<Option<String>>>,
    debug: Arc<Mutex<Option<String>>>,
    started: Instant,
}

pub struct Vosk {
    data: PathBuf,
    sessions: Mutex<HashMap<u64, Session>>,
    next: AtomicU64,
    found: Mutex<Option<String>>,
}

fn clean_url(raw: &str) -> Result<String, String> {
    let url = raw.trim();
    if url.is_empty() {
        return Ok(String::new());
    }
    let url = if url.contains("://") { url.to_string() } else { format!("ws://{url}") };
    if !(url.starts_with("ws://") || url.starts_with("wss://"))
        || url.len() > 200
        || url.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err("Адрес Vosk — вида ws://192.168.1.10:2700".into());
    }
    let host_part = url.split("://").nth(1).unwrap_or("");
    Ok(if host_part.contains(':') { url } else { format!("{}:{PORT}", url.trim_end_matches('/')) })
}

/// Адреса-подсказки от ядра: «http://192.168.1.5:8123» → 192.168.1.5.
fn hint_ips(params: &Value) -> Vec<Ipv4Addr> {
    params["hints"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|h| {
            let host = h.split("://").last().unwrap_or(h);
            let host = host.split(['/', ':']).next().unwrap_or("");
            host.parse::<Ipv4Addr>().ok()
        })
        .collect()
}

/// Свой адрес в домашней сети: UDP-«соединение» ничего не отправляет, только выбирает маршрут.
fn own_ip() -> Option<Ipv4Addr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    match s.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if ip.is_private() => Some(ip),
        _ => None,
    }
}

/// Отвечает ли по адресу именно Vosk: пустая сессия должна вернуть JSON с полем text.
async fn probe(url: &str) -> Result<(), String> {
    let run = async {
        let (mut ws, _) = tokio_tungstenite::connect_async(url).await.map_err(|e| e.to_string())?;
        ws.send(Message::Text(r#"{"config":{"sample_rate":16000}}"#.into())).await.map_err(|e| e.to_string())?;
        ws.send(Message::Binary(vec![0u8; 3200].into())).await.map_err(|e| e.to_string())?;
        ws.send(Message::Text(r#"{"eof":1}"#.into())).await.map_err(|e| e.to_string())?;
        while let Some(m) = ws.next().await {
            if let Ok(Message::Text(t)) = m
                && serde_json::from_str::<Value>(&t).is_ok_and(|v| v.get("text").is_some())
            {
                let _ = ws.close(None).await;
                return Ok(());
            }
        }
        Err("сервер ответил не как Vosk".to_string())
    };
    tokio::time::timeout(Duration::from_secs(3), run).await.map_err(|_| "Vosk не ответил вовремя".to_string())?
}

impl Vosk {
    pub fn new(data: PathBuf) -> Self {
        let found = std::fs::read_to_string(data.join("server.txt")).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        Self { data, sessions: Mutex::default(), next: AtomicU64::new(1), found: Mutex::new(found) }
    }

    pub async fn request(&self, p: Value) -> Result<Value, String> {
        match p["op"].as_str().unwrap_or("") {
            "start" => self.start(&p).await,
            "audio" => self.audio(&p).await,
            "finish" => self.finish(&p).await,
            "status" => Ok(self.status(&p, false).await),
            "discover" => Ok(self.status(&p, true).await),
            "settings.validate" => {
                let url = clean_url(p["settings"]["url"].as_str().unwrap_or(""))?;
                if !url.is_empty() {
                    probe(&url).await.map_err(|e| format!("{url}: {e}"))?;
                }
                Ok(json!({"url": url}))
            }
            _ => Err("Неизвестная команда плагина «Быстрые фразы»".into()),
        }
    }

    pub fn stop(&self) {
        self.sessions.lock().unwrap().clear();
    }

    fn remember(&self, url: &str) {
        *self.found.lock().unwrap() = Some(url.to_string());
        let _ = std::fs::write(self.data.join("server.txt"), url);
    }

    /// Адрес сервера: из настроек, иначе найденный раньше, иначе ищем в сети.
    async fn server(&self, p: &Value, force_scan: bool) -> Result<(String, &'static str), String> {
        let configured = clean_url(p["settings"]["url"].as_str().unwrap_or(""))?;
        if !configured.is_empty() {
            return Ok((configured, "settings"));
        }
        if !force_scan && let Some(url) = self.found.lock().unwrap().clone() {
            return Ok((url, "found"));
        }
        let url = self.scan(&hint_ips(p)).await.ok_or_else(|| {
            "Vosk-сервер не найден в домашней сети. Поставьте его (README плагина) или укажите адрес.".to_string()
        })?;
        self.remember(&url);
        Ok((url, "found"))
    }

    /// Ищем открытый порт 2700: сначала на подсказанных адресах, потом во всей подсети /24.
    async fn scan(&self, hints: &[Ipv4Addr]) -> Option<String> {
        let mut order: Vec<Ipv4Addr> = hints.to_vec();
        let mut nets: Vec<[u8; 3]> = hints.iter().map(|ip| [ip.octets()[0], ip.octets()[1], ip.octets()[2]]).collect();
        if let Some(ip) = own_ip() {
            let o = ip.octets();
            nets.push([o[0], o[1], o[2]]);
        }
        nets.dedup();
        for n in nets {
            for last in 1..=254u8 {
                let ip = Ipv4Addr::new(n[0], n[1], n[2], last);
                if !order.contains(&ip) {
                    order.push(ip);
                }
            }
        }
        let mut open = vec![];
        for chunk in order.chunks(128) {
            let tries = chunk.iter().map(|ip| async move {
                let addr = SocketAddr::new(IpAddr::V4(*ip), PORT);
                tokio::time::timeout(SCAN_TIMEOUT, tokio::net::TcpStream::connect(addr))
                    .await
                    .is_ok_and(|r| r.is_ok())
                    .then_some(*ip)
            });
            open.extend(futures_util::future::join_all(tries).await.into_iter().flatten());
            if !open.is_empty() && hints.iter().any(|h| open.contains(h)) {
                break;
            }
        }
        for ip in open {
            let url = format!("ws://{ip}:{PORT}");
            if probe(&url).await.is_ok() {
                return Some(url);
            }
        }
        None
    }

    async fn status(&self, p: &Value, force_scan: bool) -> Value {
        match self.server(p, force_scan).await {
            Ok((url, source)) => match probe(&url).await {
                Ok(()) => json!({"ok": true, "url": url, "source": source}),
                Err(e) => {
                    if source == "found" {
                        *self.found.lock().unwrap() = None;
                        let _ = std::fs::remove_file(self.data.join("server.txt"));
                    }
                    json!({"ok": false, "url": url, "source": source, "error": e})
                }
            },
            Err(e) => json!({"ok": false, "url": "", "error": e}),
        }
    }

    async fn start(&self, p: &Value) -> Result<Value, String> {
        let mut pairs: Vec<(String, String)> = Vec::new();
        let mut vosk_phrases: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for raw in p["phrases"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            let clean = clean_for_vosk(raw);
            if clean.is_empty() || !seen.insert(clean.clone()) {
                continue;
            }
            let n = clean.replace('ё', "е");
            let orig = raw.trim().to_string();
            pairs.push((if orig.is_empty() { clean.clone() } else { orig }, n));
            vosk_phrases.push(clean);
            if vosk_phrases.len() >= MAX_PHRASES {
                break;
            }
        }
        if vosk_phrases.is_empty() {
            return Err("Нет фраз-активаторов".into());
        }
        let rate = p["rate"].as_u64().filter(|r| (8000..=48000).contains(r)).unwrap_or(16000);
        let (url, source) = self.server(p, false).await?;
        let connected = tokio::time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async(url.as_str())).await;
        let ws = match connected {
            Ok(Ok((ws, _))) => ws,
            other => {
                if source == "found" {
                    *self.found.lock().unwrap() = None; // в следующий раз поищем заново
                }
                let why = match other {
                    Ok(Err(e)) => e.to_string(),
                    _ => "не ответил вовремя".into(),
                };
                return Err(format!("Vosk {url}: {why}"));
            }
        };
        let (mut sink, mut stream) = ws.split();
        let config = json!({"config": {"sample_rate": rate, "phrase_list": vosk_phrases}});
        sink.send(Message::Text(config.to_string().into())).await.map_err(|e| e.to_string())?;

        let has_longer: std::collections::HashSet<String> = pairs
            .iter()
            .filter(|(_, pn)| {
                let prefix = format!("{pn} ");
                pairs.iter().any(|(_, other)| other != pn && other.starts_with(&prefix))
            })
            .map(|(_, pn)| pn.clone())
            .collect();

        let (tx, mut rx) = mpsc::channel::<Cmd>(64);
        let hit = Arc::new(Mutex::new(None::<String>));
        let debug = Arc::new(Mutex::new(None::<String>));
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.sessions.lock().unwrap().insert(id, Session { tx, hit: hit.clone(), debug: debug.clone(), started: Instant::now() });
        tokio::spawn(async move {
            let mut finish: Option<oneshot::Sender<()>> = None;
            let mut stable_partial: Option<(String, tokio::time::Instant)> = None;
            // Начало фразы, которое уже не станет ни одной фразой: держится DOOMED_AFTER — отказываем
            // сразу, не дожидаясь конца речи (иначе ядро держит облако до 3 с).
            let mut doomed: Option<(String, tokio::time::Instant)> = None;
            let mut early_eof = false;
            let deadline = tokio::time::Instant::now() + SESSION_LIMIT;
            loop {
                let early_deadline = if !early_eof && finish.is_none()
                    && let Some((ref pn, since)) = stable_partial
                {
                    let wait = if has_longer.contains(pn) {
                        Duration::from_millis(480)
                    } else {
                        Duration::from_millis(140)
                    };
                    Some(since + wait)
                } else {
                    None
                };
                tokio::select! {
                    cmd = rx.recv(), if finish.is_none() && !early_eof => match cmd {
                        Some(Cmd::Audio(bytes)) => {
                            if sink.send(Message::Binary(bytes.into())).await.is_err() { break; }
                        }
                        Some(Cmd::Finish(done)) => {
                            let _ = sink.send(Message::Text(r#"{"eof":1}"#.into())).await;
                            finish = Some(done);
                        }
                        None => break,
                    },
                    _ = async {
                        match &doomed {
                            Some((_, since)) => tokio::time::sleep_until(*since + DOOMED_AFTER).await,
                            None => std::future::pending::<()>().await,
                        }
                    }, if doomed.is_some() && finish.is_none() && !early_eof => {
                        let part = doomed.take().map(|(p, _)| p).unwrap_or_default();
                        *debug.lock().unwrap() = Some(format!("«{}» не начало ни одной фразы", norm(&part)));
                        break;
                    },
                    _ = async {
                        if let Some(d) = early_deadline {
                            tokio::time::sleep_until(d).await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    }, if early_deadline.is_some() => {
                        early_eof = true;
                        stable_partial = None;
                        if sink.send(Message::Text(r#"{"eof":1}"#.into())).await.is_err() {
                            break;
                        }
                    },
                    msg = stream.next() => match msg {
                        Some(Ok(Message::Text(t))) => {
                            if t.contains("\"partial\"") {
                                let part = serde_json::from_str::<Value>(&t)
                                    .ok()
                                    .and_then(|v| v["partial"].as_str().map(str::to_string))
                                    .unwrap_or_default();
                                if could_become(&part, &pairs) {
                                    doomed = None;
                                } else if doomed.is_none() {
                                    doomed = Some((part.clone(), tokio::time::Instant::now()));
                                }
                                let matched = match_phrase_text(&part, &pairs).map(|(_, pn, _)| pn.to_string());
                                match matched {
                                    Some(pn) => {
                                        if stable_partial.as_ref().is_none_or(|(prev, _)| prev != &pn) {
                                            stable_partial = Some((pn, tokio::time::Instant::now()));
                                        }
                                    }
                                    None => stable_partial = None,
                                }
                            } else if t.contains("\"text\"") {
                                stable_partial = None;
                                match judge_detail(&t, &pairs) {
                                    Ok(Some(p)) => {
                                        *hit.lock().unwrap() = Some(p);
                                        break;
                                    }
                                    Err(why) => {
                                        *debug.lock().unwrap() = Some(why);
                                        if serde_json::from_str::<Value>(&t).ok()
                                            .and_then(|v| v["text"].as_str().map(|s| !s.trim().is_empty())) == Some(true)
                                        {
                                            break;
                                        }
                                    }
                                    Ok(None) => {}
                                }
                                if finish.is_some() || early_eof { break; }
                            }
                        }
                        Some(Ok(_)) => {}
                        _ => break,
                    },
                    _ = tokio::time::sleep_until(deadline) => break,
                }
            }
            let _ = sink.send(Message::Close(None)).await;
            if let Some(done) = finish {
                let _ = done.send(());
            }
        });
        Ok(json!({"session": id, "url": url}))
    }

    fn session(&self, p: &Value) -> Option<(mpsc::Sender<Cmd>, Arc<Mutex<Option<String>>>, Arc<Mutex<Option<String>>>)> {
        let id = p["session"].as_u64()?;
        let mut sessions = self.sessions.lock().unwrap();
        sessions.retain(|_, s| s.started.elapsed() < SESSION_LIMIT + Duration::from_secs(5));
        sessions.get(&id).map(|s| (s.tx.clone(), s.hit.clone(), s.debug.clone()))
    }

    async fn audio(&self, p: &Value) -> Result<Value, String> {
        let Some((tx, hit, debug)) = self.session(p) else {
            return Ok(json!({"done": true}));
        };
        if let Some(h) = hit.lock().unwrap().clone() {
            return Ok(json!({"hit": h}));
        }
        let pcm = base64::engine::general_purpose::STANDARD
            .decode(p["pcm"].as_str().unwrap_or(""))
            .map_err(|_| "pcm — base64".to_string())?;
        let alive = tx.send(Cmd::Audio(pcm)).await.is_ok();
        let h = hit.lock().unwrap().clone();
        let dbg = if h.is_none() && !alive { debug.lock().unwrap().clone() } else { None };
        Ok(json!({"hit": h, "done": !alive, "debug": dbg}))
    }

    async fn finish(&self, p: &Value) -> Result<Value, String> {
        let Some((tx, hit, debug)) = self.session(p) else {
            return Ok(json!({"hit": Value::Null}));
        };
        let (done, wait) = oneshot::channel();
        if tx.send(Cmd::Finish(done)).await.is_ok() {
            let _ = tokio::time::timeout(Duration::from_millis(700), wait).await;
        }
        if let Some(id) = p["session"].as_u64() {
            self.sessions.lock().unwrap().remove(&id);
        }
        let h = hit.lock().unwrap().clone();
        let dbg = if h.is_none() { debug.lock().unwrap().clone() } else { None };
        Ok(json!({"hit": h, "debug": dbg}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phrases_preserve_yo_and_match_normalized() {
        assert_eq!(clean_for_vosk("Я ушёл!"), "я ушёл");
        assert_eq!(norm("Я ушёл!"), "я ушел");
        assert_eq!(norm("Ёлка, зажгись"), "елка зажгись");
    }

    #[test]
    fn could_become_accepts_phrase_starts_and_rejects_others() {
        let list: Vec<(String, String)> = ["включи свет в коридоре", "выключи свет"].iter().map(|p| (p.to_string(), norm(p))).collect();
        assert!(could_become("", &list));
        assert!(could_become("джарвис", &list));
        assert!(could_become("включи", &list));
        assert!(could_become("джарвис включи св", &list));
        assert!(could_become("выключи свет", &list));
        assert!(could_become("[unk] включи", &list));
        assert!(!could_become("как роутер", &list));
        assert!(!could_become("следующий", &list));
        assert!(!could_become("включи музыку", &list));
        assert!(!could_become("выключи свет пожалуйста", &list));
    }

    #[test]
    fn ignores_partials_unk_mismatches_and_low_confidence() {
        let list = vec![
            ("включи пылесос".to_string(), norm("включи пылесос")),
            ("Я ушёл".to_string(), norm("Я ушёл")),
        ];
        // Частичные результаты игнорируются даже при многократном повторе.
        for _ in 0..5 {
            assert_eq!(judge(r#"{"partial":"включи пылесос"}"#, &list), None);
        }
        // Тег [unk] и посторонние фразы отвергаются.
        assert_eq!(judge(r#"{"text":"включи [unk]"}"#, &list), None);
        assert_eq!(judge(r#"{"text":"включи свет в коридоре"}"#, &list), None);
        assert_eq!(judge(r#"{"text":"[unk]"}"#, &list), None);
        // Низкая уверенность одного из слов или средней уверенности отвергаются.
        assert_eq!(
            judge(
                r#"{"text":"включи пылесос","result":[{"word":"включи","conf":1.0},{"word":"пылесос","conf":0.65}]}"#,
                &list
            ),
            None
        );
        assert_eq!(
            judge(
                r#"{"text":"включи пылесос","result":[{"word":"включи","conf":0.78},{"word":"пылесос","conf":0.78}]}"#,
                &list
            ),
            None
        );
        // Лишние слова в result отвергаются.
        assert_eq!(
            judge(
                r#"{"text":"включи пылесос","result":[{"word":"включи","conf":1.0},{"word":"пылесос","conf":1.0},{"word":"быстро","conf":1.0}]}"#,
                &list
            ),
            None
        );
        // Высокая уверенность принимается и с точным совпадением, и с ведущим «джарвис».
        assert_eq!(
            judge(
                r#"{"text":"включи пылесос","result":[{"word":"включи","conf":1.0},{"word":"пылесос","conf":0.95}]}"#,
                &list
            )
            .as_deref(),
            Some("включи пылесос")
        );
        assert_eq!(
            judge(
                r#"{"text":"джарвис включи пылесос","result":[{"word":"джарвис","conf":0.7},{"word":"включи","conf":1.0},{"word":"пылесос","conf":0.95}]}"#,
                &list
            )
            .as_deref(),
            Some("включи пылесос")
        );
        // Оригинальная фраза с «ё» возвращается, даже если сравнивалась как «е».
        assert_eq!(
            judge(
                r#"{"text":"я ушел","result":[{"word":"я","conf":1.0},{"word":"ушел","conf":0.96}]}"#,
                &list
            )
            .as_deref(),
            Some("Я ушёл")
        );
        // Короткий русский предлог (<= 2 букв) с conf >= 0.45 не режет фразу с высокой уверенностью основных слов.
        let corridor = vec![("включи свет в коридоре".to_string(), norm("включи свет в коридоре"))];
        assert_eq!(
            judge(
                r#"{"text":"включи свет в коридоре","result":[{"word":"включи","conf":0.95},{"word":"свет","conf":0.92},{"word":"в","conf":0.52},{"word":"коридоре","conf":0.88}]}"#,
                &corridor
            )
            .as_deref(),
            Some("включи свет в коридоре")
        );
        // Частичные ответы для раннего EOF распознаются как с «джарвис», так и без, и режутся при [unk].
        assert_eq!(match_phrase_text("Включи свет в коридоре", &corridor).map(|(o, _, s)| (o, s)), Some(("включи свет в коридоре", 0)));
        assert_eq!(match_phrase_text("джарвис включи свет в коридоре", &corridor).map(|(o, _, s)| (o, s)), Some(("включи свет в коридоре", 1)));
        assert_eq!(match_phrase_text("включи свет [unk]", &corridor), None);
    }

    #[test]
    fn urls_and_hints_are_normalized() {
        assert_eq!(clean_url("192.168.1.5").unwrap(), "ws://192.168.1.5:2700");
        assert_eq!(clean_url("ws://h:2701").unwrap(), "ws://h:2701");
        assert_eq!(clean_url("").unwrap(), "");
        assert!(clean_url("http://x").is_err());
        let ips = hint_ips(&json!({"hints": ["http://192.168.1.80:8123", "bad", "10.0.0.7"]}));
        assert_eq!(ips, [Ipv4Addr::new(192, 168, 1, 80), Ipv4Addr::new(10, 0, 0, 7)]);
    }

    /// Живой сервер: JARVIS_VOSK=ws://адрес:2700 cargo test -p jarvis-vosk -- --ignored
    #[tokio::test]
    #[ignore]
    async fn real_server_answers_probe() {
        let url = std::env::var("JARVIS_VOSK").expect("JARVIS_VOSK");
        probe(&url).await.unwrap();
    }
}
