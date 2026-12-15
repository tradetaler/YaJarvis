//! Подсветка через /sys/class/leds: светодиоды с цветом в имени («micro:red:ring1») группируются по цвету.
//! Перед своим режимом запоминаем, что горело у Алисы, и потом возвращаем как было.
//!
//! Кольцо живое: «слушаю» — белый свет загорается сразу и дышит; «думаю» — бирюзовый огонёк бежит
//! по кругу; «говорю» — фиолетовый свет вспыхивает в такт голосу.

use crate::settings::LedSettings;
use std::{
    collections::{BTreeMap, HashMap},
    f64::consts::PI,
    io::{Seek, Write},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub enum Mode {
    #[default]
    Off,
    Listening,
    Thinking,
    Speaking,
    Alarm,
    Error,
    Bluetooth,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Off => "",
            Mode::Listening => "listening",
            Mode::Thinking => "thinking",
            Mode::Speaking => "speaking",
            Mode::Alarm => "alarm",
            Mode::Error => "error",
            Mode::Bluetooth => "bluetooth",
        }
    }
}

struct Chan {
    path: PathBuf,
    color: String, // red | green | blue | white; у часов — имя сегмента
    color_idx: usize,
    max: i64,
    group: usize,
    last: i64,
    trig: String, // штатный триггер ядра (Лайт 2: led_ring_fb), пока кольцом управляет Джарвис — «none»
}

type Rgbw = [f64; 4];

type ClockSource = Box<dyn Fn() -> Option<(u8, u8)> + Send + Sync>;

#[derive(Clone, Copy)]
struct Palette {
    listening: Rgbw,
    thinking: Rgbw,
    speaking: Rgbw,
    alarm: Rgbw,
    error: Rgbw,
    bluetooth: Rgbw,
}

impl Palette {
    fn get(&self, m: Mode) -> Rgbw {
        match m {
            Mode::Listening => self.listening,
            Mode::Thinking => self.thinking,
            Mode::Speaking => self.speaking,
            Mode::Alarm => self.alarm,
            Mode::Error => self.error,
            Mode::Bluetooth => self.bluetooth,
            Mode::Off => [0.0; 4],
        }
    }

    fn set(&mut self, m: Mode, c: Rgbw) {
        match m {
            Mode::Listening => self.listening = c,
            Mode::Thinking => self.thinking = c,
            Mode::Speaking => self.speaking = c,
            Mode::Alarm => self.alarm = c,
            Mode::Error => self.error = c,
            Mode::Bluetooth => self.bluetooth = c,
            Mode::Off => {}
        }
    }
}

fn color_idx(name: &str) -> usize {
    match name {
        "red" => 0,
        "green" => 1,
        "blue" => 2,
        _ => 3,
    }
}

const VOLUME_FRAME_INTERVAL: Duration = Duration::from_millis(20);
const VOLUME_TRANSITION: Duration = Duration::from_millis(220);
const VOLUME_FADE_START: Duration = Duration::from_millis(1200);
const VOLUME_END: Duration = Duration::from_millis(1500);

#[derive(Clone, Copy)]
struct VolumeFlash {
    from: f64,
    to: f64,
    from_opacity: f64,
    started: Instant,
}

impl VolumeFlash {
    fn new(level: i64, previous: Option<Self>, now: Instant) -> Self {
        let to = level.clamp(0, 10) as f64;
        let (from, from_opacity) = previous.and_then(|flash| flash.sample(now)).unwrap_or((to, 0.0));
        Self { from, to, from_opacity, started: now }
    }

    fn sample(self, now: Instant) -> Option<(f64, f64)> {
        let elapsed = now.saturating_duration_since(self.started);
        if elapsed >= VOLUME_END {
            return None;
        }
        let ease = |t: f64| {
            let t = t.clamp(0.0, 1.0);
            t * t * (3.0 - 2.0 * t)
        };
        let blend = ease(elapsed.as_secs_f64() / VOLUME_TRANSITION.as_secs_f64());
        let fade = ease(
            elapsed.saturating_sub(VOLUME_FADE_START).as_secs_f64()
                / (VOLUME_END - VOLUME_FADE_START).as_secs_f64(),
        );
        let level = self.from + (self.to - self.from) * blend;
        let opacity = (self.from_opacity + (1.0 - self.from_opacity) * blend) * (1.0 - fade);
        Some((level, opacity))
    }
}

struct St {
    palette: Palette,
    matrix: ColorMatrix,
    style: String,
    preview_style: Option<String>,
    bright_k: f64,
    catalog: crate::led_pattern::LedCatalog,
    off: bool,
    stopped: bool,
    chans: Vec<Chan>,
    clock: Vec<Chan>, // сегменты LED-часов (Мини 3 / Миди / Мини 2): у них своя анимация
    clock_one_based: bool,
    saved: HashMap<PathBuf, i64>,
    ring_clear: RingClear,
    idle_overlay: Option<Vec<i64>>,
    mode: Mode,
    until: Option<Instant>,
    groups: usize,
    since: Instant,
    level: f64,
    target: f64,
    hear: f64,
    hear_t: f64,
    frames: u64,
    lvl_at: Instant,
    phase: Mode,
    doa: Option<(f64, Instant)>,
    muted: bool,
    vol_flash: Option<VolumeFlash>,
    clock_fn: Option<ClockSource>,
}

#[derive(Clone, Copy, Debug)]
struct ColorMatrix([[f64; 3]; 3]);

impl Default for ColorMatrix {
    fn default() -> Self {
        Self([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]])
    }
}

impl ColorMatrix {
    fn parse(raw: &str) -> Option<Self> {
        let v: serde_json::Value = serde_json::from_str(raw).ok()?;
        let rows = v.get("matrix")?.as_array()?;
        if rows.len() != 3 {
            return None;
        }
        let mut m = [[0.0f64; 3]; 3];
        for (i, row) in rows.iter().enumerate() {
            let cols = row.as_array()?;
            if cols.len() != 3 {
                return None;
            }
            for (j, val) in cols.iter().enumerate() {
                let x = val.as_f64()?;
                if !x.is_finite() {
                    return None;
                }
                m[i][j] = x;
            }
        }
        Some(Self(m))
    }

    fn apply(&self, r: f64, g: f64, b: f64) -> (f64, f64, f64) {
        let m = &self.0;
        (
            (m[0][0] * r + m[0][1] * g + m[0][2] * b).clamp(0.0, 1.0),
            (m[1][0] * r + m[1][1] * g + m[1][2] * b).clamp(0.0, 1.0),
            (m[2][0] * r + m[2][1] * g + m[2][2] * b).clamp(0.0, 1.0),
        )
    }
}

fn shell_color_from_serial(serial: &str) -> Option<&'static str> {
    let b = serial.trim().as_bytes();
    if b.len() < 2 || b[0] != b'L' {
        return None;
    }
    match b[1] {
        b'B' => Some("beige"),
        b'G' => Some("green"),
        b'K' => Some("pink"),
        b'P' => Some("purple"),
        b'R' => Some("red"),
        b'Y' => Some("yellow"),
        _ => None,
    }
}

fn extract_serial_from_cmdline(cmdline: &str) -> Option<&str> {
    cmdline.split_whitespace().find_map(|tok| {
        tok.strip_prefix("androidboot.serialno=")
            .or_else(|| tok.strip_prefix("androidboot.deviceid="))
    })
}

fn load_color_matrix() -> ColorMatrix {
    let Ok(cmdline) = std::fs::read_to_string("/proc/cmdline") else {
        return ColorMatrix::default();
    };
    let Some(serial) = extract_serial_from_cmdline(&cmdline) else {
        return ColorMatrix::default();
    };
    let Some(color_name) = shell_color_from_serial(serial) else {
        return ColorMatrix::default();
    };
    let path = format!("/system/vendor/quasar/ledconfigs/{color_name}.json");
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| ColorMatrix::parse(&s))
        .unwrap_or_default()
}

