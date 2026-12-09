//! Управление Bluetooth на колонке поверх BlueZ (D-Bus) и `bluealsa-aplay`.

use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::process::Command;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BtStatus {
    pub supported: bool,
    pub powered: bool,
    pub discoverable: bool,
    pub pairable: bool,
    pub alias: String,
    pub connected: Vec<String>,
}

fn norm(s: &str) -> String {
    s.to_lowercase()
        .replace('ё', "е")
        .chars()
        .map(|c| if c.is_alphanumeric() || c.is_whitespace() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Быстрое распознавание голосовой команды для Bluetooth без LLM.
/// `Some(true)` -> включить видимость/сопряжение, `Some(false)` -> выключить Bluetooth/видимость.
pub fn parse_bt_command(text: &str) -> Option<bool> {
    let norm_s = norm(text).replace("блю туз", "блютуз").replace("блю тус", "блютус");
    let mut words: Vec<&str> = norm_s.split_whitespace().collect();
    while words
        .first()
        .is_some_and(|w| matches!(*w, "эй" | "слушай" | "так" | "ну" | "грок" | "grok" | "джарвис" | "jarvis" | "пожалуйста" | "давай" | "а"))
    {
        words.remove(0);
    }
    while words.last().is_some_and(|w| *w == "пожалуйста") {
        words.pop();
    }
    let clean = words.join(" ");
    if clean.is_empty()
        || ["как ", "почему ", "зачем ", "что ", "расскажи ", "есть ли ", "где "].iter().any(|q| clean.starts_with(q))
        || words.contains(&"ли")
    {
        return None;
    }
    let has_bt = words
        .iter()
        .any(|w| w.starts_with("блютуз") || w.starts_with("блютус") || w.starts_with("bluetooth"));
    let has = |stems: &[&str]| words.iter().any(|w| stems.iter().any(|s| w.starts_with(s)));
    if has_bt {
        if has(&["выключ", "выруб", "отключ", "останов", "убери", "спрячь"]) {
            return Some(false);
        }
        if has(&["включ", "вруб", "запуст", "активир", "подключ", "найд", "сопряг", "сопряж", "поиск", "открой", "стань", "сделай", "дай", "разреш", "режим"]) {
            return Some(true);
        }
        return None;
    }
    if clean.contains("режим сопряжен") || clean.contains("стань видимой") {
        return Some(true);
    }
    None
}

#[cfg(unix)]
fn dbus_prop_set(prop: &str, typ: &str, val: &str) -> bool {
    let arg = format!("variant:{typ}:{val}");
    Command::new("dbus-send")
        .args([
            "--system",
            "--print-reply",
            "--dest=org.bluez",
            "/org/bluez/hci0",
            "org.freedesktop.DBus.Properties.Set",
            "string:org.bluez.Adapter1",
            &format!("string:{prop}"),
            &arg,
        ])
        .output()
        .is_ok_and(|o| o.status.success())
}

#[cfg(unix)]
fn dbus_prop_get_all() -> Option<String> {
    let out = Command::new("dbus-send")
        .args([
            "--system",
            "--print-reply",
            "--dest=org.bluez",
            "/org/bluez/hci0",
            "org.freedesktop.DBus.Properties.GetAll",
            "string:org.bluez.Adapter1",
        ])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn parse_dbus_adapter_props(raw: &str) -> BtStatus {
    let mut st = BtStatus {
        supported: true,
        ..Default::default()
    };
    let bool_of = |key: &str| -> bool {
        if let Some(i) = raw.find(&format!("\"{key}\"")) {
            let slice = &raw[i..raw.len().min(i + 120)];
            if let Some(b) = slice.find("boolean ") {
                return slice[b + 8..].trim_start().starts_with("true");
            }
        }
        false
    };
    st.powered = bool_of("Powered");
    st.discoverable = bool_of("Discoverable");
    st.pairable = bool_of("Pairable");
    if let Some(i) = raw.find("\"Alias\"").or_else(|| raw.find("\"Name\"")) {
        let slice = &raw[i..raw.len().min(i + 160)];
        if let Some(q1) = slice.find("string \"") {
            let rest = &slice[q1 + 8..];
            if let Some(q2) = rest.find('"') {
                st.alias = rest[..q2].to_string();
            }
        }
    }
    st
}

/// Имя для Bluetooth: без управляющих символов, 1–32 символа.
pub fn clean_name(name: &str) -> Option<String> {
    let name = name.trim();
    (!name.is_empty() && name.chars().count() <= 32 && !name.chars().any(char::is_control)).then(|| name.to_string())
}

#[cfg(unix)]
fn current_alias() -> Option<String> {
    let out = Command::new("dbus-send")
        .args([
            "--system",
            "--print-reply",
            "--dest=org.bluez",
            "/org/bluez/hci0",
            "org.freedesktop.DBus.Properties.Get",
            "string:org.bluez.Adapter1",
            "string:Alias",
        ])
        .output()
        .ok()?;
    let raw = String::from_utf8_lossy(&out.stdout);
    let i = raw.find("string \"")?;
    let rest = &raw[i + 8..];
    Some(rest[..rest.rfind('"')?].to_string())
}

/// Переименовать колонку в Bluetooth.
pub fn set_alias(name: &str) -> Result<String, String> {
    let Some(name) = clean_name(name) else {
        return Err("Имя должно быть от 1 до 32 символов.".into());
    };
    #[cfg(unix)]
    {
        if dbus_prop_set("Alias", "string", &name) {
            return Ok(format!("В Bluetooth колонка теперь называется «{name}»."));
        }
        Err("Не удалось переименовать колонку в Bluetooth.".into())
    }
    #[cfg(not(unix))]
    {
        let _ = name;
        Err("Bluetooth управляется только на колонке.".into())
    }
}

/// Держит имя из настроек: после загрузки штатные службы ставят своё («Алиса»), а BlueZ имя не хранит.
/// Первые 10 минут проверяем каждые 30 с, потом раз в 5 минут.
#[cfg(unix)]
pub fn keep_name(store: crate::settings::Store) {
    std::thread::spawn(move || {
        let started = std::time::Instant::now();
        loop {
            let early = started.elapsed() < std::time::Duration::from_secs(600);
            std::thread::sleep(std::time::Duration::from_secs(if early { 30 } else { 300 }));
            let Some(want) = clean_name(&store.with(|s| s.bt_name.clone())) else { continue };
            if current_alias().is_some_and(|now| now != want) && dbus_prop_set("Alias", "string", &want) {
                log::info!("bluetooth: имя колонки снова «{want}»");
            }
        }
    });
}

/// Плееры подключённых по Bluetooth устройств (AVRCP): пути вида `/org/bluez/hci0/dev_…/player0`.
pub fn parse_media_players(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = raw
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            let path = line.strip_prefix("object path \"")?.strip_suffix('"')?;
            let (_, tail) = path.rsplit_once('/')?;
            (path.starts_with("/org/bluez/") && path.contains("/dev_") && tail.starts_with("player")).then(|| path.to_string())
        })
        .collect();
    out.dedup();
    out
}

#[cfg(unix)]
fn dbus(args: &[&str]) -> Option<String> {
    let out = Command::new("dbus-send").args(["--system", "--print-reply", "--dest=org.bluez"]).args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(unix)]
fn media_players() -> Vec<String> {
    dbus(&["/", "org.freedesktop.DBus.ObjectManager.GetManagedObjects"])
        .map(|raw| parse_media_players(&raw))
        .unwrap_or_default()
}

#[cfg(unix)]
fn player_status(path: &str) -> String {
    dbus(&[path, "org.freedesktop.DBus.Properties.Get", "string:org.bluez.MediaPlayer1", "string:Status"])
        .and_then(|raw| {
            let i = raw.find("string \"")?;
            let rest = &raw[i + 8..];
            Some(rest[..rest.find('"')?].to_string())
        })
        .unwrap_or_default()
}

/// Кнопка паузы колонки для телефона, подключённого по Bluetooth, как на наушниках.
/// Играет телефон — ставим его на паузу. Иначе, если Джарвис сам ничего не играет и не ставил
/// музыку на паузу только что, продолжаем телефон. `None` — Bluetooth тут ни при чём.
pub fn media_button(jarvis_busy: bool) -> Option<&'static str> {
    #[cfg(unix)]
    {
        let players: Vec<(String, String)> = media_players().into_iter().map(|p| {
            let st = player_status(&p);
            (p, st)
        }).collect();
        if players.is_empty() {
            return None;
        }
        let playing: Vec<&String> = players.iter().filter(|(_, st)| st == "playing").map(|(p, _)| p).collect();
        if !playing.is_empty() {
            for p in playing {
                let _ = dbus(&[p, "org.bluez.MediaPlayer1.Pause"]);
            }
            return Some("pause");
        }
        if jarvis_busy {
            return None;
        }
        let (p, _) = players.iter().find(|(_, st)| st == "paused").or_else(|| players.first())?;
        dbus(&[p, "org.bluez.MediaPlayer1.Play"]).map(|_| "play")
    }
    #[cfg(not(unix))]
    {
        let _ = jarvis_busy;
        None
    }
}

