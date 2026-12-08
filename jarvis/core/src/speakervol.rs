//! Громкость самой колонки (её слышно у Алисы, музыки и Джарвиса). Ставим через Алису — «громче»/«тише»
//! беззвучными запросами, чтобы её шкала и кольцо остались в согласии; читаем из журнала Алисы и ALSA (Master).
//! Плюс ночной режим: пока ночь, громкость колонки не выше заданной.

use crate::{alice, led::Leds, settings::Store};
use std::{
    collections::{HashMap, VecDeque},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        LazyLock, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

const DIRECT_MASTER_PCT: [i64; 11] = [0, 15, 25, 35, 45, 55, 65, 75, 85, 93, 100];
/// На Станции 2 слышный регулятор — Digital. Старый установщик оставил его на 100%,
/// а панель меняла только Master, поэтому громкость не двигалась.
const STATION2_CONTROLS: &[&str] = &["Digital", "Master", "Soft Volume"];
static MUTED: AtomicBool = AtomicBool::new(false);

pub fn is_alice_available() -> bool {
    std::net::TcpStream::connect_timeout(&([127, 0, 0, 1], 9875).into(), Duration::from_millis(300)).is_ok()
}

pub fn direct_master_pct(lvl: i64) -> i64 {
    DIRECT_MASTER_PCT[lvl.clamp(0, 10) as usize]
}

pub fn master_level_from_pct(pct: i64) -> f64 {
    DIRECT_MASTER_PCT
        .iter()
        .enumerate()
        .min_by_key(|&(_, p)| (p - pct).abs())
        .map(|(i, _)| i as f64)
        .unwrap_or(4.0)
}

#[derive(Default)]
struct Vol {
    set: Option<i64>, // что попросили последним — пока шагаем к нему, панель показывает его
    set_at: Option<Instant>,
    busy: bool, // фоновый шагатель идёт к set
    // Уровень, который насчитали сами: журнал Алисы пишет уровень не на каждую смену (Мини 3),
    // поэтому помним, какой уровень при каком проценте Master.
    last_stamp: String,
    by_pct: HashMap<i64, f64>,
    // последний прочитанный процент Master (amixer — отдельный процесс, не чаще раза в 3 с)
    pct: Option<f64>,
    pct_at: Option<Instant>,
    pct_busy: bool,
    log_meta: [(u64, u64); 4],
    log_cached: (Option<f64>, String),
}

static VOL: LazyLock<Mutex<Vol>> = LazyLock::new(Mutex::default);
static LIVE_VOL: LazyLock<Mutex<Option<(f64, Instant)>>> = LazyLock::new(Mutex::default);

// Штатный распознаватель Алисы может услышать то же «тише»/«громче» чуть раньше
// или позже spotcmd. Даём ему закончить, прежде чем отправлять свой запрос.
const VOICE_GRACE: Duration = Duration::from_millis(400);
const VOICE_LOOKBACK_MS: i64 = 350;
const NATIVE_LOGS: [&str; 4] = [
    "/data/quasar/daemons_logs/maind.log",
    "/data/quasar/daemons_logs/maind.log.1",
    "/data/quasar/daemons_logs/aliced.log",
    "/data/quasar/daemons_logs/aliced.log.1",
];

#[derive(Debug, PartialEq, Eq)]
struct NativeStep {
    at_ms: i64,
    request: String,
}

// Не засчитываем одно штатное событие за два быстрых голосовых запроса.
static USED_NATIVE: LazyLock<Mutex<VecDeque<(i64, String)>>> = LazyLock::new(Mutex::default);

fn native_steps(log: &str, dir: i64, hit_ms: i64, end_ms: i64, tz: &jiff::tz::TimeZone) -> Vec<NativeStep> {
    let marker = if dir < 0 { "sound_quiter.command" } else { "sound_louder.command" };
    log.lines()
        .filter_map(|line| {
            // Именно штатная команда, не наш TEXT_INPUT и не другое изменение громкости.
            if !line.contains("routeDirective") || !line.contains(marker) || !line.contains("via VolumeCapability") {
                return None;
            }
            let request = line.split_once("vins=")?.1.split_whitespace().next()?;
            if request.starts_with("jarvis-") || request.is_empty() {
                return None;
            }
            let stamp = line
                .split('[')
                .filter_map(|s| s.split_once(']').map(|p| p.0))
                .find(|s| s.len() >= 19 && s.as_bytes()[4] == b'-' && s.as_bytes()[10] == b' ')?;
            // На Linux-станциях quasar пишет время в системном часовом поясе.
            // TZ устройства не зависит от выбранного в панели часового пояса Джарвиса.
            let dt = stamp.parse::<jiff::civil::DateTime>().ok()?;
            let at_ms = dt.to_zoned(tz.clone()).ok()?.timestamp().as_millisecond();
            if at_ms < hit_ms.saturating_sub(VOICE_LOOKBACK_MS) || at_ms > end_ms {
                return None;
            }
            Some(NativeStep { at_ms, request: request.to_owned() })
        })
        .collect()
}

fn claim_native(mut steps: Vec<NativeStep>, hit_ms: i64, used: &mut VecDeque<(i64, String)>) -> bool {
    used.retain(|(ts, _)| ts.abs_diff(hit_ms) < 5_000);
    steps.sort_by_key(|s| s.at_ms.abs_diff(hit_ms));
    if let Some(step) = steps.into_iter().find(|s| !used.iter().any(|(_, id)| id == &s.request)) {
        used.push_back((step.at_ms, step.request));
        true
    } else {
        false
    }
}

fn native_handled(dir: i64, hit_ms: i64) -> bool {
    let end_ms = jiff::Timestamp::now().as_millisecond();
    let mut steps = Vec::new();
    let tz = jiff::tz::TimeZone::system();
    for path in NATIVE_LOGS {
        if let Ok(mut f) = std::fs::File::open(path) {
            let size = f.metadata().map(|m| m.len()).unwrap_or(0);
            let mut buf = Vec::new();
            if f.seek(SeekFrom::Start(size.saturating_sub(64 << 10))).is_ok()
                && f.take(128 << 10).read_to_end(&mut buf).is_ok()
            {
                steps.extend(native_steps(&String::from_utf8_lossy(&buf), dir, hit_ms, end_ms, &tz));
            }
        }
    }
    claim_native(steps, hit_ms, &mut USED_NATIVE.lock().unwrap())
}

/// Только для коротких команд распознавателя при музыке. Команды из панели,
/// ночной режим и громкость голоса ассистента не меняются.
pub fn voice_step(dir: i64) {
    if !is_alice_available() {
        step_volume(dir);
        return;
    }
    let hit_ms = jiff::Timestamp::now().as_millisecond();
    std::thread::spawn(move || {
        std::thread::sleep(VOICE_GRACE);
        let word = if dir < 0 { "тише" } else { "громче" };
        if native_handled(dir, hit_ms) {
            let mut v = VOL.lock().unwrap();
            if !v.busy {
                v.set = None;
                v.set_at = None;
            }
            log::info!("громкость: «{word}» уже обработала Алиса, пропускаю повтор");
            return;
        }
        // Если штатный споттер не сработал (или на модели нет такого журнала),
        // сохраняем прежнее поведение, но не берём устаревшую цель прошлой команды.
        let pending = {
            let v = VOL.lock().unwrap();
            if v.busy { v.set } else { None }
        };
        let level = pending.or_else(|| current_volume().map(|v| v.round() as i64)).unwrap_or(5);
        log::info!("громкость: «{word}» — штатного события нет, выполняю шаг");
        if let Err(e) = set_alice_volume((level + dir).clamp(0, 10)) {
            log::info!("громкость: {e}");
        }
    });
}

static LAST_STEP: LazyLock<Mutex<Option<(i64, Instant)>>> = LazyLock::new(Mutex::default);

/// Одно «громче» слышат двое: встроенный распознаватель колонки и расшифровка фразы в разговоре.
/// Шаг в ту же сторону в пределах 2,5 с считаем повтором той же команды.
pub fn claim_step(dir: i64) -> bool {
    let mut last = LAST_STEP.lock().unwrap();
    let now = Instant::now();
    if let Some((d, at)) = *last
        && d == dir.signum()
        && now.saturating_duration_since(at) < Duration::from_millis(2500)
    {
        return false;
    }
    *last = Some((dir.signum(), now));
    true
}

/// Шаг от штатного распознавателя: запоминаем, чтобы расшифровка той же фразы не шагнула второй раз.
pub fn note_step(dir: i64) {
    *LAST_STEP.lock().unwrap() = Some((dir.signum(), Instant::now()));
}

/// Шаг громкости колонки на dir (±1). Возвращает новый уровень 0..10.
pub fn step_volume(dir: i64) -> i64 {
    let next = (speaker_volume().unwrap_or(5) + dir).clamp(0, 10);
    if let Err(e) = set_alice_volume(next) {
        log::info!("громкость: {e}");
    }
    log::info!("громкость колонки: {next}");
    next
}

pub fn update_live_volume(level_0_10: f64) {
    if level_0_10.is_finite() {
        *LIVE_VOL.lock().unwrap() = Some((level_0_10.clamp(0.0, 10.0), Instant::now()));
    }
}

fn live_volume() -> Option<f64> {
    LIVE_VOL
        .lock()
        .unwrap()
        .as_ref()
        .filter(|(_, at)| at.elapsed() < Duration::from_secs(15))
        .map(|(v, _)| *v)
}

fn recent(t: Option<Instant>, d: Duration) -> bool {
    t.is_some_and(|t| t.elapsed() < d)
}

/// Громкость колонки 0..10 (None — неизвестна).
pub fn speaker_volume() -> Option<i64> {
    if let Some(level) = ducked_level() {
        return Some(level.round() as i64);
    }
    {
        let v = VOL.lock().unwrap();
        if let Some(set) = v.set
            && (v.busy || recent(v.set_at, Duration::from_secs(3)))
        {
            return Some(set);
        }
    }
    current_volume().map(|v| v.round() as i64)
}

/// Уровень Алисы 0..10 с половинками: на Станции 2 сначала Digital, иначе журнал Алисы и Master.
fn current_volume() -> Option<f64> {
    if station2()
        && let Some(p) = station2_percent()
    {
        return Some(master_level_from_pct(p));
    }
    if let Some(level) = ducked_level() {
        return Some(level);
    }
    if let Some(v) = live_volume() {
        return Some(v);
    }
    let (v, stamp) = alice_volume_log();
    let pct = master_percent();
    let mut st = VOL.lock().unwrap();
    if let Some(v) = v
        && stamp != st.last_stamp
    {
        st.last_stamp = stamp;
        if let Some(p) = pct {
            st.by_pct.insert(p, v);
        }
        return Some(v);
    }
    if let Some(known) = pct.and_then(|p| st.by_pct.get(&p)) {
        return Some(*known);
    }
    if let Some(v) = v {
        if let Some(p) = pct
            && st.by_pct.is_empty()
        {
            st.by_pct.insert(p, v); // первое чтение: считаем журнал верным для текущего Master
        }
        return Some(v);
    }
    pct.map(master_level_from_pct)
}

/// Журналы Алисы: «glagol … Changed volume to 0.7». Маленькие (ротация на ~110 КБ) — смотрим и предыдущий файл.
const VOL_LOGS: [&str; 4] = [
    "/data/quasar/daemons_logs/glagold.log",
    "/data/quasar/daemons_logs/maind.log",
    "/data/quasar/daemons_logs/glagold.log.1",
    "/data/quasar/daemons_logs/maind.log.1",
];
const MARKER: &str = "Changed volume to ";

/// Самая свежая по времени строка с уровнем из всех журналов: уровень и её метка.
fn alice_volume_log() -> (Option<f64>, String) {
    let mut meta = [(0u64, 0u64); 4];
    for (i, p) in VOL_LOGS.iter().enumerate() {
        if let Ok(m) = std::fs::metadata(p) {
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs().saturating_mul(1_000_000_000).saturating_add(d.subsec_nanos() as u64))
                .unwrap_or(0);
            meta[i] = (m.len(), mtime);
        }
    }
    if meta == [(0, 0); 4] {
        return (None, String::new());
    }
    {
        let st = VOL.lock().unwrap();
        if st.log_meta == meta {
            return st.log_cached.clone();
        }
    }
    let mut best: (Option<f64>, String) = (None, String::new());
    for p in VOL_LOGS {
        if let (Some(v), stamp) = last_volume_in(p)
            && stamp >= best.1
        {
            best = (Some(v), stamp);
        }
    }
    let mut st = VOL.lock().unwrap();
    st.log_meta = meta;
    st.log_cached = best.clone();
    best
}