pub fn gamma_brightness(v: f64, max: i64) -> i64 {
    if v <= 0.0 || max <= 0 {
        return 0;
    }
    let scaled = (v.clamp(0.0, 1.0).powf(2.2) * max as f64).round() as i64;
    if v > 0.004 && scaled == 0 {
        1
    } else {
        scaled.min(max)
    }
}

pub fn clock_digit_pos(seg: &str, one_based: bool) -> Option<usize> {
    let b = seg.trim_start_matches(['-', '_', ':']).as_bytes();
    if b.len() != 2 || b[0] != b'g' || !b[1].is_ascii_digit() {
        return None;
    }
    let d = (b[1] - b'0') as usize;
    if one_based {
        (1..=4).contains(&d).then(|| d - 1)
    } else {
        (d <= 3).then_some(d)
    }
}

/// 7-сегментная маска цифр HH:MM (`a..g` по 4 разрядам 0..3).
pub fn clock_digits_mask(hh: u8, mm: u8) -> [[bool; 7]; 4] {
    const DIGITS: [[bool; 7]; 10] = [
        [true, true, true, true, true, true, false],   // 0: a,b,c,d,e,f
        [false, true, true, false, false, false, false], // 1: b,c
        [true, true, false, true, true, false, true],   // 2: a,b,d,e,g
        [true, true, true, true, false, false, true],   // 3: a,b,c,d,g
        [false, true, true, false, false, true, true],  // 4: b,c,f,g
        [true, false, true, true, false, true, true],   // 5: a,c,d,f,g
        [true, false, true, true, true, true, true],    // 6: a,c,d,e,f,g
        [true, true, true, false, false, false, false], // 7: a,b,c
        [true, true, true, true, true, true, true],     // 8: a..g
        [true, true, true, true, false, true, true],    // 9: a,b,c,d,f,g
    ];
    let h = hh.min(99);
    let m = mm.min(59);
    [
        DIGITS[(h / 10) as usize],
        DIGITS[(h % 10) as usize],
        DIGITS[(m / 10) as usize],
        DIGITS[(m % 10) as usize],
    ]
}

fn clock_seg_lit(seg: &str, one_based: bool, mask: &[[bool; 7]; 4]) -> Option<bool> {
    let b = seg.trim_start_matches(['-', '_', ':']).as_bytes();
    if b.len() != 2 || !b[1].is_ascii_digit() {
        return None;
    }
    let idx = b[0].to_ascii_lowercase().checked_sub(b'a')? as usize;
    if idx >= 7 {
        return None;
    }
    let d = (b[1] - b'0') as usize;
    let pos = if one_based {
        (1..=4).contains(&d).then(|| d - 1)?
    } else {
        (d <= 3).then_some(d)?
    };
    Some(mask[pos][idx])
}

struct Inner {
    st: Mutex<St>,
    wake: Condvar,
    source: Box<dyn Fn() -> LedSettings + Send + Sync>,
}

pub struct Leds {
    inner: Arc<Inner>,
}

impl Drop for Leds {
    fn drop(&mut self) {
        self.inner.st.lock().unwrap().stopped = true;
        self.inner.wake.notify_all();
    }
}

fn default_palette() -> Palette {
    Palette {
        listening: [0.43, 0.43, 0.43, 0.43],
        thinking: [0.0, 0.43, 0.6, 0.2],
        speaking: [0.2, 0.1, 0.55, 0.3],
        alarm: [1.0, 0.25, 0.0, 0.2],
        error: [0.95, 0.12, 0.12, 0.05],
        bluetooth: [0.15, 0.39, 0.92, 0.05],
    }
}

fn parse_hex(s: &str) -> (f64, f64, f64) {
    let s = s.trim().trim_start_matches('#');
    match u32::from_str_radix(s, 16) {
        Ok(v) if s.len() == 6 => ((v >> 16 & 255) as f64 / 255.0, (v >> 8 & 255) as f64 / 255.0, (v & 255) as f64 / 255.0),
        _ => (1.0, 1.0, 1.0),
    }
}

fn color_rgbw(hex: &str, bright: i64) -> Rgbw {
    let k = bright.clamp(0, 100) as f64 / 100.0;
    let (r, g, b) = parse_hex(hex);
    [r * k, g * k, b * k, r.min(g).min(b) * k]
}

fn color_rgbw_with_matrix(hex: &str, bright: i64, m: &ColorMatrix) -> Rgbw {
    let k = bright.clamp(0, 100) as f64 / 100.0;
    let (r, g, b) = parse_hex(hex);
    let (r, g, b) = m.apply(r, g, b);
    [r * k, g * k, b * k, r.min(g).min(b) * k]
}

pub fn color(hex: &str, bright: i64) -> HashMap<&'static str, f64> {
    let [r, g, b, w] = color_rgbw(hex, bright);
    HashMap::from([("red", r), ("green", g), ("blue", b), ("white", w)])
}

fn palette_of(s: &LedSettings, m: &ColorMatrix) -> Palette {
    Palette {
        listening: color_rgbw_with_matrix(&s.listening, s.brightness, m),
        thinking: color_rgbw_with_matrix(&s.thinking, s.brightness, m),
        speaking: color_rgbw_with_matrix(&s.speaking, s.brightness, m),
        alarm: color_rgbw_with_matrix("#ff4000", s.brightness.max(60), m),
        error: color_rgbw_with_matrix("#ef4444", s.brightness.max(65), m),
        bluetooth: color_rgbw_with_matrix("#2563eb", s.brightness.max(65), m),
    }
}

fn read_int(p: &Path) -> i64 {
    std::fs::read_to_string(p).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(-1)
}

fn write(p: &Path, v: i64) {
    let mut buf = [0u8; 24];
    let mut cur = std::io::Cursor::new(&mut buf[..]);
    if write!(cur, "{v}").is_ok() {
        let len = cur.position() as usize;
        let _ = std::fs::write(p, &buf[..len]);
    }
}

/// Без Алисы никто не гасит кольцо после загрузки: на Лайт 2 оно остаётся фиолетовым (issue #94).
/// Кольцо там — крошечный фреймбуфер («YNDX LED ring», 3x1), запись нулей его гасит.
#[cfg_attr(not(unix), allow(dead_code))]
pub fn clear_boot_ring() {
    let n = clear_led_framebuffers(Path::new("/sys/class/graphics"), Path::new("/dev"));
    if n > 0 {
        log::info!("подсветка: погасил кольцо после загрузки ({n})");
    }
}

fn clear_led_framebuffers(sys: &Path, dev: &Path) -> usize {
    let Ok(dir) = std::fs::read_dir(sys) else { return 0 };
    let mut done = 0;
    for e in dir.flatten() {
        let fb = e.file_name();
        let base = e.path();
        let name = std::fs::read_to_string(base.join("name")).unwrap_or_default();
        if !name.to_lowercase().contains("led") {
            continue;
        }
        let rows = std::fs::read_to_string(base.join("virtual_size"))
            .ok()
            .and_then(|s| s.trim().split(',').nth(1).and_then(|h| h.trim().parse::<usize>().ok()))
            .unwrap_or(0);
        let stride = read_int(&base.join("stride")).max(0) as usize;
        let bytes = stride.saturating_mul(rows);
        // только светодиодные буферы на пару пикселей, экран не трогаем
        if bytes == 0 || bytes > 4096 {
            continue;
        }
        let ok = std::fs::OpenOptions::new()
            .write(true)
            .open(dev.join(&fb))
            .and_then(|mut f| f.write_all(&vec![0u8; bytes]));
        if ok.is_ok() {
            done += 1;
        }
    }
    done
}