pub fn status() -> BtStatus {
    #[cfg(unix)]
    {
        if let Some(raw) = dbus_prop_get_all() {
            let mut st = parse_dbus_adapter_props(&raw);
            if let Ok(out) = Command::new("bluetoothctl").args(["devices", "Connected"]).output() {
                if out.status.success() {
                    let s = String::from_utf8_lossy(&out.stdout);
                    for line in s.lines() {
                        if let Some(rest) = line.strip_prefix("Device ") {
                            let name = rest.splitn(2, ' ').nth(1).unwrap_or("").trim();
                            if !name.is_empty() {
                                st.connected.push(name.to_string());
                            }
                        }
                    }
                }
            }
            return st;
        }
    }
    BtStatus::default()
}

pub fn enable_pairing(alias: Option<&str>) -> Result<String, String> {
    #[cfg(unix)]
    {
        let p_ok = dbus_prop_set("Powered", "boolean", "true");
        let _ = dbus_prop_set("PairableTimeout", "uint32", "120");
        let _ = dbus_prop_set("DiscoverableTimeout", "uint32", "120");
        let pr_ok = dbus_prop_set("Pairable", "boolean", "true");
        let d_ok = dbus_prop_set("Discoverable", "boolean", "true");
        if let Some(name) = alias.map(str::trim).filter(|s| !s.is_empty() && !s.chars().any(char::is_control)) {
            let _ = dbus_prop_set("Alias", "string", name);
        }
        if p_ok && (pr_ok || d_ok) {
            let name = status().alias;
            return Ok(if name.is_empty() {
                "Bluetooth включён и открыт для подключения на 2 минуты.".into()
            } else {
                format!("Bluetooth включён: подключайтесь к «{name}» в течение 2 минут.")
            });
        }
        let bt = Command::new("bluetoothctl")
            .args(["--timeout", "3", "discoverable", "on"])
            .output();
        if bt.is_ok_and(|o| o.status.success()) {
            let _ = Command::new("bluetoothctl").args(["--timeout", "3", "pairable", "on"]).output();
            return Ok("Bluetooth включён для сопряжения.".into());
        }
        Err("Не удалось включить Bluetooth на этой колонке.".into())
    }
    #[cfg(not(unix))]
    {
        let _ = alias;
        Err("Bluetooth управляется только на колонке.".into())
    }
}