fn last_volume_in(path: &str) -> (Option<f64>, String) {
    let Ok(mut f) = std::fs::File::open(path) else { return (None, String::new()) };
    let size = f.metadata().map(|m| m.len()).unwrap_or(0);
    let off = size.saturating_sub(64 << 10);
    let mut buf = Vec::new();
    if f.seek(SeekFrom::Start(off)).is_err() || f.read_to_end(&mut buf).is_err() {
        return (None, String::new());
    }
    parse_volume_line(&String::from_utf8_lossy(&buf))
}

/// Последняя строка «Changed volume to X» (ищем с конца, без регулярки): уровень 0..10 с половинками и время строки.
pub fn parse_volume_line(b: &str) -> (Option<f64>, String) {
    let Some(i) = b.rfind(MARKER) else { return (None, String::new()) };
    let num = &b[i + MARKER.len()..];
    let num = &num[..num.find(['\r', '\n', ' ']).unwrap_or(num.len())];
    let Ok(v) = num.parse::<f64>() else { return (None, String::new()) };
    if !(0.0..=1.001).contains(&v) {
        return (None, String::new());
    }
    let line = &b[b[..i].rfind('\n').map_or(0, |j| j + 1)..i];
    // метка вида [2026-11-17 03:14:57.123]
    let stamp = line
        .split('[')
        .filter_map(|s| s.split(']').next())
        .find(|s| s.len() >= 19 && s.as_bytes()[4] == b'-' && s.as_bytes()[10] == b' ' && s[..4].bytes().all(|c| c.is_ascii_digit()))
        .unwrap_or("")
        .to_string();
    (Some((v * 20.0).round() / 2.0), stamp) // 0.55 → 5.5
}