// Повтор очистки выполняется потоком подсветки под тем же замком,
// что и новые кадры. Повтор не может погасить следующий разговор.
#[derive(Default)]
struct RingClear {
    pending: bool,
    attempts: usize,
    retry: Option<Instant>,
}

impl RingClear {
    fn lit(&mut self) {
        *self = Self { pending: true, ..Self::default() };
    }

    fn clear(&mut self, now: Instant, write: impl FnOnce() -> std::io::Result<()>) {
        if !self.pending || self.retry.is_some_and(|at| now < at) {
            return;
        }
        let result = write();
        self.attempts += 1;
        if result.is_ok() && self.attempts >= 2 {
            *self = Self::default();
        } else if self.attempts >= 5 {
            if let Err(err) = result {
                log::warn!("Станция 2: не удалось погасить панель: {err}");
            }
            *self = Self::default();
        } else {
            self.retry = Some(now + Duration::from_millis(100 * self.attempts as u64));
        }
    }
}

#[test]
fn station2_clear_retries_and_yields_to_new_frames() {
    let now = Instant::now();
    let mut state = RingClear::default();
    state.clear(now, || panic!("idle"));
    state.lit();
    state.clear(now, || Err(std::io::Error::other("busy")));
    state.clear(now, || panic!("too early"));
    state.clear(now + Duration::from_millis(100), || Ok(()));
    assert!(!state.pending);
    state.lit();
    state.clear(now, || Ok(()));
    assert!(state.retry.is_some());
    state.lit();
    assert!(state.retry.is_none());
    for i in 0..5 {
        state.clear(now + Duration::from_secs(i), || Err(std::io::Error::other("busy")));
    }
    assert!(!state.pending);
}

const STATION2_PIXELS: usize = 89;

const RING_LEDS: usize = STATION2_PIXELS - 1;

fn ring_geometry(size: &str, stride: &str, station2: bool) -> bool {
    let (size, stride) = (size.trim(), stride.trim());
    if size.is_empty() && stride.is_empty() {
        return station2;
    }
    (size == "89,1" || (size.is_empty() && station2)) && (stride.is_empty() || stride == "356")
}

fn station_fb() -> bool {
    static OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OK.get_or_init(|| {
        if !Path::new("/dev/fb0").exists() {
            return false;
        }
        let vs = std::fs::read_to_string("/sys/class/graphics/fb0/virtual_size").unwrap_or_default();
        let stride = std::fs::read_to_string("/sys/class/graphics/fb0/stride").unwrap_or_default();
        ring_geometry(&vs, &stride, crate::hardware::station_model().id == "station2")
    })
}

fn put_rgb(buf: &mut [u8], i: usize, r: u8, g: u8, b: u8) {
    let o = i * 4;
    if o + 2 < buf.len() {
        buf[o] = r;
        buf[o + 1] = g;
        buf[o + 2] = b;
    }
}

fn write_fb(buf: &[u8]) -> std::io::Result<()> {
    static SLOT: Mutex<Option<std::fs::File>> = Mutex::new(None);
    let mut slot = SLOT.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_none() {
        match std::fs::OpenOptions::new().write(true).open("/dev/fb0") {
            Ok(file) => *slot = Some(file),
            Err(err) => {
                log::info!("подсветка: /dev/fb0 не открылся: {err}");
                return Err(err);
            }
        }
    }
    let file = slot.as_mut().unwrap();
    if let Err(err) = (|| -> std::io::Result<()> {
        file.seek(std::io::SeekFrom::Start(0))?;
        file.write_all(buf)?;
        Ok(())
    })() {
        *slot = None;
        return Err(err);
    }
    Ok(())
}

fn current_trigger(raw: &str) -> &str {
    raw.split_whitespace().find(|f| f.starts_with('[') && f.ends_with(']')).map(|f| f.trim_matches(['[', ']'])).unwrap_or("")
}

impl St {
    fn available(&self) -> bool {
        !self.chans.is_empty() || !self.clock.is_empty() || station_fb()
    }

    fn take_triggers(&mut self) {
        for c in &mut self.chans {
            let tp = c.path.with_file_name("trigger");
            if let Ok(b) = std::fs::read_to_string(&tp) {
                let t = current_trigger(&b);
                if !t.is_empty() && t != "none" {
                    c.trig = t.into();
                    let _ = std::fs::write(&tp, "none");
                }
            }
        }
    }

    fn restore_triggers(&mut self) {
        for c in &mut self.chans {
            if !c.trig.is_empty() {
                let _ = std::fs::write(c.path.with_file_name("trigger"), &c.trig);
                c.trig.clear();
            }
        }
    }

    fn shape_at(
        mode: Mode,
        groups: usize,
        lvl_elapsed: Duration,
        level: f64,
        doa: Option<(f64, Instant)>,
        group: usize,
        t: f64,
    ) -> f64 {
        match mode {
            Mode::Listening => {
                let base = 0.75 + 0.25 * (2.0 * PI * t / 2.8).cos();
                if let Some((deg, at)) = doa
                    && at.elapsed() < Duration::from_secs(4)
                    && groups > 1
                {
                    let target = (deg.rem_euclid(360.0) / 360.0) * groups as f64;
                    let d = (group as f64 - target).abs();
                    let wrap = d.min(groups as f64 - d) / (groups as f64 * 0.5);
                    return (0.25 + 0.75 * (1.0 - wrap).powi(2)) * base;
                }
                base
            }
            Mode::Thinking => {
                let n = groups.max(1) as f64;
                let c = (2.0 * PI * (t * 1.2 - group as f64 / n)).cos();
                0.15 + 0.85 * c.max(0.0).powi(2)
            }
            Mode::Speaking => {
                if lvl_elapsed > Duration::from_millis(400) {
                    0.2 + 0.8 * (2.0 * PI * t * 1.7).sin().max(0.0).powi(3)
                } else {
                    0.3 + 0.7 * level
                }
            }
            Mode::Alarm => 0.25 + 0.75 * (2.0 * PI * t * 2.5).sin().abs(),
            Mode::Error => {
                if (t * 3.0).fract() < 0.45 { 1.0 } else { 0.1 }
            }
            Mode::Bluetooth => 0.25 + 0.75 * (0.5 - 0.5 * (2.0 * PI * t * 0.9).cos()),
            Mode::Off => 0.0,
        }
    }

    fn clock_shape_at(mode: Mode, one_based: bool, level: f64, hear: f64, seg: &str, t: f64) -> f64 {
        let Some(p) = clock_digit_pos(seg, one_based) else {
            return 0.0;
        };
        let pos = p as f64;
        let inner = p == 1 || p == 2;
        match mode {
            Mode::Thinking => {
                let c = (2.0 * PI * (t * 1.2 - pos / 4.0)).cos();
                0.1 + 0.9 * c.max(0.0).powi(2)
            }
            Mode::Listening | Mode::Speaking => {
                let v = if mode == Mode::Speaking { level } else { hear };
                if inner {
                    let onset = if mode == Mode::Listening { 1.0 } else { (t / 0.2).min(1.0) };
                    onset * (0.2 + 0.8 * (v / 0.35).min(1.0))
                } else {
                    ((v - 0.3) / 0.35).clamp(0.0, 1.0)
                }
            }
            Mode::Alarm | Mode::Error => 0.2 + 0.8 * (2.0 * PI * t * 2.5).sin().abs(),
            Mode::Bluetooth => 0.25 + 0.75 * (0.5 - 0.5 * (2.0 * PI * t * 0.9).cos()),
            Mode::Off => 0.0,
        }
    }