pub fn disable() -> Result<String, String> {
    #[cfg(unix)]
    {
        let d_ok = dbus_prop_set("Discoverable", "boolean", "false");
        let _ = dbus_prop_set("Pairable", "boolean", "false");
        let p_ok = dbus_prop_set("Powered", "boolean", "false");
        if d_ok || p_ok {
            return Ok("Bluetooth выключен.".into());
        }
        let bt = Command::new("bluetoothctl").args(["--timeout", "3", "power", "off"]).output();
        if bt.is_ok_and(|o| o.status.success()) {
            return Ok("Bluetooth выключен.".into());
        }
        Err("Не удалось выключить Bluetooth.".into())
    }
    #[cfg(not(unix))]
    {
        Err("Bluetooth управляется только на колонке.".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bt_voice_commands() {
        assert_eq!(parse_bt_command("Джарвис, включи блютуз"), Some(true));
        assert_eq!(parse_bt_command("подключи bluetooth пожалуйста"), Some(true));
        assert_eq!(parse_bt_command("выключи блютуз"), Some(false));
        assert_eq!(parse_bt_command("отключи bluetooth"), Some(false));
        assert_eq!(parse_bt_command("как подключить блютуз к телефону"), None);
        assert_eq!(parse_bt_command("включи свет"), None);
        assert_eq!(parse_bt_command("подключись по блютузу"), Some(true));
        assert_eq!(parse_bt_command("можешь включить блютус"), Some(true));
        assert_eq!(parse_bt_command("стань блютуз колонкой"), Some(true));
        assert_eq!(parse_bt_command("давай по bluetooth подключимся"), Some(true));
        assert_eq!(parse_bt_command("режим блютуз"), Some(true));
        assert_eq!(parse_bt_command("вырубай блютуз"), Some(false));
        assert_eq!(parse_bt_command("включен ли блютуз"), None);
        assert_eq!(parse_bt_command("что такое блютуз"), None);
        assert_eq!(parse_bt_command("подключи телефон к свету"), None);
    }

    #[test]
    fn finds_bluetooth_media_players() {
        let raw = r#"
         object path "/org/bluez"
         object path "/org/bluez/hci0"
         object path "/org/bluez/hci0/dev_F4_00_00_00_00_01"
                     variant                         object path "/org/bluez/hci0/dev_F4_00_00_00_00_01/player0"
         object path "/org/bluez/hci0/dev_F4_00_00_00_00_01/player0"
         object path "/org/bluez/hci0/dev_F4_00_00_00_00_01/sep55"
"#;
        assert_eq!(parse_media_players(raw), vec!["/org/bluez/hci0/dev_F4_00_00_00_00_01/player0".to_string()]);
        assert!(parse_media_players("").is_empty());
    }

    #[test]
    fn bluetooth_name_is_checked() {
        assert_eq!(clean_name("  Jarvis "), Some("Jarvis".into()));
        assert_eq!(clean_name(""), None);
        assert_eq!(clean_name("a\nb"), None);
        assert_eq!(clean_name(&"я".repeat(33)), None);
        assert_eq!(clean_name(&"я".repeat(32)), Some("я".repeat(32)));
    }

    #[test]
    fn parses_dbus_adapter_properties() {
        let sample = r#"
   array [
      dict entry(
         string "Alias"
         variant             string "Jarvis Speaker"
      )
      dict entry(
         string "Powered"
         variant             boolean true
      )
      dict entry(
         string "Discoverable"
         variant             boolean true
      )
      dict entry(
         string "Pairable"
         variant             boolean false
      )
   ]
"#;
        let st = parse_dbus_adapter_props(sample);
        assert!(st.supported);
        assert!(st.powered);
        assert!(st.discoverable);
        assert!(!st.pairable);
        assert_eq!(st.alias, "Jarvis Speaker");
    }
}