/// Регулятор Master в процентах.
fn master_percent() -> Option<i64> {
    // -c 0 — сразу карта колонки: без него amixer разбирает весь конфиг ALSA и во время музыки думает 2+ с
    let out = Command::new("amixer").args(["-c", "0", "sget", "Master"]).output().ok().filter(|o| o.status.success());
    let out = out.or_else(|| Command::new("amixer").args(["sget", "Master"]).output().ok())?;
    let s = String::from_utf8_lossy(&out.stdout);
    let i = s.find('[')?;
    let rest = &s[i + 1..];
    let j = rest.find("%]")?;
    rest[..j].parse().ok()
}

/// Master и его уровень в дБ: «Playback 140 [55%] [-23.00dB]».
fn master_state() -> Option<(i64, Option<f64>)> {
    let out = Command::new("amixer").args(["-c", "0", "sget", "Master"]).output().ok().filter(|o| o.status.success());
    let out = out.or_else(|| Command::new("amixer").args(["sget", "Master"]).output().ok())?;
    parse_master(&String::from_utf8_lossy(&out.stdout))
}

fn parse_master(s: &str) -> Option<(i64, Option<f64>)> {
    let i = s.find('[')?;
    let rest = &s[i + 1..];
    let j = rest.find("%]")?;
    let pct = rest[..j].trim().parse().ok()?;
    let after = &rest[j + 2..];
    let db = after
        .find('[')
        .map(|k| &after[k + 1..])
        .and_then(|r| r.find("dB]").map(|e| &r[..e]))
        .and_then(|v| v.trim().parse::<f64>().ok());
    Some((pct, db))
}