    fn effective_style(&self) -> &str {
        let raw = self.preview_style.as_deref().unwrap_or(self.style.as_str());
        if matches!(raw, "system" | "native") && self.catalog.has_any() {
            raw
        } else {
            "builtin"
        }
    }

    fn doa_multiplier(doa: Option<(f64, Instant)>, groups: usize, group: usize) -> f64 {
        if let Some((deg, at)) = doa
            && at.elapsed() < Duration::from_secs(4)
            && groups > 1
        {
            let target = (deg.rem_euclid(360.0) / 360.0) * groups as f64;
            let d = (group as f64 - target).abs();
            let wrap = d.min(groups as f64 - d) / (groups as f64 * 0.5);
            0.35 + 0.65 * (1.0 - wrap).powi(2)
        } else {
            1.0
        }
    }

    fn begin_idle_overlay(&mut self) {
        if self.mode == Mode::Off && self.idle_overlay.is_none() {
            self.idle_overlay = Some(self.chans.iter().map(|c| read_int(&c.path)).collect());
            self.take_triggers();
        }
    }

    fn finish_idle_overlay(&mut self) {
        if let Some(saved) = self.idle_overlay.take() {
            for (c, value) in self.chans.iter_mut().zip(saved) {
                write(&c.path, if c.trig.is_empty() { value.max(0) } else { 0 });
                c.last = -1;
            }
            self.restore_triggers();
        }
    }

    fn frame(&mut self) {
        if self.vol_flash.is_some() || self.muted { self.begin_idle_overlay(); }
        if let Some(flash) = self.vol_flash {
            if let Some((level, opacity)) = flash.sample(Instant::now()) {
                let groups = self.groups.max(1);
                let pattern = (self.effective_style() != "builtin")
                    .then(|| self.catalog.volume.as_ref())
                    .flatten()
                    .map(|pattern| pattern.sample_volume_level(level, groups));
                let progress = ((level - 1.0) / 9.0).clamp(0.0, 1.0);
                let red = (progress * 2.0).min(1.0);
                let green = ((1.0 - progress) * 2.0).min(1.0);
                let (r, g, b) = self.matrix.apply(red, green, 0.0);
                let fill = level * groups as f64 / 10.0;
                let brightness = opacity * self.bright_k.clamp(0.15, 0.85);
                for c in &mut self.chans {
                    let intensity = if level <= 0.0 {
                        0.0
                    } else if let Some(frames) = &pattern {
                        let [a, b, d] = frames[c.group % frames.len()];
                        a.max(b).max(d)
                    } else {
                        (fill - c.group as f64).clamp(0.0, 1.0)
                    };
                    let chan = match c.color_idx {
                        0 => r,
                        1 => g,
                        2 => b,
                        _ => 1.0,
                    };
                    let value = gamma_brightness(chan * intensity * brightness, c.max);
                    if value != c.last {
                        write(&c.path, value);
                        c.last = value;
                    }
                }
                return;
            }
            self.vol_flash = None;
            for c in &mut self.chans {
                c.last = -1;
            }
        }
        if self.mode == Mode::Off {
            if self.muted && !self.chans.is_empty() {
                for c in &mut self.chans {
                    let v = if c.color == "red" { gamma_brightness(0.35, c.max) } else { 0 };
                    if v != c.last {
                        write(&c.path, v);
                        c.last = v;
                    }
                }
            }
            if !self.muted { self.finish_idle_overlay(); }
            if !self.clock.is_empty()
                && let Some(cb) = &self.clock_fn
                && let Some((hh, mm)) = cb()
            {
                let mask = clock_digits_mask(hh, mm);
                for c in &mut self.clock {
                    let lit = clock_seg_lit(&c.color, self.clock_one_based, &mask).unwrap_or(false);
                    let v = if lit { gamma_brightness(0.6, c.max) } else { 0 };
                    if v != c.last {
                        write(&c.path, v);
                        c.last = v;
                    }
                }
            }
            return;
        }
        self.level = self.level * 0.6 + self.target * 0.4;
        self.target *= 0.5;
        self.hear = self.hear * 0.6 + self.hear_t * 0.4;
        self.hear_t *= 0.5;
        let t = self.since.elapsed().as_secs_f64();
        let pal = self.palette.get(self.mode);
        let (mode, one_based, level, hear, groups, lvl_elapsed, doa) =
            (self.mode, self.clock_one_based, self.level, self.hear, self.groups, self.lvl_at.elapsed(), self.doa);
        if !self.clock.is_empty() {
            self.frames += 1;
            let k = (pal.iter().fold(0f64, |a, &v| a.max(v)) * 1.6).min(1.0);
            let rewrite = self.frames % 12 == 0; // maind мог дорисовать время
            for c in self.clock.iter_mut() {
                if rewrite {
                    c.last = -1;
                }
                let s = Self::clock_shape_at(mode, one_based, level, hear, &c.color, t);
                let v = gamma_brightness(k * s, c.max);
                if v != c.last {
                    write(&c.path, v);
                    c.last = v;
                }
            }
        }
        let style = self.effective_style().to_string();
        if style != "builtin"
            && let Some(pat) = self.catalog.get(mode).cloned()
        {
            let elapsed_ms = (t * 1000.0).max(0.0) as u64;
            let sampled = pat.sample(elapsed_ms, groups.max(1));
            match sampled {
                None => {
                    self.until = Some(Instant::now());
                    for c in self.chans.iter_mut() {
                        if c.last != 0 {
                            write(&c.path, 0);
                            c.last = 0;
                        }
                    }
                }
                Some(rgb_groups) => {
                    let max_luma = pat.max_luma.max(0.05);
                    let bright_k = self.bright_k.clamp(0.0, 1.0);
                    for c in self.chans.iter_mut() {
                        let rgb = rgb_groups[c.group % rgb_groups.len()];
                        let doa_k = if mode == Mode::Listening {
                            Self::doa_multiplier(doa, groups, c.group)
                        } else {
                            1.0
                        };
                        let intensity = if style == "native" {
                            let (mr, mg, mb) = self.matrix.apply(rgb[0], rgb[1], rgb[2]);
                            let chan = match c.color_idx {
                                0 => mr,
                                1 => mg,
                                2 => mb,
                                _ => mr.min(mg).min(mb),
                            };
                            chan * bright_k * doa_k
                        } else {
                            let luma = (0.299 * rgb[0] + 0.587 * rgb[1] + 0.114 * rgb[2])
                                .max(rgb[0].max(rgb[1]).max(rgb[2]));
                            let wave = (luma / max_luma).clamp(0.0, 1.0);
                            pal[c.color_idx] * wave * doa_k
                        };
                        let v = gamma_brightness(intensity, c.max);
                        if v != c.last {
                            write(&c.path, v);
                            c.last = v;
                        }
                    }
                }
            }
            return;
        }
        for c in self.chans.iter_mut() {
            let s = Self::shape_at(mode, groups, lvl_elapsed, level, doa, c.group, t);
            let v = gamma_brightness(pal[c.color_idx] * s, c.max);
            if v != c.last {
                write(&c.path, v);
                c.last = v;
            }
        }
    }

