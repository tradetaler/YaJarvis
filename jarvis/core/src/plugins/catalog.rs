//! Каталог официальных пакетов и открытых репозиториев из GitHub.

use futures_util::stream::{self, StreamExt};
use super::{Host, valid_category, valid_id};
use serde_json::{Value, json};
use std::{
    future::Future,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

pub const TOPIC: &str = "yajarvis-plugin";

pub fn official_url(path: &str) -> String {
    let reference = option_env!("JARVIS_CATALOG_REF").unwrap_or("main");
    official_url_at(reference, path)
}

fn official_url_at(reference: &str, path: &str) -> String {
    format!(
        "https://raw.githubusercontent.com/{}/{reference}/plugins/{path}",
        crate::DEFAULT_REPO
    )
}

pub fn github_api() -> String {
    std::env::var("JARVIS_GITHUB_API").unwrap_or_else(|_| "https://api.github.com".into())
}

pub fn github_web() -> String {
    std::env::var("JARVIS_GITHUB_WEB").unwrap_or_else(|_| "https://github.com".into())
}

pub fn valid_repo(r: &str) -> bool {
    let ok = |s: &str| {
        !s.is_empty()
            && s.len() <= 100
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
            && s != "."
            && s != ".."
    };
    r.split_once('/').is_some_and(|(a, b)| ok(a) && ok(b))
}

#[derive(Default)]
pub struct Cache {
    official: Source,
    community: Source,
}

#[derive(Default)]
struct Source {
    state: Mutex<Option<Snapshot>>,
}

struct Snapshot {
    items: Vec<Value>,
    error: String,
    checked: Instant,
}

impl Source {
    async fn get(
        &self,
        fresh: bool,
        fetch: impl Future<Output = Result<Vec<Value>, String>>,
    ) -> (Vec<Value>, String) {
        let requested = Instant::now();
        let mut state = self.state.lock().await;
        if let Some(snapshot) = state.as_ref() {
            let ttl = Duration::from_secs(if snapshot.error.is_empty() { 3600 } else { 300 });
            if snapshot.checked >= requested || (!fresh && snapshot.checked.elapsed() < ttl) {
                return (snapshot.items.clone(), snapshot.error.clone());
            }
        }
        let (items, error) = match fetch.await {
            Ok(items) => (items, String::new()),
            Err(error) => (
                state
                    .take()
                    .map(|snapshot| snapshot.items)
                    .unwrap_or_default(),
                error,
            ),
        };
        *state = Some(Snapshot {
            items: items.clone(),
            error: error.clone(),
            checked: Instant::now(),
        });
        (items, error)
    }
}

fn official_items(index: &Value) -> Result<Vec<Value>, String> {
    let entries = index["plugins"]
        .as_array()
        .filter(|items| !items.is_empty())
        .ok_or("GitHub вернул пустой каталог")?;
    let mut items = Vec::new();
    for mut item in entries.iter().cloned() {
        let id = item["id"]
            .as_str()
            .filter(|id| valid_id(id))
            .ok_or("Неверный ID в каталоге")?;
        if super::modules::is_embedded(id) {
            continue;
        }
        let supported = match item["kind"].as_str() {
            Some("rust") => true,
            Some("lua") => cfg!(feature = "lua"),
            _ => continue,
        };
        if !supported || items.iter().any(|known: &Value| known["id"] == id) {
            continue;
        }
        item["official"] = true.into();
        item["repo"] = crate::DEFAULT_REPO.into();
        if !item["category"].as_str().is_some_and(valid_category) {
            item["category"] = "other".into();
        }
        items.push(item);
    }
    if items.is_empty() {
        return Err("В каталоге нет пакетов для этой версии Джарвиса".into());
    }
    Ok(items)
}

async fn fetch_index(url: &str) -> Result<Vec<Value>, String> {
    let raw = tokio::time::timeout(
        Duration::from_secs(12),
        crate::net::download(url, 128 << 10),
    )
    .await
    .map_err(|_| "GitHub не ответил вовремя")??;
    let index = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    official_items(&index)
}

async fn fetch_official() -> Result<Vec<Value>, String> {
    let branch = official_url("index.json");
    if option_env!("JARVIS_PLUGIN_ASSETS").is_some() || crate::version() == "dev" {
        return fetch_index(&branch).await;
    }
    let tag = official_url_at(&format!("v{}", crate::version()), "index.json");
    let (branch, release) = tokio::join!(fetch_index(&branch), fetch_index(&tag));
    match (branch, release) {
        (Ok(mut items), Ok(released)) => {
            set_native_versions(&mut items, &released);
            Ok(items)
        }
        (Ok(mut items), Err(_)) => {
            set_native_versions(&mut items, &[]);
            Ok(items)
        }
        (Err(_), Ok(released)) => Ok(released),
        (Err(error), Err(_)) => embedded_official().map_err(|_| error),
    }
}

fn embedded_official() -> Result<Vec<Value>, String> {
    let index = serde_json::from_str(include_str!("../../../../plugins/index.json"))
        .map_err(|error| error.to_string())?;
    official_items(&index)
}

fn set_native_versions(items: &mut [Value], released: &[Value]) {
    for item in items.iter_mut().filter(|item| item["kind"] == "rust") {
        let published = released.iter().find(|row| row["id"] == item["id"] && row["kind"] == "rust");
        item["version"] = published.map_or(Value::Null, |row| row["version"].clone());
        item["reboot_on_update"] = published.map_or(Value::Null, |row| row["reboot_on_update"].clone());
    }
}

fn topic_category(topics: &[Value]) -> &str {
    topics
        .iter()
        .filter_map(Value::as_str)
        .filter_map(|t| t.strip_prefix("yajarvis-"))
        .find(|c| valid_category(c))
        .unwrap_or("other")
}

fn community_id(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    for prefix in ["yajarvis-plugin-", "jarvis-plugin-", "yajarvis-", "jarvis-"] {
        if let Some(rest) = lower.strip_prefix(prefix) && !rest.is_empty() {
            return rest.to_string();
        }
    }
    lower
}

#[derive(Debug, PartialEq, Eq)]
enum ReleaseProbe {
    Available(String),
    Unavailable,
    Uncertain,
}

fn parse_release_tag(location: &str) -> Option<&str> {
    let (_, tail) = location.split_once("/releases/tag/")?;
    let tag = tail.split(['?', '#']).next()?.trim_end_matches('/');
    (!tag.is_empty() && !tag.contains('/') && tag != "." && tag != "..").then_some(tag)
}

async fn probe_release_at(
    client: &reqwest::Client,
    web_base: &str,
    full: &str,
    arch: &str,
) -> ReleaseProbe {
    let base = web_base.trim_end_matches('/');
    let latest_url = format!("{base}/{full}/releases/latest");
    let Ok(Ok(resp)) = tokio::time::timeout(
        Duration::from_secs(6),
        client.head(&latest_url).send(),
    )
    .await
    else {
        return ReleaseProbe::Uncertain;
    };
    let tag = if resp.status().is_redirection() {
        let loc = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        match parse_release_tag(loc) {
            Some(tag) => tag.to_owned(),
            None => return ReleaseProbe::Unavailable,
        }
    } else if matches!(resp.status().as_u16(), 404 | 410) {
        return ReleaseProbe::Unavailable;
    } else {
        return ReleaseProbe::Uncertain;
    };

    let candidates = [
        format!("jarvis-plugin-{arch}.zip"),
        "jarvis-plugin.zip".to_string(),
    ];
    let mut all_not_found = true;
    for asset in &candidates {
        let asset_url = format!("{base}/{full}/releases/download/{tag}/{asset}");
        let Ok(Ok(resp)) = tokio::time::timeout(
            Duration::from_secs(6),
            client.head(&asset_url).send(),
        )
        .await
        else {
            all_not_found = false;
            continue;
        };
        let status = resp.status();
        if status.is_success() || status.is_redirection() {
            return ReleaseProbe::Available(tag);
        }
        if !matches!(status.as_u16(), 404 | 410) {
            all_not_found = false;
        }
    }
    if all_not_found {
        ReleaseProbe::Unavailable
    } else {
        ReleaseProbe::Uncertain
    }
}

async fn release_display_name(web_base: &str, repo: &str, tag: &str) -> Option<String> {
    let base = format!("{}/{repo}/raw/refs/tags/{tag}", web_base.trim_end_matches('/'));
    tokio::time::timeout(Duration::from_secs(3), async {
        for path in ["plugin.json", "plugin/plugin.json"] {
            let Ok(bytes) = crate::net::download(&format!("{base}/{path}"), 32 << 10).await else {
                continue;
            };
            let Ok(manifest) = serde_json::from_slice::<Value>(&bytes) else {
                continue;
            };
            if let Some(name) = manifest["name"].as_str().map(str::trim).filter(|name| {
                !name.is_empty() && name.chars().count() <= 120 && !name.chars().any(char::is_control)
            }) {
                return Some(name.to_owned());
            }
        }
        None
    })
    .await
    .ok()?
}

async fn fetch_community_from(
    api_base: &str,
    web_base: &str,
    arch: &str,
) -> Result<Vec<Value>, String> {
    let query = format!(
        "{}/search/repositories?per_page=60&sort=stars&q=topic%3A{TOPIC}+fork%3Atrue",
        api_base.trim_end_matches('/')
    );
    let response = crate::net::get_json(&query).await?;
    let repos = response["items"]
        .as_array()
        .ok_or("GitHub не вернул список репозиториев")?;
    let candidates: Vec<(String, Value)> = repos
        .iter()
        .filter_map(|repo| {
            let full = repo["full_name"].as_str()?;
            if repo["archived"].as_bool() == Some(true)
                || full.eq_ignore_ascii_case(crate::DEFAULT_REPO)
            {
                return None;
            }
            let name = repo["name"].as_str()?;
            let id = community_id(name);
            let category =
                topic_category(repo["topics"].as_array().map(Vec::as_slice).unwrap_or(&[]));
            Some((
                full.to_string(),
                json!({
                    "id": id,
                    "repo": full,
                    "name": name,
                    "description": repo["description"],
                    "author": repo["owner"]["login"],
                    "stars": repo["stargazers_count"],
                    "updated": repo["pushed_at"],
                    "url": repo["html_url"],
                    "category": category,
                    "official": false
                }),
            ))
        })
        .collect();
    let client = crate::net::direct_no_redirect();
    let probes: Vec<(Value, ReleaseProbe)> = stream::iter(candidates.into_iter().map(
        |(full, mut item)| async move {
            let probe = probe_release_at(client, web_base, &full, arch).await;
            if let ReleaseProbe::Available(tag) = &probe
                && let Some(name) = release_display_name(web_base, &full, tag).await
            {
                item["name"] = json!(name);
            }
            (item, probe)
        },
    ))
    .buffered(8)
    .collect()
    .await;
    Ok(probes
        .into_iter()
        .filter_map(|(item, probe)| (probe != ReleaseProbe::Unavailable).then_some(item))
        .collect())
}

async fn fetch_community() -> Result<Vec<Value>, String> {
    fetch_community_from(&github_api(), &github_web(), super::arch()).await
}

impl Host {
    pub async fn official_catalog(&self, fresh: bool) -> (Vec<Value>, String) {
        let (mut items, error) = self.catalog.official.get(fresh, fetch_official()).await;
        for (manifest, compiled) in super::modules::catalog() {
            items.retain(|item| item["id"] != manifest.id);
            let mut item = serde_json::to_value(manifest).expect("module manifest");
            item["official"] = true.into();
            item["repo"] = crate::DEFAULT_REPO.into();
            item["bundled"] = compiled.into();
            items.push(item);
        }
        (items, error)
    }

    pub async fn community_catalog(&self, fresh: bool) -> (Vec<Value>, String) {
        self.catalog.community.get(fresh, fetch_community()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::ready;

    #[test]
    fn official_native_versions_follow_the_firmware_release() {
        let mut items = vec![json!({"id":"chatgpt","kind":"rust","version":"0.2.5","name":"latest description"}),
            json!({"id":"future","kind":"rust","version":"1.0.0"}), json!({"id":"weather","kind":"lua","version":"1.2.0"})];
        set_native_versions(&mut items, &[json!({"id":"chatgpt","kind":"rust","version":"0.2.3"})]);
        assert_eq!(items[0]["version"], "0.2.3");
        assert_eq!(items[0]["name"], "latest description");
        assert!(items[1]["version"].is_null());
        assert_eq!(items[2]["version"], "1.2.0");
    }

    #[test]
    fn available_catalog_excludes_embedded_voice_and_tracks_lua_yandexhome() {
        let index = serde_json::from_str(include_str!("../../../../plugins/index.json")).unwrap();
        let items = official_items(&index).unwrap();
        for id in super::super::modules::EMBEDDED_VOICE_IDS {
            assert!(!items.iter().any(|item| item["id"] == *id), "{id}");
        }
        assert!(items.iter().any(|item| item["id"] == "yandexhome" && item["category"] == "home"));
        for id in ["homeassistant", "smartlife", "xiaomi"] {
            assert!(items.iter().any(|item| item["id"] == id && item["kind"] == "rust" && item["category"] == "home"));
        }
        for id in ["vpn", "training"] {
            assert!(items.iter().any(|item| item["id"] == id && item["kind"] == "rust" && item["category"] == "system"));
        }
        assert!(items.iter().any(|item| item["id"] == "youtube" && item["kind"] == "rust" && item["category"] == "media"));
        assert!(official_items(&json!({"plugins":[]})).is_err());
    }

    #[test]
    fn official_url_defaults_to_main_and_skips_embedded_voice_engines() {
        if option_env!("JARVIS_CATALOG_REF").is_none() {
            assert!(official_url("index.json").ends_with("/main/plugins/index.json"));
        }
        let mixed = json!({"plugins": [
            {"id": "chatgpt", "kind": "rust", "name": "ChatGPT"},
            {"id": "openai", "kind": "rust", "name": "OpenAI"},
            {"id": "gemini", "kind": "rust", "name": "Gemini"},
            {"id": "grok", "kind": "rust", "name": "Grok"},
            {"id": "elevenlabs", "kind": "rust", "name": "ElevenLabs"},
            {"id": "weather", "kind": "lua", "name": "Погода", "category": "info"}
        ]});
        let items = official_items(&mixed).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["id"], "weather");
    }

    #[tokio::test]
    async fn failed_refresh_keeps_the_last_valid_catalog() {
        let source = Source::default();
        let original = vec![json!({"id":"gemini"})];
        assert_eq!(
            source.get(false, ready(Ok(original.clone()))).await,
            (original.clone(), String::new())
        );
        let (items, error) = source.get(true, ready(Err("offline".into()))).await;
        assert_eq!(items, original);
        assert_eq!(error, "offline");
        let added = vec![json!({"id":"gemini"}), json!({"id":"new-provider"})];
        assert_eq!(
            source.get(true, ready(Ok(added.clone()))).await,
            (added, String::new())
        );
    }

    #[test]
    fn community_id_strips_yajarvis_and_plugin_prefixes() {
        assert_eq!(community_id("yajarvis-plugin-zapret2"), "zapret2");
        assert_eq!(community_id("jarvis-plugin-weather"), "weather");
        assert_eq!(community_id("yajarvis-zapret"), "zapret");
        assert_eq!(community_id("jarvis-radio"), "radio");
        assert_eq!(community_id("MyPlugin"), "myplugin");
    }

    #[test]
    fn parse_release_tag_handles_valid_tags_and_rejects_unreleased_redirects() {
        assert_eq!(
            parse_release_tag("https://github.com/Moby812/yajarvis-plugin-zapret2/releases/tag/v2.0.0"),
            Some("v2.0.0")
        );
        assert_eq!(
            parse_release_tag("https://github.com/a/b/releases/tag/v1.0.0?foo=bar"),
            Some("v1.0.0")
        );
        assert_eq!(
            parse_release_tag("https://github.com/Moby812/yajarvis-plugin-gigachat/releases"),
            None
        );
        assert_eq!(parse_release_tag("https://github.com/a/b/releases/tag/.."), None);
    }

    #[tokio::test]
    async fn community_catalog_filters_unreleased_and_incompatible_repos() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let search_body = json!({
            "items": [
                {
                    "full_name": "alice/yajarvis-plugin-arm64only",
                    "name": "yajarvis-plugin-arm64only",
                    "description": "arm64 plugin",
                    "owner": {"login": "alice"},
                    "stargazers_count": 10,
                    "pushed_at": "2026-12-01T00:00:00Z",
                    "html_url": format!("{base}/alice/yajarvis-plugin-arm64only"),
                    "topics": ["yajarvis-plugin", "yajarvis-assistant"],
                    "archived": false
                },
                {
                    "full_name": "bob/yajarvis-plugin-lua",
                    "name": "yajarvis-plugin-lua",
                    "description": "lua plugin",
                    "owner": {"login": "bob"},
                    "stargazers_count": 8,
                    "pushed_at": "2026-12-01T00:00:00Z",
                    "html_url": format!("{base}/bob/yajarvis-plugin-lua"),
                    "topics": ["yajarvis-plugin", "yajarvis-info"],
                    "archived": false
                },
                {
                    "full_name": "moby/yajarvis-plugin-gigachat",
                    "name": "yajarvis-plugin-gigachat",
                    "description": "no release yet",
                    "owner": {"login": "moby"},
                    "stargazers_count": 5,
                    "pushed_at": "2026-12-01T00:00:00Z",
                    "html_url": format!("{base}/moby/yajarvis-plugin-gigachat"),
                    "topics": ["yajarvis-plugin", "yajarvis-assistant"],
                    "archived": false
                },
                {
                    "full_name": "carol/yajarvis-plugin-emptyrel",
                    "name": "yajarvis-plugin-emptyrel",
                    "description": "release without zip assets",
                    "owner": {"login": "carol"},
                    "stargazers_count": 3,
                    "pushed_at": "2026-12-01T00:00:00Z",
                    "html_url": format!("{base}/carol/yajarvis-plugin-emptyrel"),
                    "topics": ["yajarvis-plugin"],
                    "archived": false
                },
                {
                    "full_name": "dave/yajarvis-plugin-flaky",
                    "name": "yajarvis-plugin-flaky",
                    "description": "transient 503",
                    "owner": {"login": "dave"},
                    "stargazers_count": 1,
                    "pushed_at": "2026-12-01T00:00:00Z",
                    "html_url": format!("{base}/dave/yajarvis-plugin-flaky"),
                    "topics": ["yajarvis-plugin"],
                    "archived": false
                }
            ]
        })
        .to_string();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let body = search_body.clone();
                let base_url = format!("http://{addr}");
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    let _method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("/");

                    let reply = if path.starts_with("/search/repositories") {
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    } else if path == "/alice/yajarvis-plugin-arm64only/releases/latest" {
                        format!(
                            "HTTP/1.1 302 Found\r\nLocation: {base_url}/alice/yajarvis-plugin-arm64only/releases/tag/v1.0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                    } else if path == "/alice/yajarvis-plugin-arm64only/releases/download/v1.0/jarvis-plugin-arm64.zip" {
                        "HTTP/1.1 302 Found\r\nLocation: https://cdn.example/arm64.zip\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                    } else if path == "/alice/yajarvis-plugin-arm64only/raw/refs/tags/v1.0/plugin/plugin.json" {
                        let manifest = json!({"id": "arm64only", "name": "Пульт для телевизора"}).to_string();
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{manifest}", manifest.len())
                    } else if path == "/bob/yajarvis-plugin-lua/releases/latest" {
                        format!(
                            "HTTP/1.1 302 Found\r\nLocation: {base_url}/bob/yajarvis-plugin-lua/releases/tag/v1.2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                    } else if path == "/bob/yajarvis-plugin-lua/releases/download/v1.2/jarvis-plugin.zip" {
                        "HTTP/1.1 302 Found\r\nLocation: https://cdn.example/lua.zip\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                    } else if path == "/bob/yajarvis-plugin-lua/raw/refs/tags/v1.2/plugin.json" {
                        let manifest = json!({"id": "lua", "name": "Проверка каталога"}).to_string();
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{manifest}", manifest.len())
                    } else if path == "/moby/yajarvis-plugin-gigachat/releases/latest" {
                        format!(
                            "HTTP/1.1 302 Found\r\nLocation: {base_url}/moby/yajarvis-plugin-gigachat/releases\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                    } else if path == "/carol/yajarvis-plugin-emptyrel/releases/latest" {
                        format!(
                            "HTTP/1.1 302 Found\r\nLocation: {base_url}/carol/yajarvis-plugin-emptyrel/releases/tag/v0.1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                    } else if path == "/dave/yajarvis-plugin-flaky/releases/latest" {
                        "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                    } else {
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                    };
                    let _ = sock.write_all(reply.as_bytes()).await;
                });
            }
        });

        let arm64 = fetch_community_from(&base, &base, "arm64").await.unwrap();
        let arm64_ids: Vec<_> = arm64.iter().filter_map(|x| x["id"].as_str()).collect();
        assert_eq!(arm64_ids, vec!["arm64only", "lua", "flaky"]);
        assert_eq!(arm64[0]["name"], "Пульт для телевизора");
        assert_eq!(arm64[1]["name"], "Проверка каталога");
        assert_eq!(arm64[2]["name"], "yajarvis-plugin-flaky");
        assert!(arm64.iter().all(|x| x.get("version").is_none()));

        let armv7 = fetch_community_from(&base, &base, "armv7").await.unwrap();
        let armv7_ids: Vec<_> = armv7.iter().filter_map(|x| x["id"].as_str()).collect();
        assert_eq!(armv7_ids, vec!["lua", "flaky"]);

        server.abort();
    }
}