// --- Приглушение музыки Алисы на время разговора ---
// Master — softvol на «default» (/etc/asound.conf), через него играют и Алиса, и Джарвис.
// Убавляем Master, а Джарвис на это время играет мимо softvol (в его slave) и сам
// умножает голос на прежний уровень Master: музыка тише, голос как был.

const DUCK_DB: f64 = 14.0;
// softvol по умолчанию: −51…0 дБ линейно по 256 шагам
const SOFTVOL_MIN_DB: f64 = -51.0;

struct Duck {
    pre_pct: i64,
    ducked_pct: i64,
    pre_level: f64,
    gain: f64,
}

static DUCK: Mutex<Option<Duck>> = Mutex::new(None);
static DUCK_WANTED: OnceLock<Box<dyn Fn() -> bool + Send + Sync>> = OnceLock::new();

/// Когда музыку надо приглушить (играет Алиса, а не плеер Джарвиса).
pub fn set_duck_wanted(f: impl Fn() -> bool + Send + Sync + 'static) {
    let _ = DUCK_WANTED.set(Box::new(f));
}

pub fn is_ducked() -> bool {
    DUCK.lock().unwrap().is_some()
}

/// Перед голосом Джарвиса: приглушить сразу, чтобы и первый ответ («Да?») шёл мимо Master,
/// а не стал тише посреди фразы. Возвращает громкость обратно фоновый цикл музыки.
pub fn duck_before_voice() {
    if !is_ducked() && DUCK_WANTED.get().is_some_and(|wanted| wanted()) {
        duck_begin();
    }
}

/// PCM мимо регулятора Master, если «default» на колонке — softvol над другим PCM.
pub fn bypass_pcm() -> Option<&'static str> {
    static PCM: OnceLock<Option<String>> = OnceLock::new();
    PCM.get_or_init(|| softvol_slave(&std::fs::read_to_string("/etc/asound.conf").unwrap_or_default()))
        .as_deref()
}

fn pcm_block<'a>(conf: &'a str, name: &str) -> Option<&'a str> {
    let start = [format!("pcm.!{name}"), format!("pcm.{name}")]
        .iter()
        .find_map(|h| conf.find(&format!("{h} {{")).or_else(|| conf.find(&format!("{h}{{"))))?;
    let body = &conf[start..];
    let open = body.find('{')?;
    let mut depth = 0;
    for (i, c) in body[open..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&body[open + 1..open + i]);
                }
            }
            _ => {}
        }
    }
    None
}

fn quoted_after<'a>(block: &'a str, key: &str) -> Option<&'a str> {
    let rest = &block[block.find(key)? + key.len()..];
    let rest = &rest[rest.find('"')? + 1..];
    Some(&rest[..rest.find('"')?])
}

fn softvol_slave(conf: &str) -> Option<String> {
    let default = pcm_block(conf, "default")?;
    let playback = quoted_after(default, "playback.pcm")?;
    let vol = pcm_block(conf, playback)?;
    if !vol.contains("softvol") || !vol.contains("Master") {
        return None;
    }
    let slave = quoted_after(vol, "slave.pcm")?;
    pcm_block(conf, slave).map(|_| slave.to_string())
}

fn softvol_db(pct: i64) -> f64 {
    SOFTVOL_MIN_DB * (1.0 - pct.clamp(0, 100) as f64 / 100.0)
}

fn softvol_pct(db: f64) -> i64 {
    ((1.0 - db / SOFTVOL_MIN_DB) * 100.0).round().clamp(0.0, 100.0) as i64
}

fn ducked_level() -> Option<f64> {
    DUCK.lock().unwrap().as_ref().map(|d| d.pre_level)
}

/// Пока музыка приглушена: во сколько раз Джарвису умножить голос, играя мимо Master.
pub fn duck_gain() -> Option<f64> {
    DUCK.lock().unwrap().as_ref().map(|d| d.gain)
}