    // Последний пиксель зарезервирован. Палитра уже учитывает яркость и цвет корпуса.
    fn ring_frame(&self, now: Instant) -> Option<[u8; STATION2_PIXELS * 4]> {
        let mut buf = [0u8; STATION2_PIXELS * 4];
        if self.off && self.mode == Mode::Off {
            return None;
        }
        let k = self.bright_k.clamp(0.0, 1.0);
        if let Some((level, opacity)) = self.vol_flash.and_then(|flash| flash.sample(now)) {
            let n = ((level / 10.0) * RING_LEDS as f64).round() as usize;
            let red = ((level - 1.0) / 9.0).clamp(0.0, 1.0);
            let g = ((1.0 - red) * 180.0 * opacity * k) as u8;
            let r = (red * 220.0 * opacity * k) as u8;
            for i in 0..n.min(RING_LEDS) {
                put_rgb(&mut buf, i, r, g, 0);
            }
        } else if self.muted {
            for i in 0..RING_LEDS {
                put_rgb(&mut buf, i, (90.0 * k) as u8, 0, 0);
            }
        } else if self.mode == Mode::Off {
            return None;
        } else {
            let [r, g, b, _] = self.palette.get(self.mode);
            let t = now.saturating_duration_since(self.since).as_secs_f64();
            let elapsed = now.saturating_duration_since(self.lvl_at);
            for i in 0..RING_LEDS {
                let v = 255.0 * Self::shape_at(self.mode, RING_LEDS, elapsed, self.level, self.doa, i, t);
                put_rgb(&mut buf, i, (r * v) as u8, (g * v) as u8, (b * v) as u8);
            }
        }
        Some(buf)
    }

    fn paint_station2(&mut self) {
        if !station_fb() {
            return;
        }
        let now = Instant::now();
        if let Some(buf) = self.ring_frame(now) {
            self.ring_clear.lit();
            let _ = write_fb(&buf);
        } else {
            self.ring_clear.clear(now, || write_fb(&[0u8; STATION2_PIXELS * 4]));
        }
    }
}

impl Leds {
    pub fn new(source: Box<dyn Fn() -> LedSettings + Send + Sync>) -> Arc<Leds> {
        let mut chans = vec![];
        let mut clock = vec![];
        let mut groups: BTreeMap<String, usize> = BTreeMap::new();
        let mut entries: Vec<PathBuf> = std::fs::read_dir("/sys/class/leds").map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default();
        entries.sort();
        for e in entries {
            let name = e.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
            let Some(color) = ["red", "green", "blue", "white"].iter().rev().find(|c| name.contains(*c)) else { continue };
            if name.contains("mute") {
                continue;
            }
            let mut max = read_int(&e.join("max_brightness"));
            if max <= 0 {
                max = 255;
            }
            if let Some(i) = name.rfind("clock") {
                let seg = name[i + 5..].trim_start_matches(['-', '_', ':']).to_string();
                clock.push(Chan {
                    path: e.join("brightness"),
                    color: seg,
                    color_idx: 3,
                    max,
                    group: 0,
                    last: -1,
                    trig: String::new(),
                });
                continue;
            }
            let key = name.replacen(color, "", 1);
            let n = groups.len();
            let group = *groups.entry(key).or_insert(n);
            chans.push(Chan {
                path: e.join("brightness"),
                color: color.to_string(),
                color_idx: color_idx(color),
                max,
                group,
                last: -1,
                trig: String::new(),
            });
        }
        let clock_one_based = !clock.iter().any(|c| c.color == "g0") && clock.iter().any(|c| c.color == "g4");
        let matrix = load_color_matrix();
        let catalog = crate::led_pattern::LedCatalog::discover_default();
        let now = Instant::now();
        let inner = Arc::new(Inner {
            st: Mutex::new(St {
                palette: default_palette(),
                matrix,
                style: "builtin".into(),
                preview_style: None,
                bright_k: 0.45,
                catalog,
                off: false,
                stopped: false,
                chans,
                clock,
                clock_one_based,
                saved: HashMap::new(),
                ring_clear: RingClear::default(),
                idle_overlay: None,
                mode: Mode::Off,
                until: None,
                groups: groups.len(),
                since: now,
                level: 0.0,
                target: 0.0,
                hear: 0.0,
                hear_t: 0.0,
                frames: 0,
                lvl_at: now,
                phase: Mode::Off,
                doa: None,
                muted: false,
                vol_flash: None,
                clock_fn: None,
            }),
            wake: Condvar::new(),
            source,
        });
        let l = Arc::new(Leds { inner: inner.clone() });
        if inner.st.lock().unwrap().available() {
            std::thread::Builder::new()
                .name("leds".into())
                .stack_size(128 * 1024)
                .spawn(move || {
                    let mut st = inner.st.lock().unwrap();
                    loop {
                        if st.stopped {
                            st.mode = Mode::Off;
                            st.off = true;
                            st.paint_station2();
                            break;
                        }
                        if st.mode == Mode::Off {
                            if st.vol_flash.is_some() {
                                st.frame();
                                st.paint_station2();
                                let (guard, _) = inner.wake.wait_timeout(st, VOLUME_FRAME_INTERVAL).unwrap();
                                st = guard;
                                continue;
                            }
                            st.paint_station2();
                            if let Some(at) = st.ring_clear.retry {
                                let wait = at.saturating_duration_since(Instant::now());
                                st = inner.wake.wait_timeout(st, wait).unwrap().0;
                                continue;
                            }
                            if st.clock_fn.is_some() && !st.clock.is_empty() {
                                st.frame();
                                let (guard, _) = inner.wake.wait_timeout(st, Duration::from_secs(1)).unwrap();
                                st = guard;
                                continue;
                            }
                            st = inner.wake.wait(st).unwrap();
                            continue;
                        }
                        st.frame();
                        st.paint_station2();
                        if st.until.is_some_and(|u| Instant::now() >= u) {
                            drop(st);
                            inner.set_inner(Mode::Off, false);
                            st = inner.st.lock().unwrap();
                            continue;
                        }
                        let interval = if st.vol_flash.is_some() {
                            VOLUME_FRAME_INTERVAL
                        } else {
                            Duration::from_millis(40)
                        };
                        let (guard, _) = inner.wake.wait_timeout(st, interval).unwrap();
                        st = guard;
                    }
                })
                .ok();
        }
        l
    }

    pub fn available(&self) -> bool {
        self.inner.st.lock().unwrap().available()
    }

    /// Громкость голоса в микрофоне (0..1), пока Джарвис слушает — линия на часах Мини 3.
    pub fn hear(&self, v: f64) {
        let mut st = self.inner.st.lock().unwrap();
        if !st.clock.is_empty() {
            st.hear_t = st.hear_t.max(v.min(1.0));
        }
    }

    /// Громкость голоса Джарвиса прямо сейчас (0..1): кольцо вспыхивает в такт.
    pub fn level(&self, v: f64) {
        let mut st = self.inner.st.lock().unwrap();
        st.target = st.target.max(v.min(1.0));
        st.lvl_at = Instant::now();
    }

    pub fn set_doa(&self, deg: f64) {
        if deg.is_finite() {
            self.inner.st.lock().unwrap().doa = Some((deg, Instant::now()));
        }
    }

    /// Не стираем индикацию Алисы повторным гашением через 100 мс.
    pub fn yield_station2_ring(&self) {
        let mut st = self.inner.st.lock().unwrap();
        st.ring_clear = RingClear::default();
        st.vol_flash = None;
    }

    pub fn set_muted(&self, muted: bool) {
        let mut st = self.inner.st.lock().unwrap();
        st.muted = muted;
        for c in &mut st.chans {
            c.last = -1;
        }
        st.frame();
        st.paint_station2();
        self.inner.wake.notify_one();
    }

    pub fn flash_volume(&self, lvl: i64) {
        let mut st = self.inner.st.lock().unwrap();
        st.vol_flash = Some(VolumeFlash::new(lvl, st.vol_flash, Instant::now()));
        st.frame();
        st.paint_station2();
        self.inner.wake.notify_one();
    }

    pub fn set_clock_source(&self, f: ClockSource) {
        self.inner.st.lock().unwrap().clock_fn = Some(f);
        self.inner.wake.notify_one();
    }

