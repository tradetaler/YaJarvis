//! Home Assistant: самостоятельный модуль, без зависимости от ядра и Go.
mod automations;
mod commands;
mod control;
mod fast;
mod local;
mod phrases;
mod rooms;
mod scenes;
#[cfg(test)]
mod tests;
mod ws;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct Room {
    pub name: String,
    pub aliases: Vec<String>,
    pub vacuum: String,
    pub entity: String,
    pub room_ids: String,
    pub info_entity: String,
    pub info_room: String,
    pub result_entity: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub service_data: Value,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct Alias {
    pub name: String,
    pub entity_id: String,
    pub area: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct Config {
    pub url: String,
    pub token: String,
    pub insecure_tls: bool,
    pub rooms: Vec<Room>,
    pub aliases: Vec<Alias>,
    pub default_vacuum: String,
    pub exclude_domains: Vec<String>,
    pub exclude_entities: Vec<String>,
    /// Ручные правки устройств со страницы «Умный дом»: имя, комната, тип.
    pub devices: BTreeMap<String, DeviceOverride>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct DeviceOverride {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub room: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub kind: String,
}

/// Тип устройства, который задаёт пользователь: «основной свет» включается на «включи свет»,
/// «свет» — по имени и на «весь свет», «не свет» никогда не попадает в общий свет.
pub(crate) const DEVICE_KINDS: &[&str] = &["main_light", "light", "device"];
const MAX_DEVICE_OVERRIDES: usize = 2000;

impl DeviceOverride {
    fn is_empty(&self) -> bool {
        self.name.is_empty() && self.room.is_empty() && self.kind.is_empty()
    }
}

fn clean_label(raw: &str, what: &str) -> Result<String, String> {
    let v = raw.trim();
    if v.chars().count() > 60 || v.chars().any(char::is_control) {
        return Err(format!("{what}: до 60 символов, без переносов строк."));
    }
    Ok(v.to_string())
}

impl Config {
    fn apply_visibility(&mut self, args: &Value) -> Result<(), String> {
        let hidden = args["hidden"].as_bool().ok_or("Укажите видимость устройств")?;
        let ids = args["entity_ids"].as_array().ok_or("Укажите список устройств")?;
        let ids: std::collections::BTreeSet<&str> = ids.iter()
            .map(|id| id.as_str().filter(|id| valid_entity(id)).ok_or("Неверный entity_id"))
            .collect::<Result<_, _>>()?;
        self.exclude_entities.retain(|id| !ids.contains(id.as_str()));
        if hidden {
            self.exclude_entities.extend(ids.into_iter().map(str::to_owned));
        }
        Ok(())
    }

    /// Одна правка устройства со страницы «Умный дом». Пустые поля сбрасывают правку.
    fn apply_device_edit(&mut self, args: &Value) -> Result<(), String> {
        let id = args["entity_id"].as_str().unwrap_or("").trim().to_string();
        if !valid_entity(&id) {
            return Err("Неверный entity_id".into());
        }
        if let Some(hidden) = args["hidden"].as_bool() {
            self.exclude_entities.retain(|e| e != &id);
            if hidden {
                self.exclude_entities.push(id.clone());
            }
        }
        let mut o = self.devices.get(&id).cloned().unwrap_or_default();
        if let Some(name) = args["name"].as_str() {
            o.name = clean_label(name, "Имя")?;
        }
        if let Some(room) = args["room"].as_str() {
            o.room = clean_label(room, "Комната")?;
        }
        if let Some(kind) = args["kind"].as_str() {
            if !kind.is_empty() && !DEVICE_KINDS.contains(&kind) {
                return Err("Неизвестный тип устройства.".into());
            }
            o.kind = kind.to_string();
        }
        if o.is_empty() {
            self.devices.remove(&id);
        } else {
            self.devices.insert(id, o);
        }
        if self.devices.len() > MAX_DEVICE_OVERRIDES {
            return Err("Слишком много правок устройств.".into());
        }
        Ok(())
    }

    fn validate_devices(&self) -> Result<(), String> {
        if self.devices.len() > MAX_DEVICE_OVERRIDES {
            return Err("Слишком много правок устройств.".into());
        }
        for (id, o) in &self.devices {
            if !valid_entity(id) {
                return Err(format!("Неверный entity_id: {id}"));
            }
            clean_label(&o.name, "Имя")?;
            clean_label(&o.room, "Комната")?;
            if !o.kind.is_empty() && !DEVICE_KINDS.contains(&o.kind.as_str()) {
                return Err("Неизвестный тип устройства.".into());
            }
        }
        Ok(())
    }

    /// Одни и те же адрес и токен: WebSocket к HA можно не переподключать.
    fn same_connection(&self, other: &Config) -> bool {
        self.url == other.url && self.token == other.token && self.insecure_tls == other.insecure_tls
    }

    fn ready(&self) -> bool {
        !self.url.is_empty() && !self.token.is_empty()
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct Entity {
    pub entity_id: String,
    pub state: String,
    pub attributes: Value,
    pub last_updated: String,
    pub last_reported: String,
}

fn climate_mode_ru(mode: &str) -> &str {
    match mode {
        "cool" => "охлаждение",
        "heat" => "обогрев",
        "dry" => "осушение",
        "fan_only" => "вентиляция",
        "auto" | "heat_cool" => "авто",
        "off" => "выключено",
        _ => mode,
    }
}

fn weather_condition_ru(cond: &str) -> &str {
    match cond {
        "sunny" | "clear-night" => "ясно",
        "cloudy" => "облачно",
        "partlycloudy" => "малооблачно",
        "rainy" => "дождь",
        "pouring" => "ливень",
        "snowy" => "снег",
        "snowy-rainy" => "мокрый снег",
        "fog" => "туман",
        "lightning" | "lightning-rainy" => "гроза",
        "windy" | "windy-variant" => "ветрено",
        "hail" => "град",
        _ => cond,
    }
}

fn is_noisy_sub_switch(e: &Entity) -> bool {
    const NOISY: &[&str] = &[
        "_ai_cleaning",
        "_ai_managed",
        "_ai_wake_up",
        "_sweep_ai_",
        "_carpet_",
        "_mop_",
        "_detergent",
        "_cut_hair",
        "_defecation",
        "_dirt_detection",
        "_object_detection",
        "_floor_material",
        "_room_detection",
        "_real_scene",
        "_break_switch",
        "_edge_swing",
        "_auto_dust",
        "_auto_mop",
        "_auto_water",
        "_water_change",
        "_hot_water",
        "_night_fill",
        "_exit_remote",
        "_physical_control",
        "_no_disturb",
        "_dnd",
        "_child_lock",
        "_alarm",
        "_anti_mildew",
        "_adaptive_display",
        "_soft_wind",
        "_antimoroz",
        "_ochistka_",
        "_zvuk",
        "_ne_bespokoit",
        "_image_sensor_camera",
        "_autofocus",
        "_wiper",
        "_ir_lamp",
        "_resume_cleaning",
        "_repeat_wash",
        "_solid_dirt",
        "_liquid_dirt",
        "_brush_outswing",
        "_enable_mop",
    ];
    NOISY.iter().any(|s| e.entity_id.contains(s))
}

impl Entity {
    /// Тип из настроек устройства («main_light», «light», «device») или пусто — определить самому.
    pub(crate) fn kind(&self) -> &str {
        self.attributes["_jarvis_kind"].as_str().unwrap_or("")
    }
    pub(crate) fn name(&self) -> &str {
        self.attributes["friendly_name"]
            .as_str()
            .unwrap_or(&self.entity_id)
    }
    pub(crate) fn domain(&self) -> &str {
        self.entity_id.split('.').next().unwrap_or("")
    }
    fn in_context(&self) -> bool {
        match self.domain() {
            "vacuum" | "script" | "scene" | "light" | "fan" | "climate" | "cover"
            | "input_boolean" | "media_player" | "lock" | "weather" | "timer" | "person"
            | "camera" | "humidifier" | "water_heater" | "calendar" | "todo" => true,
            "switch" => !is_noisy_sub_switch(self),
            "binary_sensor" => matches!(
                self.attributes["device_class"].as_str(),
                Some(
                    "door"
                        | "window"
                        | "opening"
                        | "garage_door"
                        | "motion"
                        | "occupancy"
                        | "presence"
                        | "moisture"
                        | "smoke"
                        | "gas"
                        | "problem"
                        | "connectivity"
                )
            ) || self.entity_id.contains("motion")
                || self.entity_id.contains("door"),
            "sensor" => {
                if matches!(self.state.as_str(), "unknown" | "unavailable" | "") {
                    return false;
                }
                if matches!(
                    self.attributes["device_class"].as_str(),
                    Some(
                        "temperature"
                            | "humidity"
                            | "power"
                            | "energy"
                            | "battery"
                            | "illuminance"
                            | "pm25"
                            | "carbon_dioxide"
                            | "pressure"
                            | "data_rate"
                            | "speed"
                            | "voltage"
                            | "current"
                    )
                ) {
                    return true;
                }
                let has_unit = self.attributes["unit_of_measurement"]
                    .as_str()
                    .is_some_and(|u| !u.is_empty());
                has_unit
                    || self.entity_id.ends_with("_status")
                    || self.entity_id.ends_with("_current_stage")
                    || self.entity_id.contains("_wan_status")
            }
            _ => false,
        }
    }
    /// Календарь HA держит в атрибутах текущее или ближайшее событие.
    fn calendar_description(&self) -> String {
        let attr = |k: &str| {
            self.attributes[k]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        let Some(title) = attr("message") else {
            return "ближайших событий нет".into();
        };
        let when = |k: &str| attr(k).map(|t| t.strip_suffix(":00").unwrap_or(t).to_string());
        if self.state == "on" {
            match when("end_time") {
                Some(end) => format!("сейчас идёт «{title}» до {end}"),
                None => format!("сейчас идёт «{title}»"),
            }
        } else {
            match when("start_time") {
                Some(start) => format!("ближайшее событие «{title}» в {start}"),
                None => format!("ближайшее событие «{title}»"),
            }
        }
    }
    pub(crate) fn state_description(&self) -> String {
        if matches!(self.state.as_str(), "unknown" | "unavailable") {
            return state_text(&self.state).into();
        }
        let mut result = match self.domain() {
            "calendar" => return self.calendar_description(),
            "todo" => return format!("незавершённых дел: {}", self.state),
            "climate" => climate_mode_ru(&self.state).to_string(),
            "weather" => weather_condition_ru(&self.state).to_string(),
            "binary_sensor" => match (
                self.attributes["device_class"].as_str(),
                self.state.as_str(),
            ) {
                (Some("door" | "window" | "opening" | "garage_door"), "on") => "открыто".into(),
                (Some("door" | "window" | "opening" | "garage_door"), "off") => "закрыто".into(),
                (Some("motion" | "occupancy" | "presence"), "on") => "движение".into(),
                (Some("motion" | "occupancy" | "presence"), "off") => "тихо".into(),
                (Some("problem" | "smoke" | "gas" | "moisture" | "safety" | "tamper"), "on") => {
                    "тревога".into()
                }
                (Some("problem" | "smoke" | "gas" | "moisture" | "safety" | "tamper"), "off") => {
                    "норма".into()
                }
                (Some("connectivity" | "plug"), "on") => "в сети".into(),
                (Some("connectivity" | "plug"), "off") => "не в сети".into(),
                _ => state_text(&self.state).into(),
            },
            "lock" => match self.state.as_str() {
                "locked" => "заблокировано",
                "unlocked" => "разблокировано",
                "locking" => "закрывается",
                "unlocking" => "открывается",
                other => other,
            }
            .into(),
            _ => state_text(&self.state).to_string(),
        };
        if self.domain() == "sensor" {
            if let Some(unit) = self.attributes["unit_of_measurement"]
                .as_str()
                .filter(|s| !s.is_empty())
            {
                result += &format!(" {unit}");
            }
        } else if self.domain() == "climate" {
            for (key, label) in [
                ("current_temperature", "текущая температура"),
                ("temperature", "заданная температура"),
                ("current_humidity", "текущая влажность"),
            ] {
                if let Some(value) = self.attributes[key].as_f64() {
                    result += &format!("; {label}: {value}");
                    if key == "current_humidity" {
                        result.push('%');
                    } else if let Some(unit) = self.attributes["temperature_unit"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                    {
                        result += &format!(" {unit}");
                    }
                }
            }
            if let Some(fan) = self.attributes["fan_mode"].as_str().filter(|s| !s.is_empty()) {
                result += &format!("; вентилятор: {fan}");
            }
        } else if self.domain() == "humidifier" {
            if let Some(h) = self.attributes["current_humidity"].as_f64() {
                result += &format!("; текущая влажность: {h}%");
            }
            if let Some(target) = self.attributes["humidity"].as_f64() {
                result += &format!("; заданная влажность: {target}%");
            }
            if let Some(mode) = self.attributes["mode"].as_str().filter(|s| !s.is_empty()) {
                result += &format!("; режим: {mode}");
            }
        } else if self.domain() == "water_heater" {
            let unit = self.attributes["temperature_unit"]
                .as_str()
                .filter(|s| !s.is_empty());
            for (key, label) in [
                ("current_temperature", "текущая температура"),
                ("temperature", "заданная температура"),
            ] {
                if let Some(value) = self.attributes[key].as_f64() {
                    result += &format!("; {label}: {value}");
                    if let Some(u) = unit {
                        result += &format!(" {u}");
                    }
                }
            }
            if let Some(mode) = self.attributes["operation_mode"]
                .as_str()
                .filter(|s| !s.is_empty() && *s != self.state)
            {
                result += &format!("; режим: {mode}");
            }
        } else if self.domain() == "light" && self.state == "on" {
            if let Some(b) = self.attributes["brightness"].as_f64() {
                let pct = (b * 100.0 / 255.0).round() as u64;
                result += &format!(", {pct}%");
            }
            if let Some(k) = self.attributes["color_temp_kelvin"].as_u64() {
                result += &format!(", {k}K");
            }
        } else if self.domain() == "fan" && self.state == "on" {
            if let Some(pct) = self.attributes["percentage"].as_u64() {
                result += &format!(", {pct}%");
            }
            if let Some(preset) = self.attributes["preset_mode"].as_str().filter(|s| !s.is_empty())
            {
                result += &format!(" ({preset})");
            }
        } else if self.domain() == "cover" {
            if let Some(pos) = self.attributes["current_position"].as_u64() {
                result += &format!(" ({pos}%)");
            }
        } else if self.domain() == "vacuum" {
            if let Some(bat) = self.attributes["battery_level"].as_u64() {
                result += &format!(", заряд {bat}%");
            }
        } else if self.domain() == "weather" {
            if let Some(t) = self.attributes["temperature"].as_f64() {
                result += &format!(", {t}°C");
            }
            if let Some(h) = self.attributes["humidity"].as_f64() {
                result += &format!(", влажность {h}%");
            }
        } else if self.domain() == "timer" {
            if let Some(rem) = self.attributes["remaining"].as_str().filter(|s| !s.is_empty()) {
                result += &format!(" (осталось {rem})");
            } else if let Some(dur) = self.attributes["duration"].as_str().filter(|s| !s.is_empty()) {
                result += &format!(" ({dur})");
            }
        } else if self.domain() == "media_player" && self.state == "playing" {
            if let Some(title) = self.attributes["media_title"].as_str().filter(|s| !s.is_empty()) {
                result += &format!(" — {title}");
            }
        }
        result
    }
    fn newer_than(&self, requested: jiff::Timestamp) -> bool {
        [&self.last_updated, &self.last_reported]
            .iter()
            .any(|s| s.parse::<jiff::Timestamp>().is_ok_and(|v| v > requested))
    }
}

#[derive(Default)]
struct Cache {
    entities: Vec<Entity>,
    fetched: Option<Instant>,
    failed: Option<Instant>,
    phrases: Option<(Instant, Value)>,
    automation_configs: BTreeMap<String, (Instant, Arc<Value>)>,
}

pub(crate) struct Client {
    pub(crate) cfg: Config,
    pub(crate) http: reqwest::Client,
    pub(crate) cache: Mutex<Cache>,
    pub(crate) ws: Arc<ws::WsHandle>,
    pub(crate) local: local::LocalRules,
}

pub struct HomeAssistant {
    http: reqwest::Client,
    http_insecure: reqwest::Client,
    current: Mutex<Option<Arc<Client>>>,
    rules_dir: Option<std::path::PathBuf>,
}

pub fn validate_url(raw: &str) -> Result<String, String> {
    let mut u = reqwest::Url::parse(raw.trim()).map_err(|_| {
        "Укажите адрес Home Assistant, например http://192.168.1.10:8123".to_string()
    })?;
    if !["http", "https"].contains(&u.scheme())
        || u.host_str().is_none()
        || !u.username().is_empty()
        || u.password().is_some()
        || u.query().is_some()
        || u.fragment().is_some()
    {
        return Err("Неверный адрес Home Assistant".into());
    }
    let path = u.path().trim_end_matches('/').to_string();
    u.set_path(&path);
    Ok(u.to_string().trim_end_matches('/').into())
}

impl HomeAssistant {
    pub fn new() -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .dns_resolver(std::sync::Arc::new(jarvis_home_common::RouterDns::new()))
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|e| e.to_string())?;
        let http_insecure = reqwest::Client::builder()
            .dns_resolver(std::sync::Arc::new(jarvis_home_common::RouterDns::new()))
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .danger_accept_invalid_certs(true)
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            http,
            http_insecure,
            current: Mutex::default(),
            rules_dir: None,
        })
    }

    pub fn with_rules_dir(dir: std::path::PathBuf) -> Result<Self, String> {
        std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
        let mut plugin = Self::new()?;
        plugin.rules_dir = Some(dir);
        Ok(plugin)
    }

    pub fn stop(&self) {
        *self.current.lock().unwrap() = None;
    }

    fn client_for(&self, cfg: Config, ws: Arc<ws::WsHandle>) -> Client {
        let http = if cfg.insecure_tls {
            self.http_insecure.clone()
        } else {
            self.http.clone()
        };
        let local = local::LocalRules::open(self.rules_dir.as_deref(), &cfg.url);
        Client {
            cfg,
            http,
            local,
            cache: Mutex::default(),
            ws,
        }
    }

    pub async fn request(&self, p: Value) -> Result<Value, String> {
        tokio::time::timeout(Duration::from_secs(25), self.handle(p))
            .await
            .map_err(|_| "Home Assistant не ответил вовремя".to_string())?
    }

    async fn handle(&self, p: Value) -> Result<Value, String> {
        let op = p["op"].as_str().unwrap_or("");
        if op == "stop" {
            self.stop();
            return Ok(true.into());
        }
        let mut cfg: Config = serde_json::from_value(
            p.get("config")
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or(json!({})),
        )
        .map_err(|_| "Неверные настройки Home Assistant".to_string())?;
        if op == "device.update" {
            let args = &p["args"];
            if args.get("entity_ids").is_some() {
                cfg.apply_visibility(args)?;
            } else {
                cfg.apply_device_edit(args)?;
            }
            return serde_json::to_value(&cfg).map_err(|e| e.to_string());
        }
        if op == "settings.validate" {
            cfg.url = validate_url(&cfg.url)?;
            cfg.token = cfg.token.trim().into();
            let old: Config = serde_json::from_value(p["previous"].clone()).unwrap_or_default();
            if validate_url(&old.url).is_ok_and(|url| url == cfg.url) {
                if cfg.token.is_empty() { cfg.token = old.token; }
                if p["config"].get("exclude_entities").is_none() { cfg.exclude_entities = old.exclude_entities; }
                if p["config"].get("exclude_domains").is_none() { cfg.exclude_domains = old.exclude_domains; }
                if p["config"].get("devices").is_none() { cfg.devices = old.devices; }
            }
            cfg.validate_devices()?;
            if cfg.token.is_empty() {
                return Err(
                    "Вставь долгосрочный токен Home Assistant из профиля пользователя".into(),
                );
            }
            if cfg.rooms.len() > 100 {
                return Err("Слишком много комнат".into());
            }
            if cfg.aliases.len() > 200 {
                return Err("Слишком много псевдонимов".into());
            }
            for alias in &cfg.aliases {
                if alias.name.trim().is_empty() {
                    return Err("У каждого псевдонима должно быть название".into());
                }
                if !alias.entity_id.trim().is_empty() && !valid_entity(alias.entity_id.trim()) {
                    return Err(format!("Неверный entity_id в псевдониме «{}»", alias.name));
                }
            }
            let c = self.client_for(cfg, ws::spawn_idle());
            let entities = c.catalog(true).await?;
            if !c.cfg.default_vacuum.is_empty() && !entities.iter().any(|e| e.domain() == "vacuum" && e.entity_id == c.cfg.default_vacuum) {
                return Err("Выбранный пылесос не найден".into());
            }
            for r in &c.cfg.rooms {
                let known = |id: &str| entities.iter().any(|e| e.entity_id == id);
                if r.name.trim().is_empty()
                    || !valid_entity(&r.entity)
                    || !known(&r.entity)
                    || !["script", "notify", "text"]
                        .contains(&r.entity.split('.').next().unwrap_or(""))
                {
                    return Err(
                        "Выбери существующий сценарий или действие уборки для каждой комнаты"
                            .into(),
                    );
                }
                if !r.vacuum.is_empty()
                    && (!r.vacuum.starts_with("vacuum.") || !known(&r.vacuum))
                {
                    return Err("Выбранный пылесос не найден".into());
                }
                if !r.entity.starts_with("script.") && r.room_ids.trim().is_empty() {
                    return Err(
                        "Для действия уборки нужны номера комнат на карте пылесоса".into(),
                    );
                }
            }
            return serde_json::to_value(&c.cfg).map_err(|e| e.to_string());
        }
        let c = if !cfg.ready() {
            self.stop();
            Arc::new(self.client_for(cfg, ws::spawn_idle()))
        } else {
            let mut current = self.current.lock().unwrap();
            let reuse = current
                .as_ref()
                .filter(|c| c.cfg != cfg && c.cfg.same_connection(&cfg))
                .map(|c| c.ws.clone());
            if let Some(ws) = reuse {
                *current = Some(Arc::new(self.client_for(cfg, ws)));
            } else if current.as_ref().is_none_or(|c| c.cfg != cfg) {
                let http = if cfg.insecure_tls {
                    self.http_insecure.clone()
                } else {
                    self.http.clone()
                };
                let ws = ws::spawn(cfg.clone(), http);
                *current = Some(Arc::new(self.client_for(cfg, ws)));
            }
            current.as_ref().unwrap().clone()
        };
        let args = &p["args"];
        let text = args.as_str().unwrap_or("");
        match op {
            "catalog" => serde_json::to_value(c.catalog(args.as_bool().unwrap_or(false)).await?)
                .map_err(|e| e.to_string()),
            "info" => Ok(c.info().await),
            "create_scene" => Ok(c.create_scene(args).await?.into()),
            "run_scene" => {
                let id = args.as_str().unwrap_or("");
                if !valid_entity(id) || !matches!(id.split('.').next(), Some("scene" | "script")) {
                    return Err("Выберите сцену или скрипт Home Assistant.".into());
                }
                Ok(c.try_control(json!({"action": "turn_on", "entity_id": id})).await?.into())
            }
            "panel" => c.panel().await,
            "panel_control" => {
                let id = args["entity_id"].as_str().unwrap_or("");
                let action = args["action"].as_str().unwrap_or("");
                if !PANEL_ACTIONS.contains(&action) {
                    return Err("Это действие из панели недоступно.".into());
                }
                let mut cmd = json!({"action": action, "entity_id": id});
                for key in ["brightness_pct", "temperature", "position"] {
                    if let Some(n) = args[key].as_f64().filter(|n| n.is_finite() && (0.0..=100.0).contains(n)) {
                        cmd[key] = if key == "temperature" { json!(n) } else { json!(n.round() as u64) };
                    }
                }
                Ok(c.try_control(cmd).await?.into())
            }
            "rooms" => serde_json::to_value(c.discover_rooms().await?).map_err(|e| e.to_string()),
            "intent" => Ok(c.intent(text).into()),
            "command" => Ok(c.vacuum_command(text).await.into()),
            "fast" => {
                let speaker_room = p["room"].as_str().unwrap_or("");
                Ok(c.fast(text, speaker_room).await)
            }
            "control" => Ok(c
                .control(serde_json::from_str(text).unwrap_or(Value::Null))
                .await
                .into()),
            "alive" => {
                if !c.cfg.ready() {
                    return Ok(false.into());
                }
                {
                    let ws_st = c.ws.state.read().unwrap();
                    if ws_st.connected && !ws_st.entities.is_empty() {
                        return Ok(true.into());
                    }
                }
                let failed = {
                    let cache = c.cache.lock().unwrap();
                    cache.failed.is_some_and(|f| {
                        f.elapsed() < Duration::from_secs(60) && cache.fetched.is_none_or(|s| f > s)
                    })
                };
                if failed {
                    return Ok(false.into());
                }
                Ok(
                    tokio::time::timeout(Duration::from_millis(1500), c.catalog(false))
                        .await
                        .is_ok_and(|v| v.is_ok())
                        .into(),
                )
            }
            "context" => Ok(c.context().await.into()),
            "phrases" => c.phrases(p["args"].as_bool().unwrap_or(false)).await,
            "local_phrases" => Ok(c.local_phrases()),
            "run_phrase" => c.run_phrase(text).await,
            "sounds" => {
                let mut live = c.ws.state.write().unwrap();
                Ok(Value::Array(live.sounds.drain(..)
                    .filter(|(at, data)| at.elapsed() < Duration::from_secs(8) && data["target"] == text)
                    .map(|(_, data)| data).collect()))
            }
            "automations" => c.list_automations(args["local_only"] == true).await,
            "save_automation" => c.save_automation(args).await,
            "delete_automation" => c.delete_automation(text).await,
            "invalidate" => {
                *c.cache.lock().unwrap() = Cache::default();
                Ok(true.into())
            }
            _ => Err("Неизвестная команда Home Assistant".into()),
        }
    }
}

impl Client {
    pub(crate) async fn request_text(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<String, String> {
        let req = self.request_builder(method, path, body)?;
        let mut response = Self::send(req).await?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| "Ошибка чтения ответа Home Assistant".to_string())?
        {
            if bytes.len() + chunk.len() > 4 * 1024 * 1024 {
                return Err("Ответ Home Assistant больше 4 МиБ".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        String::from_utf8(bytes).map_err(|_| "Home Assistant вернул неверный текст".into())
    }

    fn request_builder(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> Result<reqwest::RequestBuilder, String> {
        if self.cfg.token.is_empty() {
            return Err("Home Assistant не подключён".into());
        }
        let base = validate_url(&self.cfg.url)?;
        let req = self.http.request(method, format!("{base}/api/{path}")).bearer_auth(&self.cfg.token);
        Ok(match body {
            Some(data) => req.json(&data),
            None => req,
        })
    }

    async fn send(req: reqwest::RequestBuilder) -> Result<reqwest::Response, String> {
        let response = req.send().await.map_err(|_| {
            "Home Assistant недоступен — проверь адрес и включён ли сервер".to_string()
        })?;
        if !response.status().is_success() {
            return Err(format!("Home Assistant ответил {}", response.status().as_u16()));
        }
        Ok(response)
    }

    pub(crate) async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, String> {
        let text = self.request_text(method, path, body).await?;
        if text.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text).map_err(|_| "Home Assistant вернул неверный JSON".into())
    }

    async fn info(&self) -> Value {
        if !self.cfg.ready() {
            return json!({"ws_connected": false, "entities": 0, "areas": 0, "scripts": 0});
        }
        let entities = self.catalog(false).await.unwrap_or_default();
        let st = self.ws.state.read().unwrap();
        let scripts = entities.iter().filter(|e| e.domain() == "script").count();
        let last_event_s = st.last_event.map(|t| t.elapsed().as_secs());
        json!({
            "ws_connected": st.connected,
            "entities": entities.len(),
            "areas": st.areas.len(),
            "scripts": scripts,
            "services_loaded": !st.script_fields.is_empty(),
            "last_event_ago_s": last_event_s,
        })
    }

    pub(crate) async fn catalog(&self, force: bool) -> Result<Vec<Entity>, String> {
        if !force {
            {
                let ws_st = self.ws.state.read().unwrap();
                if ws_st.connected && !ws_st.entities.is_empty() {
                    return Ok(self.with_overrides(ws_st.entities.values().cloned().collect()));
                }
            }
            let c = self.cache.lock().unwrap();
            if c.fetched
                .is_some_and(|t| t.elapsed() < Duration::from_secs(30))
            {
                return Ok(self.with_overrides(c.entities.clone()));
            }
        }
        let result = self
            .request(reqwest::Method::GET, "states", None)
            .await
            .and_then(|v| {
                serde_json::from_value::<Vec<Entity>>(v)
                    .map_err(|_| "Неверный список устройств Home Assistant".into())
            });
        match result {
            Ok(mut entities) => {
                entities.sort_by(|a, b| a.entity_id.cmp(&b.entity_id));
                {
                    let mut c = self.cache.lock().unwrap();
                    c.entities = entities.clone();
                    c.fetched = Some(Instant::now());
                }
                {
                    let mut ws_st = self.ws.state.write().unwrap();
                    if ws_st.connected {
                        ws_st.entities.clear();
                        for e in &entities {
                            if !e.entity_id.is_empty() {
                                ws_st.entities.insert(e.entity_id.clone(), e.clone());
                            }
                        }
                    }
                }
                Ok(self.with_overrides(entities))
            }
            Err(e) => {
                self.cache.lock().unwrap().failed = Some(Instant::now());
                Err(e)
            }
        }
    }

    pub(crate) async fn state(&self, id: &str) -> Result<Entity, String> {
        if !valid_entity(id) {
            return Err("Неверный entity_id".into());
        }
        let mut e: Entity = serde_json::from_value(
            self.request(reqwest::Method::GET, &format!("states/{id}"), None)
                .await?,
        )
        .map_err(|_| "Неверное состояние устройства".to_string())?;
        self.apply_override(&mut e);
        Ok(e)
    }

    /// Имя и тип из настроек устройства. Исходное имя HA остаётся в `_ha_name` для панели.
    fn apply_override(&self, e: &mut Entity) {
        let Some(o) = self.cfg.devices.get(&e.entity_id) else { return };
        if !e.attributes.is_object() {
            e.attributes = json!({});
        }
        if !o.name.is_empty() {
            let original = e.attributes["friendly_name"].clone();
            e.attributes["_ha_name"] = original;
            e.attributes["friendly_name"] = json!(o.name);
        }
        if !o.kind.is_empty() {
            e.attributes["_jarvis_kind"] = json!(o.kind);
        }
    }

    fn with_overrides(&self, mut entities: Vec<Entity>) -> Vec<Entity> {
        if !self.cfg.devices.is_empty() {
            for e in &mut entities {
                self.apply_override(e);
            }
        }
        entities
    }

    /// Комната устройства: сначала из настроек Джарвиса, потом из HA (сущность или её устройство).
    pub(crate) fn area_of<'a>(&self, st: &'a ws::LiveState, entity_id: &str) -> Option<&'a ws::AreaInfo> {
        let room = self.cfg.devices.get(entity_id).map(|o| o.room.as_str()).unwrap_or("");
        if !room.is_empty() {
            let r = norm(room);
            if let Some(a) = st.areas.values().find(|a| a.area_id == room || norm(&a.name) == r) {
                return Some(a);
            }
        }
        st.area_for_entity(entity_id)
    }

    pub(crate) async fn service(
        &self,
        domain: &str,
        service: &str,
        data: Value,
    ) -> Result<(), String> {
        self.request(
            reqwest::Method::POST,
            &format!("services/{domain}/{service}"),
            Some(data),
        )
        .await
        .map(|_| ())
    }

    pub(crate) async fn service_with_response(
        &self,
        domain: &str,
        service: &str,
        data: Value,
    ) -> Result<Value, String> {
        self.request(
            reqwest::Method::POST,
            &format!("services/{domain}/{service}?return_response"),
            Some(data),
        )
        .await
    }

    pub(crate) fn area_name_for(&self, entity_id: &str) -> Option<String> {
        let st = self.ws.state.read().unwrap();
        self.area_of(&st, entity_id).map(|a| a.name.clone())
    }

    pub(crate) fn area_aliases_for(&self, entity_id: &str) -> Vec<String> {
        let st = self.ws.state.read().unwrap();
        self.area_of(&st, entity_id).map(|a| a.aliases.clone()).unwrap_or_default()
    }

    pub(crate) fn resolve_area_id(&self, query: &str) -> Option<String> {
        self.ws.state.read().unwrap().resolve_area_id(query)
    }

    pub(crate) fn is_entity_excluded(&self, entity_id: &str) -> bool {
        let domain = entity_id.split('.').next().unwrap_or("");
        if self.cfg.exclude_domains.iter().any(|d| d == domain)
            || self.cfg.exclude_entities.iter().any(|id| id == entity_id)
        {
            return true;
        }
        self.ws.state.read().unwrap().is_hidden_or_disabled(entity_id)
    }

    pub(crate) fn is_excluded(&self, e: &Entity) -> bool {
        self.is_entity_excluded(&e.entity_id)
    }

    async fn context(&self) -> String {
        if !self.cfg.ready() {
            return String::new();
        }
        let Ok(Ok(entities)) =
            tokio::time::timeout(Duration::from_secs(3), self.catalog(false)).await
        else {
            return "\nHome Assistant подключён, но сейчас недоступен. Не утверждай, что действия выполнены.".into();
        };
        let needs_services = self.ws.state.read().unwrap().script_fields.is_empty();
        if needs_services
            && let Ok(base) = validate_url(&self.cfg.url)
            && let Ok(Some(fields)) = tokio::time::timeout(
                Duration::from_millis(800),
                ws::fetch_script_fields(&base, &self.cfg.token, &self.http),
            )
            .await
        {
            self.ws.state.write().unwrap().script_fields = fields;
        }

        const MAX_ENTITIES: usize = 400;
        const MAX_BYTES: usize = 32_000;
        let mut text = "\n\nHome Assistant: полный доступ к умному дому (search, get_state, history, render_template, set_climate, clean_room, call_service, batch). Для любого устройства или датчика, которого нет в кратком списке ниже, вызови action=\"search\" или \"render_template\". Уборка комнаты — clean_room и название комнаты; не заменяй её уборкой всей квартиры. Просьбу создать сценарий выполняй в Home Assistant: запомнить состояние устройств — create_scene; последовательность действий, которую запускают по имени, — create_script (name, steps); то, что должно срабатывать само по времени, закату/рассвету или датчику, — create_automation (name, triggers, conditions, steps). Перед созданием найди реальные entity_id через search и коротко повтори, что получилось.\n".to_string();

        let filtered: Vec<&Entity> = entities
            .iter()
            .filter(|e| !self.is_excluded(e) && e.in_context())
            .collect();

        let (area_names, script_fields): (BTreeMap<String, String>, BTreeMap<String, Vec<String>>) = {
            let st = self.ws.state.read().unwrap();
            let areas = filtered
                .iter()
                .filter_map(|e| {
                    self.area_of(&st, &e.entity_id)
                        .map(|a| (e.entity_id.clone(), a.name.clone()))
                })
                .collect();
            (areas, st.script_fields.clone())
        };

        let mut grouped: BTreeMap<String, Vec<&Entity>> = BTreeMap::new();
        for e in &filtered {
            let key = area_names.get(&e.entity_id).cloned().unwrap_or_default();
            grouped.entry(key).or_default().push(e);
        }

        let mut ordered_groups: Vec<(String, Vec<&Entity>)> = Vec::with_capacity(grouped.len());
        let ungrouped = grouped.remove("");
        for (area, list) in grouped {
            ordered_groups.push((area, list));
        }
        if let Some(list) = ungrouped {
            ordered_groups.push((String::new(), list));
        }

        let mut included = 0usize;
        'outer: for (area, list) in &ordered_groups {
            if !area.is_empty() {
                let header = format!("[{area}]\n");
                if text.len() + header.len() <= MAX_BYTES {
                    text += &header;
                }
            }
            for e in list {
                let extra = if e.domain() == "script" {
                    script_fields
                        .get(&e.entity_id)
                        .filter(|f| !f.is_empty())
                        .map(|f| format!(" (поля: {})", f.join(", ")))
                        .unwrap_or_default()
                } else {
                    match e.kind() {
                        "main_light" => " (основной свет)".to_string(),
                        "device" if matches!(e.domain(), "light" | "switch") => " (не свет)".to_string(),
                        _ => String::new(),
                    }
                };
                let line = format!(
                    "{} «{}»{}: {}\n",
                    e.entity_id,
                    e.name(),
                    extra,
                    e.state_description()
                );
                if included >= MAX_ENTITIES || text.len() + line.len() > MAX_BYTES {
                    break 'outer;
                }
                text += &line;
                included += 1;
            }
        }

        let has = |d: &str| filtered.iter().any(|e| e.domain() == d);
        if has("vacuum") {
            text += "Выключить пылесос означает остановить уборку: действие stop для vacuum. Переключатели дочерних функций не управляют питанием робота. ";
            if !self.cfg.default_vacuum.is_empty() {
                text += &format!("Пылесос по умолчанию: {}. ", self.cfg.default_vacuum);
            }
            text.push('\n');
        }
        if has("calendar") {
            text += "Календарь: новое событие — call_service calendar.create_event с entity_id календаря и data {summary, start_date_time, end_date_time в виде ГГГГ-ММ-ДД ЧЧ:ММ:СС; для события на весь день start_date и end_date (ГГГГ-ММ-ДД, end_date — следующий день); description и location по желанию}. Если время конца не названо, ставь на час позже начала. Прочитать события — call_service calendar.get_events с return_response=true и data {start_date_time, end_date_time}.\n";
        }
        if has("todo") {
            text += "Списки дел: добавить — call_service todo.add_item с entity_id списка и data {item, due_date или due_datetime по желанию}; отметить сделанным — todo.update_item с data {item, status: \"completed\"}; удалить — todo.remove_item с data {item}; прочитать — todo.get_items с return_response=true.\n";
        }
        if included < filtered.len() {
            text += &format!(
                "... и ещё {} устройств (полный каталог доступен через search).\n",
                filtered.len() - included
            );
        }
        for r in &self.cfg.rooms {
            let vac = if r.vacuum.is_empty() {
                "по умолчанию"
            } else {
                &r.vacuum
            };
            text += &format!(
                "Доступна уборка комнаты «{}» (пылесос {vac}).\n",
                r.name
            );
        }
        if !self.cfg.aliases.is_empty() {
            let list: Vec<String> = self
                .cfg
                .aliases
                .iter()
                .filter(|a| !a.entity_id.is_empty())
                .map(|a| format!("«{}» → {}", a.name, a.entity_id))
                .collect();
            if !list.is_empty() {
                text += &format!("Псевдонимы: {}.\n", list.join(", "));
            }
        }
        text
    }
}

/// Что панель может сделать с карточкой одной кнопкой.
const PANEL_ACTIONS: &[&str] = &[
    "turn_on", "turn_off", "toggle", "start", "stop", "pause", "return_to_base", "locate",
    "open_cover", "close_cover", "stop_cover", "press", "trigger", "lock", "unlock",
    "set_temperature", "set_cover_position",
];

impl Client {
    /// Страница «Умный дом»: карточки с комнатой, типом и правками пользователя.
    async fn panel(&self) -> Result<Value, String> {
        let entities = self.catalog(false).await?;
        let st = self.ws.state.read().unwrap();
        let keep = [
            "friendly_name", "unit_of_measurement", "device_class", "brightness",
            "current_temperature", "temperature", "battery_level", "last_triggered", "current_position",
            "hvac_modes", "min_temp", "max_temp", "color_mode", "icon",
        ];
        let cards: Vec<Value> = entities
            .iter()
            .map(|e| {
                let attrs: serde_json::Map<String, Value> = keep
                    .iter()
                    .filter_map(|k| {
                        e.attributes.get(*k).filter(|v| !v.is_null()).map(|v| (k.to_string(), v.clone()))
                    })
                    .collect();
                let o = self.cfg.devices.get(&e.entity_id).cloned().unwrap_or_default();
                let ha_name = e.attributes.get("_ha_name").and_then(Value::as_str).unwrap_or(e.name());
                let custom = !o.is_empty() || self.cfg.exclude_entities.contains(&e.entity_id);
                json!({
                    "entity_id": e.entity_id,
                    "state": e.state,
                    "attributes": attrs,
                    "name": e.name(),
                    "ha_name": ha_name,
                    "area": self.area_of(&st, &e.entity_id).map(|a| a.name.clone()).unwrap_or_default(),
                    "ha_area": st.area_for_entity(&e.entity_id).map(|a| a.name.clone()).unwrap_or_default(),
                    "kind": o.kind,
                    "auto_kind": fast::auto_kind(e),
                    "excluded": self.is_excluded(e),
                    "hidden_in_ha": st.is_hidden_or_disabled(&e.entity_id),
                    "custom": custom,
                    "device_id": st.entity_meta.get(&e.entity_id).and_then(|m| m.device_id.clone()).unwrap_or_default(),
                    "sub": is_noisy_sub_switch(e)
                        || st.entity_meta.get(&e.entity_id).is_some_and(|m| m.entity_category.as_deref().is_some_and(|c| !c.is_empty())),
                    "custom_name": o.name,
                    "room": o.room,
                })
            })
            .collect();
        let mut areas: Vec<String> = st.areas.values().map(|a| a.name.clone()).collect();
        areas.sort();
        let devices: serde_json::Map<String, Value> = st
            .devices
            .iter()
            .map(|(id, d)| {
                let area = st.devices_area.get(id).and_then(|a| st.areas.get(a)).map(|a| a.name.clone()).unwrap_or_default();
                (id.clone(), json!({"name": d.name, "manufacturer": d.manufacturer, "model": d.model, "via": d.via, "area": area}))
            })
            .collect();
        Ok(json!({"entities": cards, "areas": areas, "devices": devices, "live": st.connected}))
    }
}

pub(crate) fn valid_entity(id: &str) -> bool {
    let Some((d, n)) = id.split_once('.') else {
        return false;
    };
    !d.is_empty()
        && !n.is_empty()
        && d.bytes()
            .chain(n.bytes())
            .all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

pub(crate) fn norm(s: &str) -> String {
    s.to_lowercase()
        .replace('ё', "е")
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c.is_whitespace() {
                c
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn bare(s: &str) -> String {
    jarvis_home_common::parser::strip_lead(s)
}

pub(crate) fn state_text(s: &str) -> &str {
    match s {
        "cleaning" => "убирает",
        "docked" => "на базе",
        "returning" => "возвращается на базу",
        "paused" => "на паузе",
        "idle" => "ожидает",
        "on" => "включено",
        "off" => "выключено",
        "open" => "открыто",
        "closed" => "закрыто",
        "opening" => "открывается",
        "closing" => "закрывается",
        "active" => "активен",
        "playing" => "играет",
        "standby" => "в ожидании",
        "home" => "дома",
        "not_home" | "away" => "не дома",
        "unavailable" => "недоступно",
        "unknown" => "состояние пока неизвестно",
        _ => s,
    }
}