/// Убавить Master на время разговора. false — на этой колонке так нельзя (или уже тихо).
pub fn duck_begin() -> bool {
    if is_muted() || bypass_pcm().is_none() {
        return false;
    }
    if DUCK.lock().unwrap().is_some() {
        return true;
    }
    let Some((pct, db)) = master_state() else { return false };
    let db = db.unwrap_or_else(|| softvol_db(pct));
    let ducked_pct = softvol_pct(db - DUCK_DB).max(1);
    if ducked_pct >= pct {
        return false;
    }
    let pre_level = speaker_level();
    *DUCK.lock().unwrap() = Some(Duck { pre_pct: pct, ducked_pct, pre_level, gain: 10f64.powf(db / 20.0) });
    if amixer_set(&[&format!("{ducked_pct}%")]).is_err() {
        *DUCK.lock().unwrap() = None;
        return false;
    }
    if let Some((now, _)) = master_state()
        && let Some(d) = DUCK.lock().unwrap().as_mut()
    {
        d.ducked_pct = now;
    }
    true
}

/// Вернуть Master. Если громкость за разговор меняли («громче», панель) — оставляем новую.
pub fn duck_end() {
    let Some(d) = DUCK.lock().unwrap().take() else { return };
    if master_state().is_some_and(|(now, _)| (now - d.ducked_pct).abs() <= 1) {
        let _ = amixer_set(&[&format!("{}%", d.pre_pct)]);
    }
}

fn amixer_set(args: &[&str]) -> Result<(), String> {
    let ok = Command::new("amixer")
        .args(["-c", "0", "sset", "Master"])
        .args(args)
        .output()
        .is_ok_and(|o| o.status.success())
        || Command::new("amixer")
            .args(["sset", "Master"])
            .args(args)
            .output()
            .is_ok_and(|o| o.status.success());
    if ok {
        Ok(())
    } else {
        Err("amixer не смог изменить Master".into())
    }
}

fn station2() -> bool {
    crate::hardware::station_model().id == "station2"
}

fn set_named(name: &str, value: &str) -> bool {
    Command::new("amixer")
        .args(["-c", "0", "sset", name, value])
        .output()
        .is_ok_and(|o| o.status.success())
        || Command::new("amixer")
            .args(["sset", name, value])
            .output()
            .is_ok_and(|o| o.status.success())
}

fn control_percent(name: &str) -> Option<i64> {
    let out = Command::new("amixer")
        .args(["-c", "0", "sget", name])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .or_else(|| {
            Command::new("amixer")
                .args(["sget", name])
                .output()
                .ok()
                .filter(|o| o.status.success())
        })?;
    parse_master(&String::from_utf8_lossy(&out.stdout)).map(|(pct, _)| pct)
}

fn station2_percent() -> Option<i64> {
    STATION2_CONTROLS.iter().find_map(|name| control_percent(name))
}

fn set_station2_percent(pct: i64) -> Result<(), String> {
    let value = format!("{pct}%");
    if STATION2_CONTROLS.iter().any(|name| set_named(name, &value)) {
        Ok(())
    } else {
        Err("amixer не смог изменить громкость Станции 2".into())
    }
}

static SAVED_VOLUME: OnceLock<PathBuf> = OnceLock::new();

/// Без Алисы громкость после перезагрузки никто не восстанавливает: Master стартует на 100%,
/// то есть на 10. Поэтому сами помним последний уровень и сразу после загрузки ставим его.
/// После обычного перезапуска ядра (колонка работает дольше 10 минут) громкость не трогаем.
pub fn restore_saved_volume(data: &Path) {
    let path = data.join("speaker-volume");
    let _ = SAVED_VOLUME.set(path.clone());
    let uptime = std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
        .unwrap_or(f64::MAX);
    let Some(level) = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .filter(|v| (0..=10).contains(v))
    else {
        // Сохранённой ещё нет: на работающей колонке (не сразу после загрузки) запоминаем текущую,
        // чтобы первая же перезагрузка не вернула 10.
        if uptime > 600.0 {
            std::thread::spawn(|| {
                if !is_alice_available()
                    && let Some(pct) = master_percent()
                {
                    save_volume(master_level_from_pct(pct).round() as i64);
                }
            });
        }
        return;
    };
    if uptime > 600.0 {
        return;
    }
    std::thread::spawn(move || {
        if is_alice_available() {
            return; // Алиса сама восстановит свою громкость
        }
        match set_direct_volume(level) {
            Ok(()) => log::info!("громкость колонки после загрузки: {level} (последняя выставленная)"),
            Err(e) => log::info!("громкость после загрузки: {e}"),
        }
    });
}

fn save_volume(lvl: i64) {
    let Some(path) = SAVED_VOLUME.get() else { return };
    let text = lvl.to_string();
    if std::fs::read_to_string(path).is_ok_and(|old| old.trim() == text) {
        return;
    }
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, &text).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

pub fn set_direct_volume(lvl: i64) -> Result<(), String> {
    let lvl = lvl.clamp(0, 10);
    let pct = direct_master_pct(lvl);
    if station2() {
        set_station2_percent(pct)?;
    } else {
        amixer_set(&[&format!("{pct}%")])?;
    }
    save_volume(lvl);
    let now = Instant::now();
    *LIVE_VOL.lock().unwrap() = Some((lvl as f64, now));
    {
        let mut v = VOL.lock().unwrap();
        v.set = Some(lvl);
        v.set_at = Some(now);
        v.busy = false;
        v.pct = Some(lvl as f64);
        v.pct_at = Some(now);
    }
    crate::vqe_ctl::set_volume(lvl);
    Ok(())
}