    /// Цвета и яркость из настроек.
    pub fn configure(&self, s: &LedSettings) {
        {
            let mut st = self.inner.st.lock().unwrap();
            let m = st.matrix;
            st.palette = palette_of(s, &m);
            st.style = s.effective_style().to_string();
            st.bright_k = s.brightness.clamp(0, 100) as f64 / 100.0;
            st.off = !s.enabled;
            if st.mode == Mode::Off {
                st.paint_station2();
            }
        }
        if !s.enabled {
            self.set(Mode::Off);
        }
    }

    pub fn system_patterns(&self) -> serde_json::Value {
        let st = self.inner.st.lock().unwrap();
        serde_json::json!({
            "available": st.catalog.has_any(),
            "names": st.catalog.available_names,
            "clock_binscled": st.catalog.has_clock_binscled,
        })
    }

    pub fn has_system_patterns(&self) -> bool {
        self.inner.st.lock().unwrap().catalog.has_any()
    }

    /// Показать цвет на dur (примерка цвета в настройках). Работает и при выключенной подсветке.
    pub fn show(self: &Arc<Self>, mode: Mode, hex: &str, bright: i64, dur: Duration) {
        self.show_with_style(mode, hex, bright, None, dur);
    }

    pub fn show_with_style(
        self: &Arc<Self>,
        mode: Mode,
        hex: &str,
        bright: i64,
        style: Option<&str>,
        dur: Duration,
    ) {
        let same = {
            let mut st = self.inner.st.lock().unwrap();
            let c = color_rgbw_with_matrix(hex, bright, &st.matrix);
            st.palette.set(mode, c);
            st.bright_k = bright.clamp(0, 100) as f64 / 100.0;
            st.preview_style = style.map(|v| v.to_string());
            st.since = Instant::now();
            let same = st.mode == mode;
            if same {
                st.frame();
            }
            same
        };
        if !same {
            self.inner.set_inner(mode, true);
        }
        {
            let mut st = self.inner.st.lock().unwrap();
            if st.mode == mode {
                st.until = Some(Instant::now() + dur);
                self.inner.wake.notify_one();
            }
        }
    }

    pub fn flash_error(self: &Arc<Self>) {
        let s = (self.inner.source)();
        if !s.enabled {
            return;
        }
        self.show(Mode::Error, "#ef4444", s.brightness.max(65), Duration::from_secs(2));
    }

    pub fn flash_bluetooth(self: &Arc<Self>) {
        let s = (self.inner.source)();
        if !s.enabled {
            return;
        }
        self.show(Mode::Bluetooth, "#2563eb", s.brightness.max(65), Duration::from_secs(4));
    }

    /// Что делает Джарвис (даже если подсветки нет) — для панели.
    pub fn phase(&self) -> Mode {
        self.inner.st.lock().unwrap().phase
    }

    pub fn set(&self, mode: Mode) {
        self.inner.set_inner(mode, false)
    }

    pub fn keep_alive(&self) {
        let activate = {
            let mut st = self.inner.st.lock().unwrap();
            match st.mode {
                Mode::Listening => {
                    st.until = Some(Instant::now() + Duration::from_secs(20));
                    false
                }
                Mode::Off => !st.off && st.available(),
                Mode::Thinking | Mode::Speaking | Mode::Alarm | Mode::Error | Mode::Bluetooth => false,
            }
        };
        if activate {
            self.set(Mode::Listening);
        }
    }
}