pub fn set_mute(mute: bool) -> Result<(), String> {
    MUTED.store(mute, Ordering::Release);
    crate::vqe_ctl::set_mute(mute);
    if station2() {
        let value = if mute { "mute" } else { "unmute" };
        if STATION2_CONTROLS.iter().any(|name| set_named(name, value)) {
            return Ok(());
        }
        return Err("amixer не смог изменить громкость Станции 2".into());
    }
    amixer_set(&[if mute { "mute" } else { "unmute" }])
}

pub fn is_muted() -> bool {
    MUTED.load(Ordering::Acquire)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeAction {
    Set(i64),
    Step(i64),
    Mute(bool),
}

pub fn parse_volume_command(text: &str) -> Option<VolumeAction> {
    let norm = crate::fastcmd::norm_text(text);
    let t = crate::fastcmd::strip_lead(&norm).trim().to_string();
    if t.is_empty()
        || t.contains('?')
        || ["почему", "зачем", "как ", "когда ", "что такое", "сколько"]
            .iter()
            .any(|q| t.starts_with(q))
    {
        return None;
    }
    if [
        "выключи звук",
        "выруби звук",
        "отключи звук",
        "убери звук",
        "без звука",
        "режим без звука",
        "замьют",
    ]
    .iter()
    .any(|p| t == *p || t.starts_with(p))
    {
        return Some(VolumeAction::Mute(true));
    }
    if ["включи звук", "верни звук", "размьют"]
        .iter()
        .any(|p| t == *p || t.starts_with(p))
    {
        return Some(VolumeAction::Mute(false));
    }
    if [
        "громче",
        "погромче",
        "прибавь звук",
        "прибавь громкость",
        "сделай громче",
        "сделай погромче",
        "увеличь громкость",
    ]
    .contains(&t.as_str())
    {
        return Some(VolumeAction::Step(1));
    }
    if [
        "тише",
        "потише",
        "убавь звук",
        "убавь громкость",
        "сделай тише",
        "сделай потише",
        "уменьши громкость",
    ]
    .contains(&t.as_str())
    {
        return Some(VolumeAction::Step(-1));
    }
    if t.contains("громкост") {
        if t.contains("максимум") || t.contains("на полную") {
            return Some(VolumeAction::Set(10));
        }
        if t.contains("минимум") {
            return Some(VolumeAction::Set(1));
        }
        for tok in t.split_whitespace() {
            let clean = tok.trim_end_matches('%');
            if let Ok(n) = clean.parse::<i64>() {
                let lvl = if tok.ends_with('%') || n > 10 {
                    ((n as f64) / 10.0).round() as i64
                } else {
                    n
                };
                return Some(VolumeAction::Set(lvl.clamp(0, 10)));
            }
        }
    }
    None
}

/// Поставить уровень Алисы lvl (0..10). Сразу возвращается: шагает фоновый поток, а частые нажатия
/// в панели просто меняют цель. Шаги — «громче»/«тише»: их Алиса выполняет на колонке сама, без облака
/// и без ответа голосом. Шаг засчитываем по свежей строке журнала или по сдвигу Master.
pub fn set_alice_volume(lvl: i64) -> Result<(), String> {
    let lvl = lvl.clamp(0, 10);
    crate::vqe_ctl::set_volume(lvl);
    // На Станции 2 Алиса после чужого Digital больше не двигает громкость. Пишем микшер сами.
    if station2() || !is_alice_available() {
        return set_direct_volume(lvl);
    }
    let start = {
        let mut v = VOL.lock().unwrap();
        v.set = Some(lvl);
        v.set_at = Some(Instant::now());
        let start = !v.busy;
        v.busy = true;
        start
    };
    if start {
        std::thread::spawn(worker);
    }
    Ok(())
}

fn finish() -> i64 {
    let mut v = VOL.lock().unwrap();
    v.busy = false;
    v.set_at = Some(Instant::now());
    v.set.unwrap_or(0)
}

fn worker() {
    let Some(mut cur) = current_volume() else {
        let lvl = finish();
        let _ = alice::text(&format!("громкость {lvl}"), true);
        return;
    };
    for _ in 0..30 {
        let lvl = VOL.lock().unwrap().set.unwrap_or(0);
        if cur.round() as i64 == lvl {
            finish();
            return;
        }
        let (dir, word) = if cur > lvl as f64 { (-1.0, "тише") } else { (1.0, "громче") };
        let (_, stamp0) = alice_volume_log();
        let pct0 = master_percent();
        if let Err(e) = alice::text(word, true) {
            log::info!("громкость: {e}");
            break;
        }
        let mut changed = false;
        // до 2 с: журнал — каждые 50 мс, Master — раз в 250 мс, если журнал молчит
        for j in 0..40 {
            std::thread::sleep(Duration::from_millis(50));
            if let (Some(v), stamp) = alice_volume_log()
                && stamp != stamp0
            {
                cur = v;
                changed = true;
            } else if j % 5 == 4
                && let (Some(p), Some(p0)) = (master_percent(), pct0)
                && p != p0
            {
                cur = (cur.round() + dir).clamp(0.0, 10.0);
                changed = true;
            }
            if changed {
                break;
            }
        }
        if !changed {
            let lvl = finish();
            log::info!("громкость: шаг «{word}» не сработал — прошу у Алисы «громкость {lvl}»");
            let _ = alice::text(&format!("громкость {lvl}"), true);
            return;
        }
        if let Some(p) = master_percent() {
            let (_, stamp) = alice_volume_log();
            let mut v = VOL.lock().unwrap();
            v.by_pct.insert(p, cur);
            if !stamp.is_empty() {
                v.last_stamp = stamp;
            }
        }
    }
    finish();
}

// Голос Джарвиса идёт через тот же регулятор Master, что и Алиса, но сам ещё усилен, чтобы его было слышно
// на тихой колонке. Выше уровня 3 каждый уровень колонки снимает 2 дБ усиления: на 10 — примерно как Алиса.
const TRIM_FROM: f64 = 3.0;
const TRIM_STEP: f64 = 2.0;

/// Множитель громкости голоса при громкости колонки level (0..10).
pub fn voice_trim(level: f64) -> f64 {
    let cut = (level - TRIM_FROM).max(0.0) * TRIM_STEP;
    10f64.powf(-cut / 20.0)
}

/// Громкость колонки 0..10 для поправки голоса: читается в фоне не чаще раза в 3 с — звук не ждёт amixer.
pub fn speaker_level() -> f64 {
    if let Some(level) = ducked_level() {
        return level;
    }
    if let Some(v) = live_volume() {
        return v;
    }
    let mut v = VOL.lock().unwrap();
    if let Some(set) = v.set
        && recent(v.set_at, Duration::from_secs(4))
    {
        return set as f64;
    }
    if !recent(v.pct_at, Duration::from_secs(3)) && !v.pct_busy {
        v.pct_busy = true;
        std::thread::spawn(|| {
            let p = master_percent();
            let mut v = VOL.lock().unwrap();
            if let Some(p) = p {
                v.pct = Some(p as f64 / 10.0);
            }
            v.pct_at = Some(Instant::now());
            v.pct_busy = false;
        });
    }
    v.pct.unwrap_or(TRIM_FROM) // ещё не знаем — без поправки
}

/// Ночью громкость колонки (Алиса, музыка) не выше заданной.
pub fn night_cap(store: &Store) {
    let (night, cap) = store.with(|s| (s.is_night(), s.night.speaker));
    if !night {
        return;
    }
    let Some(v) = speaker_volume() else { return };
    if v <= cap {
        return;
    }
    if let Err(e) = set_alice_volume(cap) {
        log::info!("ночной режим: громкость: {e}");
        return;
    }
    log::info!("ночной режим: громкость колонки {v} → {cap}");
}

/// Следить за ночью раз в минуту; на переходе день↔ночь перенастроить кольцо.
pub fn watch_night(store: Store, leds: std::sync::Arc<Leds>) {
    tokio::spawn(async move {
        let mut was = false;
        loop {
            let night = store.is_night();
            if night != was {
                was = night;
                leds.configure(&store.led_for());
                if night {
                    let (from, to) = store.with(|s| (s.night.from.clone(), s.night.to.clone()));
                    log::info!("ночной режим: начался ({from}–{to})");
                }
            }
            if night {
                let s = store.clone();
                let _ = tokio::task::spawn_blocking(move || night_cap(&s)).await;
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    // /etc/asound.conf Станции Лайт (прошивка 0.369)
    const LITE_ASOUND: &str = r#"pcm.!default {
  type asym
  playback.pcm "soft_volume"
  capture.pcm "multi_capture"
}

pcm.soft_volume {
  type softvol
  slave.pcm "dmix_spk_plug"

  control {
    name "Master Playback Volume"
  }
}

pcm.multi_capture {
  type multi
  slaves {
    mics     { pcm "hw:0,1"; channels 8 }
    loopback { pcm "hw:0,0"; channels 2 }
  }
}

pcm.dmix_spk_plug {
  type plug
  slave.pcm "dmix_spk"
}

pcm.dmix_spk {
  type dmix
  ipc_key 1024
  slave {
    pcm "hw:0,0"
    channels 2
  }
}
"#;

    #[test]
    fn finds_pcm_behind_master_softvol() {
        assert_eq!(softvol_slave(LITE_ASOUND).as_deref(), Some("dmix_spk_plug"));
        assert_eq!(softvol_slave(""), None);
        // default без softvol: обходить нечего
        let plain = "pcm.!default {\n  type asym\n  playback.pcm \"dmix_spk\"\n}\npcm.dmix_spk {\n  type dmix\n}\n";
        assert_eq!(softvol_slave(plain), None);
        // slave, которого нет в конфиге, не используем
        let broken = LITE_ASOUND.replace("pcm.dmix_spk_plug {", "pcm.other {");
        assert_eq!(softvol_slave(&broken), None);
    }

    #[test]
    fn parses_master_percent_and_db() {
        let out = "Simple mixer control 'Master',0\n  Front Left: Playback 140 [55%] [-23.00dB]\n";
        assert_eq!(parse_master(out), Some((55, Some(-23.0))));
        assert_eq!(parse_master("  Mono: Playback 64 [25%]\n"), Some((25, None)));
        assert_eq!(parse_master("nothing"), None);
    }

    #[test]
    fn softvol_scale_roundtrips() {
        assert_eq!(softvol_pct(0.0), 100);
        assert_eq!(softvol_pct(-51.0), 0);
        assert!((softvol_db(55) + 22.95).abs() < 0.01);
        // приглушение на 14 дБ с уровня 5 (55%)
        assert_eq!(softvol_pct(softvol_db(55) - DUCK_DB), 28);
    }

    #[test]
    fn volume_line() {
        let log = "x\n[2026-11-17 03:14:57.123] glagol: Changed volume to 0.55 by user\n[2026-11-17 03:15:00] other\n";
        let (v, stamp) = parse_volume_line(log);
        assert_eq!(v, Some(5.5));
        assert_eq!(stamp, "2026-11-17 03:14:57.123");
        assert_eq!(parse_volume_line("Changed volume to 1.7\n").0, None);
        assert!((voice_trim(3.0) - 1.0).abs() < 1e-9 && voice_trim(10.0) < 0.2);
    }

    #[test]
    fn direct_volume_table_and_voice_parser() {
        assert_eq!(direct_master_pct(0), 0);
        assert_eq!(direct_master_pct(10), 100);
        assert_eq!(master_level_from_pct(55), 5.0);
        assert_eq!(parse_volume_command("сделай погромче"), Some(VolumeAction::Step(1)));
        assert_eq!(parse_volume_command("тише"), Some(VolumeAction::Step(-1)));
        assert_eq!(parse_volume_command("громкость на 7"), Some(VolumeAction::Set(7)));
        assert_eq!(parse_volume_command("громкость 50%"), Some(VolumeAction::Set(5)));
        assert_eq!(parse_volume_command("выключи звук"), Some(VolumeAction::Mute(true)));
        assert_eq!(parse_volume_command("включи звук"), Some(VolumeAction::Mute(false)));
        assert_eq!(parse_volume_command("почему громкость такая?"), None);
        assert_eq!(STATION2_CONTROLS[0], "Digital");
    }
}

#[cfg(test)]
mod voice_step_tests {
    use super::*;

    fn ms(s: &str) -> i64 {
        s.parse::<jiff::Timestamp>().unwrap().as_millisecond()
    }
    fn line(time: &str, directive: &str, request: &str) -> String {
        format!(
            "[1:2] [2026-11-27 {time}] [sdk] [info] routeDirective (xx1){directive} via VolumeCapability, vins={request}\n"
        )
    }
    fn events(log: &str, dir: i64, hit: i64) -> Vec<NativeStep> {
        native_steps(log, dir, hit, hit + 400, &jiff::tz::TimeZone::UTC)
    }
    #[test]
    fn native_volume_before_or_after_jarvis_is_recognized() {
        let later = line("13:47:58.639", "sound_louder.command", "native-later");
        let hit = ms("2026-11-27T13:47:58.574Z");
        assert_eq!(events(&later, 1, hit).len(), 1);
        let earlier = line("13:48:07.047", "sound_quiter.command", "native-earlier");
        let hit = ms("2026-11-27T13:48:07.071Z");
        assert_eq!(events(&earlier, -1, hit).len(), 1);
    }
    #[test]
    fn ignores_jarvis_wrong_direction_and_stale_events() {
        let hit = ms("2026-11-27T13:48:07.100Z");
        let log = line("13:48:07.111", "sound_quiter", "jarvis-1")
            + &line("13:48:07.120", "sound_quiter.command", "jarvis-2")
            + &line("13:48:07.130", "sound_louder.command", "wrong-dir")
            + &line("13:48:06.300", "sound_quiter.command", "old")
            + &line("13:48:07.600", "sound_quiter.command", "future");
        assert!(events(&log, -1, hit).is_empty());
        assert!(events("", -1, hit).is_empty());
    }
    #[test]
    fn one_native_event_only_satisfies_one_hit_even_across_rotated_logs() {
        let hit = ms("2026-11-27T13:48:07.045Z");
        let event = line("13:48:07.047", "sound_quiter.command", "native-1");
        let log = event.clone() + &event;
        let mut used = VecDeque::new();
        assert!(claim_native(events(&log, -1, hit), hit, &mut used));
        assert!(!claim_native(events(&log, -1, hit + 200), hit + 200, &mut used));
        let next = line("13:48:07.300", "sound_quiter.command", "native-2");
        assert!(claim_native(events(&(log + &next), -1, hit + 200), hit + 200, &mut used));
    }
}