impl Inner {
    fn set_inner(&self, mode: Mode, force: bool) {
        let mut st = self.st.lock().unwrap();
        if !force {
            st.phase = mode;
            st.preview_style = None;
        }
        if st.mode == Mode::Off && mode != Mode::Off && !force {
            let s = (self.source)();
            let m = st.matrix;
            st.palette = palette_of(&s, &m);
            st.style = s.effective_style().to_string();
            st.bright_k = s.brightness.clamp(0, 100) as f64 / 100.0;
            st.off = !s.enabled;
        }
        if mode == st.mode || !st.available() || (st.off && mode != Mode::Off && !force) {
            return;
        }
        if st.mode == Mode::Off {
            st.finish_idle_overlay();
            let paths: Vec<PathBuf> = st.chans.iter().chain(st.clock.iter()).map(|c| c.path.clone()).collect();
            for p in paths {
                let v = read_int(&p);
                st.saved.insert(p, v);
            }
            st.hear = 0.0;
            st.hear_t = 0.0;
            st.take_triggers();
        }
        st.mode = mode;
        st.since = Instant::now();
        if mode == Mode::Off {
            let St { chans, clock, saved, .. } = &mut *st;
            for c in chans.iter_mut() {
                // Для каналов со штатным триггером ядра (ledfb-logo на Мини 3, led_ring_fb на Лайт 2)
                // чтение brightness до захвата может вернуть 255 — гасим в 0 перед возвратом триггера,
                // иначе при возврате триггера кольцо может остаться гореть белым.
                let val = if !c.trig.is_empty() {
                    0
                } else {
                    saved.get(&c.path).copied().unwrap_or(0).max(0)
                };
                write(&c.path, val);
                c.last = -1;
            }
            for c in clock.iter_mut() {
                if let Some(&v) = saved.get(&c.path)
                    && v >= 0
                {
                    write(&c.path, v);
                }
                c.last = -1;
            }
            st.restore_triggers();
            if st.muted || st.vol_flash.is_some() {
                st.frame();
            }
        } else {
            st.frame();
        }
        if mode == Mode::Off {
            st.preview_style = None;
        }
        st.until = match mode {
            Mode::Listening => Some(Instant::now() + Duration::from_secs(20)),
            Mode::Error | Mode::Bluetooth => Some(Instant::now() + Duration::from_secs(30)),
            Mode::Thinking | Mode::Speaking | Mode::Alarm => Some(Instant::now() + Duration::from_secs(600)),
            Mode::Off => None,
        };
        st.paint_station2();
        self.wake.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_ring_framebuffer_is_cleared_but_screen_is_not() {
        let dir = std::env::temp_dir().join(format!("jarvis-fb-test-{}", crate::settings::rand_hex(6)));
        let (sys, dev) = (dir.join("sys"), dir.join("dev"));
        for (fb, name, size, stride) in [("fb0", "YNDX LED ring", "3,1", "9"), ("fb1", "osd", "800,480", "3200")] {
            std::fs::create_dir_all(sys.join(fb)).unwrap();
            std::fs::write(sys.join(fb).join("name"), format!("{name}\n")).unwrap();
            std::fs::write(sys.join(fb).join("virtual_size"), format!("{size}\n")).unwrap();
            std::fs::write(sys.join(fb).join("stride"), format!("{stride}\n")).unwrap();
        }
        std::fs::create_dir_all(&dev).unwrap();
        std::fs::write(dev.join("fb0"), [0x80, 0, 0xff, 0x80, 0, 0xff, 0x80, 0, 0xff]).unwrap();
        std::fs::write(dev.join("fb1"), [7u8; 16]).unwrap();
        assert_eq!(super::clear_led_framebuffers(&sys, &dev), 1);
        assert_eq!(std::fs::read(dev.join("fb0")).unwrap(), vec![0u8; 9]);
        assert_eq!(std::fs::read(dev.join("fb1")).unwrap(), vec![7u8; 16]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn station2_rejects_unrelated_displays() {
        assert!(ring_geometry("89,1", "356", true));
        assert!(ring_geometry("", "", true));
        assert!(!ring_geometry("890,480", "3560", true));
        assert!(!ring_geometry("89,480", "356", false));
        assert!(!ring_geometry("", "356", false));
    }

    #[test]
    fn station2_ring_uses_palette_and_returns_to_idle() {
        let leds = Leds::new(Box::new(crate::settings::default_led));
        let mut st = leds.inner.st.lock().unwrap();
        let now = Instant::now();
        assert!(st.ring_frame(now).is_none());
        st.mode = Mode::Listening;
        st.since = now;
        st.palette.listening = color_rgbw("#00ff00", 50);
        let buf = st.ring_frame(now).unwrap();
        assert_eq!(&buf[..4], &[0, 127, 0, 0]);
        assert_eq!(&buf[RING_LEDS * 4..], &[0; 4]);
        st.mode = Mode::Off;
        st.muted = true;
        assert!(st.ring_frame(now).unwrap()[0] > 0);
        st.off = true;
        assert!(st.ring_frame(now).is_none());
        st.off = false;
        st.muted = false;
        assert!(st.ring_frame(now).is_none());
    }

    #[test]
    fn station2_pixel_is_rgb() {
        let mut buf = [0u8; 8];
        put_rgb(&mut buf, 1, 10, 20, 30);
        assert_eq!(&buf[4..8], &[10, 20, 30, 0]);
    }

    #[test]
    fn volume_retargets_from_current_frame_and_fades() {
        let now = Instant::now();
        let initial = VolumeFlash::new(1, None, now);
        assert_eq!(initial.sample(now), Some((1.0, 0.0)));
        let settled = now + VOLUME_TRANSITION;
        let upward = VolumeFlash::new(10, Some(initial), settled);
        let middle = settled + VOLUME_TRANSITION / 2;
        assert_eq!(upward.sample(middle), Some((5.5, 1.0)));

        let downward = VolumeFlash::new(1, Some(upward), middle);
        assert_eq!(downward.sample(middle), upward.sample(middle));
        assert_eq!(downward.sample(middle + VOLUME_TRANSITION), Some((1.0, 1.0)));
        let fading = middle + (VOLUME_FADE_START + VOLUME_END) / 2;
        assert_eq!(downward.sample(fading), Some((1.0, 0.5)));
        let again = VolumeFlash::new(10, Some(downward), fading);
        assert_eq!(again.sample(fading), downward.sample(fading));
        assert_eq!(downward.sample(middle + VOLUME_END), None);
    }

    #[test]
    fn colors() {
        let c = super::color("#ff8000", 50);
        assert!((c["red"] - 0.5).abs() < 1e-9 && (c["green"] - 0.5 * 128.0 / 255.0).abs() < 1e-9 && c["blue"] == 0.0);
        assert_eq!(super::current_trigger("none [led_ring_fb] timer"), "led_ring_fb");
    }

    #[test]
    fn clock_digit_positions_and_cucumber_hyphens() {
        assert_eq!(clock_digit_pos("g0", false), Some(0));
        assert_eq!(clock_digit_pos("g3", false), Some(3));
        assert_eq!(clock_digit_pos("g4", false), None);
        assert_eq!(clock_digit_pos("g1", true), Some(0));
        assert_eq!(clock_digit_pos("-g1", true), Some(0));
        assert_eq!(clock_digit_pos("-g4", true), Some(3));
        assert_eq!(clock_digit_pos("-g0", true), None);
    }

    #[test]
    fn color_matrix_parses_and_applies_calibration() {
        let json = r#"{
            "type": "matrix",
            "matrix": [
                [ 1.70072241, -0.03917464,  0.00178461],
                [-0.02220283,  0.91253246, -0.01973520],
                [ 0.00005992,  0.03041158,  1.09972602]
            ]
        }"#;
        let m = ColorMatrix::parse(json).unwrap();
        let (r, g, b) = m.apply(0.5, 0.5, 0.0);
        assert!((r - 0.830773885).abs() < 1e-6);
        assert!((g - 0.445164815).abs() < 1e-6);
        assert!((b - 0.01523575).abs() < 1e-6);
        assert_eq!(m.apply(1.0, 0.0, 0.0).0, 1.0); // clamp top
        assert_eq!(m.apply(0.0, 1.0, 0.0).0, 0.0); // clamp negative off-diagonal
    }

    #[test]
    fn serial_to_shell_color_and_gamma() {
        let cmdline = "console=ttyS0 androidboot.serialno=LR000000000000000000000000000000 root=/dev/ram0";
        assert_eq!(
            extract_serial_from_cmdline(cmdline).and_then(shell_color_from_serial),
            Some("red")
        );
        assert_eq!(shell_color_from_serial("LB123"), Some("beige"));
        assert_eq!(shell_color_from_serial("LK123"), Some("pink"));
        assert_eq!(shell_color_from_serial("LP123"), Some("purple"));
        assert_eq!(shell_color_from_serial("LY123"), Some("yellow"));
        assert_eq!(shell_color_from_serial("LG123"), Some("green"));

        assert_eq!(gamma_brightness(0.0, 255), 0);
        assert_eq!(gamma_brightness(1.0, 255), 255);
        assert_eq!(gamma_brightness(0.01, 255), 1); // мягкий пол, не тухнет на минимальном дыхании
        assert!(gamma_brightness(0.5, 255) < 64); // 0.5^2.2 ≈ 0.217 -> 55
    }

    #[test]
    fn clock_digits_mask_renders_time() {
        let m = clock_digits_mask(12, 30);
        // digit 1: b, c only
        assert_eq!(m[0], [false, true, true, false, false, false, false]);
        // digit 2: a, b, d, e, g
        assert_eq!(m[1], [true, true, false, true, true, false, true]);
        // digit 3: a, b, c, d, g
        assert_eq!(m[2], [true, true, true, true, false, false, true]);
        // digit 0: a, b, c, d, e, f
        assert_eq!(m[3], [true, true, true, true, true, true, false]);
        assert_eq!(clock_seg_lit("a0", false, &m), Some(false));
        assert_eq!(clock_seg_lit("b0", false, &m), Some(true));
    }

    #[test]
    fn triggered_channels_clear_to_zero_before_restoring_trigger() {
        let dir = std::env::temp_dir().join(format!("jarvis-led-test-{}", crate::settings::rand_hex(6)));
        let trig_led = dir.join("bergamot_red_logo0");
        let plain_led = dir.join("mini2_red_ring1");
        std::fs::create_dir_all(&trig_led).unwrap();
        std::fs::create_dir_all(&plain_led).unwrap();
        std::fs::write(trig_led.join("brightness"), "255").unwrap();
        std::fs::write(trig_led.join("trigger"), "none [ledfb-logo] timer").unwrap();
        std::fs::write(plain_led.join("brightness"), "12").unwrap();
        std::fs::write(plain_led.join("trigger"), "[none] timer").unwrap();

        let now = Instant::now();
        let inner = Inner {
            st: Mutex::new(St {
                palette: default_palette(),
                matrix: ColorMatrix::default(),
                style: "builtin".into(),
                preview_style: None,
                bright_k: 0.45,
                catalog: Default::default(),
                off: false,
                stopped: false,
                chans: vec![
                    Chan {
                        path: trig_led.join("brightness"),
                        color: "red".into(),
                        color_idx: 0,
                        max: 255,
                        group: 0,
                        last: -1,
                        trig: String::new(),
                    },
                    Chan {
                        path: plain_led.join("brightness"),
                        color: "red".into(),
                        color_idx: 0,
                        max: 255,
                        group: 1,
                        last: -1,
                        trig: String::new(),
                    },
                ],
                clock: vec![],
                clock_one_based: false,
                saved: HashMap::new(),
                ring_clear: RingClear::default(),
                idle_overlay: None,
                mode: Mode::Off,
                until: None,
                groups: 2,
                since: now,
                level: 0.0,
                target: 0.0,
                hear: 0.0,
                hear_t: 0.0,
                frames: 0,
                lvl_at: now,
                phase: Mode::Off,
                doa: None,
                muted: false,
                vol_flash: None,
                clock_fn: None,
            }),
            wake: Condvar::new(),
            source: Box::new(crate::settings::default_led),
        };

        {
            let mut state = inner.st.lock().unwrap();
            state.vol_flash = Some(VolumeFlash::new(7, None, Instant::now() - VOLUME_TRANSITION));
            state.frame();
            assert_ne!(read_int(&plain_led.join("brightness")), 12);
            state.vol_flash = Some(VolumeFlash::new(7, None, Instant::now() - VOLUME_END));
            state.frame();
            assert_eq!(read_int(&plain_led.join("brightness")), 12);
            assert!(state.idle_overlay.is_none());
            assert_eq!(std::fs::read_to_string(trig_led.join("trigger")).unwrap(), "ledfb-logo");
            // sysfs shows the selected trigger in brackets, unlike this test file.
            std::fs::write(trig_led.join("trigger"), "none [ledfb-logo]").unwrap();
        }
        inner.set_inner(Mode::Listening, false);
        assert_eq!(std::fs::read_to_string(trig_led.join("trigger")).unwrap(), "none");
        inner.set_inner(Mode::Off, false);
        assert_eq!(std::fs::read_to_string(trig_led.join("brightness")).unwrap(), "0");
        assert_eq!(std::fs::read_to_string(trig_led.join("trigger")).unwrap(), "ledfb-logo");
        assert_eq!(std::fs::read_to_string(plain_led.join("brightness")).unwrap(), "12");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn keep_alive_extends_listening_until_and_respects_disabled_setting() {
        let dir = std::env::temp_dir().join(format!("jarvis-led-ka-{}", crate::settings::rand_hex(6)));
        let led_dir = dir.join("mini2_blue_ring1");
        std::fs::create_dir_all(&led_dir).unwrap();
        std::fs::write(led_dir.join("brightness"), "0").unwrap();
        std::fs::write(led_dir.join("trigger"), "[none] timer").unwrap();

        let now = Instant::now();
        let leds = Leds {
            inner: Arc::new(Inner {
                st: Mutex::new(St {
                    palette: default_palette(),
                    matrix: ColorMatrix::default(),
                    style: "builtin".into(),
                    preview_style: None,
                    bright_k: 0.45,
                    catalog: Default::default(),
                    off: false,
                    stopped: false,
                    chans: vec![Chan {
                        path: led_dir.join("brightness"),
                        color: "blue".into(),
                        color_idx: 2,
                        max: 255,
                        group: 0,
                        last: -1,
                        trig: String::new(),
                    }],
                    clock: vec![],
                    clock_one_based: false,
                    saved: HashMap::new(),
                ring_clear: RingClear::default(),
                idle_overlay: None,
                    mode: Mode::Off,
                    until: None,
                    groups: 1,
                    since: now,
                    level: 0.0,
                    target: 0.0,
                    hear: 0.0,
                    hear_t: 0.0,
                    frames: 0,
                    lvl_at: now,
                    phase: Mode::Off,
                    doa: None,
                    muted: false,
                    vol_flash: None,
                    clock_fn: None,
                }),
                wake: Condvar::new(),
                source: Box::new(crate::settings::default_led),
            }),
        };

        leds.set(Mode::Listening);
        let expired = Instant::now() - Duration::from_secs(1);
        leds.inner.st.lock().unwrap().until = Some(expired);
        leds.keep_alive();
        let renewed = leds.inner.st.lock().unwrap().until.unwrap();
        assert!(renewed > expired + Duration::from_secs(10));

        leds.set(Mode::Off);
        leds.inner.st.lock().unwrap().off = true;
        leds.keep_alive();
        assert_eq!(leds.phase(), Mode::Off);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn system_native_and_volume_led_patterns_drive_channels_with_builtin_fallback() {
        let root = std::env::temp_dir().join(format!("jarvis-led-pat-{}", crate::settings::rand_hex(6)));
        let sys_dir = root.join("patterns");
        let led0_dir = root.join("ring0_red");
        let led1_dir = root.join("ring1_red");
        let led0_blue = root.join("ring0_blue");
        let led1_blue = root.join("ring1_blue");
        for d in [&sys_dir, &led0_dir, &led1_dir, &led0_blue, &led1_blue] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(sys_dir.join("alice_thinking.led"), "loop\nff0000 0000ff 500\n").unwrap();
        std::fs::write(
            sys_dir.join("volume.led"),
            "000000 000000 100\nffffff 000000 100\nffffff ffffff 100\n",
        )
        .unwrap();

        let catalog = crate::led_pattern::LedCatalog::discover_from_dirs(&[sys_dir.as_path()], &root.join("noclock"));
        assert!(catalog.has_any());

        let make_chan = |path: PathBuf, color: &str, color_idx: usize, group: usize| Chan {
            path,
            color: color.into(),
            color_idx,
            max: 255,
            group,
            last: -1,
            trig: String::new(),
        };
        let now = Instant::now();
        let st_base = |style: &str, catalog: crate::led_pattern::LedCatalog| St {
            palette: palette_of(&crate::settings::LedSettings {
                enabled: true,
                brightness: 100,
                listening: "#ffffff".into(),
                thinking: "#ff0000".into(),
                speaking: "#00ff00".into(),
                style: style.into(),
            }, &ColorMatrix::default()),
            matrix: ColorMatrix::default(),
            style: style.into(),
            preview_style: None,
            bright_k: 1.0,
            catalog,
            off: false,
            stopped: false,
            chans: vec![
                make_chan(led0_dir.join("brightness"), "red", 0, 0),
                make_chan(led0_blue.join("brightness"), "blue", 2, 0),
                make_chan(led1_dir.join("brightness"), "red", 0, 1),
                make_chan(led1_blue.join("brightness"), "blue", 2, 1),
            ],
            clock: vec![],
            clock_one_based: false,
            saved: HashMap::new(),
                ring_clear: RingClear::default(),
                idle_overlay: None,
            mode: Mode::Thinking,
            until: None,
            groups: 2,
            since: now,
            level: 0.0,
            target: 0.0,
            hear: 0.0,
            hear_t: 0.0,
            frames: 0,
            lvl_at: now,
            phase: Mode::Thinking,
            doa: None,
            muted: false,
            vol_flash: None,
            clock_fn: None,
        };

        // Native mode preserves firmware colors (group 0 -> red, group 1 -> blue).
        let mut st_nat = st_base("native", catalog.clone());
        st_nat.frame();
        assert_eq!(read_int(&led0_dir.join("brightness")), 255);
        assert_eq!(read_int(&led0_blue.join("brightness")), 0);
        assert_eq!(read_int(&led1_dir.join("brightness")), 0);
        assert_eq!(read_int(&led1_blue.join("brightness")), 255);

        // System mode tints the firmware wave using the user palette (#ff0000 for thinking).
        let mut st_sys = st_base("system", catalog.clone());
        st_sys.frame();
        assert_eq!(read_int(&led0_dir.join("brightness")), 255);
        assert_eq!(read_int(&led1_blue.join("brightness")), 0);
        assert!(read_int(&led1_dir.join("brightness")) > 200);

        // volume.led drives step 5 (middle frame: group 0 lit, group 1 off).
        st_sys.vol_flash = Some(VolumeFlash::new(5, None, Instant::now() - VOLUME_TRANSITION));
        st_sys.frame();
        assert!(read_int(&led0_dir.join("brightness")) > 100);
        assert_eq!(read_int(&led1_dir.join("brightness")), 0);

        // Missing patterns fall back cleanly to builtin math.
        let mut st_empty = st_base("system", crate::led_pattern::LedCatalog::default());
        assert_eq!(st_empty.effective_style(), "builtin");
        st_empty.mode = Mode::Error;
        st_empty.frame();
        assert!(read_int(&led0_dir.join("brightness")) > 0);

        let _ = std::fs::remove_dir_all(root);
    }
}
