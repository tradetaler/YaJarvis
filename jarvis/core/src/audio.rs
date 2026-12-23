//! Звук колонки: микрофон — обработанный канал vqe_0 (эхо- и шумоподавление Яндекса) через наш
//! vqe_tap.so в maind; динамик — aplay в тот же ALSA-микшер, что и у Алисы.

use jarvis_dsp::audio::{Limiter, OUT_RATE, Upsampler, gain_pcm};
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc::{Receiver, SyncSender, TrySendError, sync_channel},
    },
    thread,
    time::{Duration, Instant},
};

pub const MIC_RATE: u32 = 16000;

pub type Frame = Arc<[i16]>;

fn now_ms() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

/// Микрофон: датаграммы PCM s16le 16 кГц от vqe_tap.so, раздаются подписчикам.
pub struct Mic {
    path: PathBuf,
    subs: Mutex<HashMap<u64, SyncSender<Frame>>>,
    next: AtomicU64,
    seen: AtomicU64,
    button_check: AtomicU64,
    frames: AtomicU64,
    nonzero: AtomicU64,
    missed_deliveries: AtomicU64,
    muted: AtomicBool,
    /// Общее усиление (дБ) для всех подписчиков: слово, ИИ, записи для обучения.
    pub gain_db: Box<dyn Fn() -> i64 + Send + Sync>,
}

impl Mic {
    pub fn new(path: PathBuf, gain_db: Box<dyn Fn() -> i64 + Send + Sync>) -> Arc<Mic> {
        Arc::new(Mic {
            path,
            subs: Mutex::default(),
            next: AtomicU64::new(0),
            seen: AtomicU64::new(0),
            button_check: AtomicU64::new(0),
            frames: AtomicU64::new(0),
            nonzero: AtomicU64::new(0),
            missed_deliveries: AtomicU64::new(0),
            muted: AtomicBool::new(false),
            gain_db,
        })
    }

    pub fn set_muted(&self, m: bool) {
        self.muted.store(m, Ordering::Release);
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Acquire)
    }

    /// Проверяем только локальный приёмник. Отсутствие звука может означать
    /// аппаратное отключение, поэтому не трогаем Алису, VQE и питание.
    pub fn check_after_button(&self) {
        self.button_check.store(now_ms() + 1500, Ordering::Release);
    }

    fn take_rebind(&self, now: u64) -> bool {
        let deadline = self.button_check.load(Ordering::Acquire);
        deadline != 0 && now >= deadline
            && self.button_check.compare_exchange(deadline, 0, Ordering::AcqRel, Ordering::Relaxed).is_ok()
            && !self.is_muted()
    }

    /// Подписаться: кадры по ~10 мс; медленный подписчик теряет кадры, а не тормозит остальных.
    pub fn subscribe(&self, buf: usize) -> (u64, Receiver<Frame>) {
        let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = sync_channel(buf);
        self.subs.lock().unwrap().insert(id, tx);
        (id, rx)
    }

    pub fn unsubscribe(&self, id: u64) {
        self.subs.lock().unwrap().remove(&id);
    }

    /// Микрофон на связи: кадр был за последние 3 с.
    pub fn online(&self) -> bool {
        let last = self.seen.load(Ordering::Relaxed);
        last > 0 && now_ms().saturating_sub(last) < 3000
    }

    #[cfg(target_os = "linux")]
    pub fn received_frames(&self) -> bool {
        self.seen.load(Ordering::Relaxed) != 0
    }

    /// Короткое объяснение, почему звук с микрофона ещё не поступает.
    pub fn why(&self) -> String {
        if self.online() {
            return String::new();
        }
        #[cfg(target_os = "linux")]
        {
            let no_mic = std::path::Path::new("/data/opt/jarvisd/no-mic").exists();
            let no_alice = !no_mic
                && (std::path::Path::new("/data/opt/jarvisd/no-alice").exists()
                    || crate::vqe_ctl::is_standalone_vqe());
            let maps = crate::alice::voice_daemon_maps();
            let model_id = crate::hardware::station_model().id;
            let has_hifi_dsp = std::path::Path::new("/dev/hifi4dsp0").exists();
            if !no_mic && !maps.is_empty() && maps.iter().all(|m| classify_platformd_maps(m) == "loaded")
                && let Some(hint) = self.socket_hint()
            {
                return hint.into();
            }
            return why_from_state(no_mic, no_alice, &maps, model_id, has_hifi_dsp);
        }
        #[cfg(not(target_os = "linux"))]
        String::new()
    }

    #[cfg(target_os = "linux")]
    fn socket_hint(&self) -> Option<&'static str> {
        use std::{io::Read, os::unix::fs::FileTypeExt};
        if !self.path.metadata().is_ok_and(|m| m.file_type().is_socket()) {
            return Some("перехват загружен, но сокет микрофона не открыт");
        }
        let mut path = self.path.as_os_str().to_os_string();
        path.push(".diag");
        let mut note = String::new();
        std::fs::File::open(path).ok()?.take(16 << 10).read_to_string(&mut note).ok()?;
        if note.lines().any(|line| line == "socket create_failed") {
            return Some("перехват загружен, но не смог создать сокет отправки звука");
        }
        note.lines()
            .filter_map(|line| line.strip_prefix("socket send errno=")?.parse::<i32>().ok())
            .last()
            .filter(|&code| code != 0)
            .map(|code| match code {
                libc::EACCES | libc::EPERM => "у перехватчика нет доступа к сокету микрофона",
                libc::ENOENT | libc::ECONNREFUSED => "перехватчик не смог доставить звук до сокета микрофона",
                _ => "ошибка передачи звука в сокет микрофона, см. отчёт во вкладке «Логи»",
            })
    }

    /// Только счётчики с запуска. Пропуски считаются отдельно для каждого подписчика.
    pub fn stats(&self) -> String {
        format!("muted={} frames={} nonzero={} subscriber_drops={}",
            self.is_muted(), self.frames.load(Ordering::Relaxed),
            self.nonzero.load(Ordering::Relaxed), self.missed_deliveries.load(Ordering::Relaxed))
    }

    /// Раздать кадр (из сокета или для тестов).
    pub fn publish(&self, mut pcm: Vec<i16>) {
        if pcm.is_empty() { return; }
        if self.muted.load(Ordering::Acquire) {
            pcm.fill(0);
        } else {
            gain_pcm(&mut pcm, (self.gain_db)());
        }
        let pending = self.button_check.load(Ordering::Acquire);
        if pending != 0 && self.button_check.compare_exchange(pending, 0, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
            log::info!("Станция 2: после кнопки микрофона поступают аудиокадры");
        }
        self.frames.fetch_add(1, Ordering::Relaxed);
        if pcm.iter().any(|&s| s != 0) {
            self.nonzero.fetch_add(1, Ordering::Relaxed);
        }
        let f: Frame = pcm.into();
        self.seen.store(now_ms(), Ordering::Relaxed);
        let mut subs = self.subs.lock().unwrap();
        subs.retain(|_, tx| match tx.try_send(f.clone()) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                self.missed_deliveries.fetch_add(1, Ordering::Relaxed);
                true
            }
            Err(TrySendError::Disconnected(_)) => false,
        });
    }

    /// Слушать сокет (в своём потоке): упал — повтор через 3 с.
    pub fn run(self: Arc<Self>, store: crate::settings::Store) {
        thread::Builder::new()
            .name("mic".into())
            .stack_size(128 * 1024)
            .spawn(move || {
                loop {
                    if let Err(e) = self.serve(&store) {
                        log::info!("микрофон: {e} — повтор через 3 с");
                    }
                    thread::sleep(Duration::from_secs(3));
                }
            })
            .expect("поток микрофона");
    }

    #[cfg(unix)]
    fn serve(&self, store: &crate::settings::Store) -> std::io::Result<()> {
        loop {
            let mut far = FarField::default();
            let mut packets = MicPackets::default();
            receive_pcm(
                &self.path,
                |pcm| {
                    let muted = self.is_muted();
                    let now = Instant::now();
                    if muted || self.button_check.load(Ordering::Acquire) != 0 || packets.stale(now) {
                        packets = MicPackets::default();
                        far = FarField::default();
                    }
                    if muted {
                        self.publish(vec![0; pcm.len()]);
                        return;
                    }
                    packets.push(pcm, now, |mut frame| {
                        if store.far_field() {
                            far.process(&mut frame, store.mic_gain_db());
                        } else {
                            far = FarField::default();
                        }
                        self.publish(frame);
                    });
                },
                || self.take_rebind(now_ms()),
            )?;
            log::info!("Станция 2: после кнопки нет кадров, один раз переоткрываю приёмник микрофона");
        }
    }

    #[cfg(not(unix))]
    fn serve(&self, _store: &crate::settings::Store) -> std::io::Result<()> {
        Err(std::io::Error::other("микрофон есть только на колонке"))
    }
}

// VQE Станции 2 отдаёт 512 отсчётов. После трёх датаграмм по 160
// остаётся 32. VAD игнорирует такие фрагменты, поэтому собираем
// непрерывные кадры по 10 мс перед усилением и анализом речи.
#[cfg(any(unix, test))]
#[derive(Default)]
struct MicPackets {
    tail: Vec<i16>,
    last: Option<Instant>,
}

#[cfg(any(unix, test))]
impl MicPackets {
    const FRAME: usize = MIC_RATE as usize / 100;

    fn stale(&self, now: Instant) -> bool {
        self.last.is_some_and(|last| now.duration_since(last) > Duration::from_millis(100))
    }

    fn push(&mut self, pcm: Vec<i16>, now: Instant, mut send: impl FnMut(Vec<i16>)) {
        self.last = Some(now);
        if self.tail.is_empty() && pcm.len() == Self::FRAME {
            send(pcm);
            return;
        }
        let mut input = pcm.as_slice();
        while !input.is_empty() {
            if self.tail.is_empty() {
                self.tail.reserve(Self::FRAME);
            }
            let count = input.len().min(Self::FRAME - self.tail.len());
            self.tail.extend_from_slice(&input[..count]);
            input = &input[count..];
            if self.tail.len() == Self::FRAME {
                send(std::mem::take(&mut self.tail));
            }
        }
    }
}

/// Поднимаем слабые слоги до распознавания слова и отправки модели.
/// Оцениваем фон до усиления. Громкие пики сразу снимают добавку.
#[derive(Default)]
pub(crate) struct FarField {
    activity: crate::engine::InputActivity,
    extra: f32,
}

impl FarField {
    pub(crate) fn process(&mut self, pcm: &mut [i16], manual_db: i64) {
        // Если пользователь настроил усиление вручную, оставляем его прежний предел.
        let limit = if manual_db > 0 { 12 } else { 18 };
        if manual_db >= limit {
            self.extra = 0.0;
            return;
        }
        let max_gain = 10f32.powf((limit - manual_db.max(0)) as f32 / 20.0);
        for frame in pcm.chunks_mut(MIC_RATE as usize / 50) {
            let speech = self.activity.observe(frame, false, 15);
            // Ограничиваем добавку уровнем фона до усиления. В шумной
            // комнате не поднимаем шум вместе с тихими согласными.
            let max_gain = max_gain.min((48.0 / self.activity.background()).clamp(1.0, 8.0));
            let peak = frame.iter().map(|v| v.unsigned_abs()).max().unwrap_or(0) as f32;
            let ceiling = (3000.0 / peak.max(1.0)).clamp(1.0, max_gain) - 1.0;
            let duration = frame.len() as f32 / MIC_RATE as f32;
            let start = self.extra.min(ceiling);
            let target = if speech { ceiling } else { 0.0 };
            let rate = if speech { 0.025 } else { 0.055 };
            self.extra = start + (target - start) * (duration / rate).min(1.0);
            let step = (self.extra - start) / frame.len() as f32;
            if start > 0.0 || self.extra > 0.0 {
                for (i, sample) in frame.iter_mut().enumerate() {
                    *sample = (*sample as f32 * (1.0 + start + step * (i + 1) as f32)).round() as i16;
                }
            }
        }
    }
}

/// Усиление голоса Джарвиса при громкости 100% (голос моделей приходит тихим, около −22 дБ):
/// ×6,5 с ограничителем даёт речь около −8 дБ — чуть громче Алисы.
const PLAY_GAIN: f64 = 6.5;

struct Playing {
    child: Child,
    queue: Option<SyncSender<Vec<u8>>>,
    pump: thread::JoinHandle<std::io::Result<()>>,
    lim: Limiter,
    up: Option<Upsampler>,
    boost: f64,
    direct: bool,
    /// Голос идёт мимо Master (музыка Алисы приглушена): сами умножаем на прежний уровень Master.
    bypass_gain: Option<f32>,
    shaped: Vec<i16>,
    up_buf: Vec<i16>,
    /// Байт в очереди к aplay (ещё не отданы в его pipe): по ним видно, насколько голос отстаёт.
    queued: Arc<AtomicUsize>,
    /// Байт в секунду на входе aplay (моно s16le).
    out_bps: usize,
    /// Частота PCM, которую нам дают (до апсемплинга).
    in_rate: usize,
    /// Уже писали в журнал, что голос отстаёт (сбрасывается, когда догнали).
    lag_noted: bool,
    /// Сколько секунд пауз выкинули, догоняя.
    skipped: f64,
}

/// Живой голос (разговор) отстаёт больше этого: тихие куски выкидываем, пока не догоним.
const LIVE_LAG_MAX: f64 = 0.45;
/// Отставание опустилось до этого — считаем, что догнали.
const LIVE_LAG_OK: f64 = 0.2;

/// Плеер: один ответ = один процесс вывода. Стоп — SIGINT: aplay сам корректно отцепляется от dmix.
pub struct Player {
    cur: Mutex<Option<Playing>>,
    generation: AtomicU64,
    mini1_pcm: Option<PathBuf>,
    /// 0..100, читается на каждом куске.
    pub volume: Box<dyn Fn() -> i64 + Send + Sync>,
    /// Поправка к громкости голоса от громкости самой колонки (1 — без поправки).
    pub trim: Box<dyn Fn() -> f64 + Send + Sync>,
}

impl Player {
    pub fn new(data: &Path, volume: Box<dyn Fn() -> i64 + Send + Sync>, trim: Box<dyn Fn() -> f64 + Send + Sync>) -> Arc<Player> {
        let helper = data.join("mini1-pcm");
        let mini1_pcm = helper.is_file().then_some(helper);
        Arc::new(Player { cur: Mutex::default(), generation: AtomicU64::new(0), mini1_pcm, volume, trim })
    }

    pub fn playing(&self) -> bool {
        self.cur.lock().unwrap().is_some()
    }

    /// Открыть плеер; rate — частота PCM (моно s16le).
    pub fn start(&self, rate: usize) -> std::io::Result<()> {
        self.stop(true);
        let generation = self.generation.load(Ordering::Acquire);
        let (up, out) = if rate > 0 && rate < OUT_RATE && OUT_RATE % rate == 0 { (Some(Upsampler::new(OUT_RATE / rate)), OUT_RATE) } else { (None, rate) };
        let station2 = crate::hardware::station_model().id == "station2";
        let bypass = if self.mini1_pcm.is_none() && !station2 {
            crate::speakervol::duck_before_voice();
            crate::speakervol::duck_gain().zip(crate::speakervol::bypass_pcm())
        } else {
            None
        };
        let mut cmd = if let Some(helper) = &self.mini1_pcm {
            let mut cmd = Command::new(helper);
            cmd.env("LD_LIBRARY_PATH", "/system/vendor/quasar/libs").arg(out.to_string());
            cmd
        } else {
            let mut cmd = Command::new(if Path::new("/usr/bin/aplay").exists() { "/usr/bin/aplay" } else { "aplay" });
            // Станция 2: «default» — это softvol поверх dmix, его громкость двигает панель.
            // Отдельный «soft_volume» на части прошивок не открывается, и ответа не слышно.
            let device = if station2 { "default" } else { bypass.map_or("default", |(_, pcm)| pcm) };
            cmd.args(["-q", "-D", device, "-t", "raw", "-f", "S16_LE", "-r", &out.to_string(), "-c", "1"]);
            cmd
        };
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        unsafe {
            use std::os::unix::process::CommandExt;
            let parent_pid = std::process::id() as libc::pid_t;
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() != parent_pid {
                    libc::_exit(1);
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn()?;
        let stdin = child.stdin.take().unwrap();
        if let Some(stderr) = child.stderr.take() {
            // aplay пишет ошибки в stderr. Если его не читать, труба на 64 КБ заполняется
            // и проигрыватель замирает через несколько секунд.
            let _ = thread::Builder::new().name("aplay-err".into()).stack_size(64 * 1024).spawn(move || {
                use std::io::Read;
                let mut err = stderr;
                let mut buf = [0u8; 256];
                let mut last = Vec::<u8>::new();
                loop {
                    match err.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            last.extend_from_slice(&buf[..n]);
                            if last.len() > 400 {
                                let drop_n = last.len() - 400;
                                last.drain(..drop_n);
                            }
                        }
                    }
                }
                let text = String::from_utf8_lossy(&last);
                let text = text.trim();
                if !text.is_empty() {
                    log::info!("динамик: {text}");
                }
            });
        }
        shrink_pipe(&stdin);
        let (tx, rx) = sync_channel::<Vec<u8>>(512);
        let queued = Arc::new(AtomicUsize::new(0));
        let pump_queued = queued.clone();
        let pump = thread::Builder::new().name("aplay-pump".into()).stack_size(128 * 1024).spawn(move || pump(stdin, rx, pump_queued))?;
        let mut current = self.cur.lock().unwrap();
        if self.generation.load(Ordering::Acquire) != generation {
            drop(tx);
            interrupt(&child);
            thread::spawn(move || reap_interrupted(&mut child));
            return Err(std::io::ErrorKind::Interrupted.into());
        }
        *current = Some(Playing { child, queue: Some(tx), pump, lim: Limiter::new(rate), up, boost: 1.0, direct: false, bypass_gain: bypass.map(|(g, _)| g as f32), shaped: Vec::new(), up_buf: Vec::new(), queued, out_bps: out.max(1) * 2, in_rate: rate.max(1), lag_noted: false, skipped: 0.0 });
        Ok(())
    }

    /// Доп. усиление голоса конкретного движка (ChatGPT по подписке приходит тише).
    pub fn set_boost(&self, b: f64) {
        if let Some(p) = self.cur.lock().unwrap().as_mut() {
            p.boost = b;
        }
    }

    /// Кусок PCM; не блокирует (если aplay завис, ответ теряется, а не встаёт всё).
    /// Прямая подача PCM без PLAY_GAIN, volume/trim и лимитера (для готовых системных звуков).
    pub fn set_direct(&self, direct: bool) {
        if let Some(p) = self.cur.lock().unwrap().as_mut() {
            p.direct = direct;
        }
    }

    pub fn write(&self, pcm: &[i16]) -> Result<(), &'static str> {
        let direct = self.cur.lock().unwrap().as_ref().ok_or("плеер не запущен")?.direct;
        let base_g = if direct {
            1.0
        } else {
            (self.volume)() as f64 / 50.0 * PLAY_GAIN * (self.trim)()
        };
        let mut cur = self.cur.lock().unwrap();
        let p = cur.as_mut().ok_or("плеер не запущен")?;
        p.shaped.clear();
        p.shaped.reserve(pcm.len());
        if p.direct {
            p.shaped.extend_from_slice(pcm);
        } else {
            let mut g = base_g;
            if p.boost > 0.0 {
                g *= p.boost;
            }
            let g = g as f32;
            for &s in pcm {
                p.shaped.push(p.lim.next_f32(s as f32 * g));
            }
        }
        if let Some(bg) = p.bypass_gain {
            for s in p.shaped.iter_mut() {
                *s = (*s as f32 * bg) as i16;
            }
        }
        let src: &[i16] = if let Some(up) = p.up.as_mut() {
            up.run_into(&p.shaped, &mut p.up_buf);
            &p.up_buf
        } else {
            &p.shaped
        };
        let mut b = Vec::with_capacity(src.len() * 2);
        for &s in src {
            b.extend_from_slice(&s.to_le_bytes());
        }
        let q = p.queue.as_ref().ok_or("плеер закрыт")?;
        let len = b.len();
        q.try_send(b).map_err(|_| "плеер не успевает")?;
        p.queued.fetch_add(len, Ordering::Relaxed);
        Ok(())
    }

    /// Кусок живого голоса из разговора. Голос приходит в реальном темпе, поэтому если aplay
    /// хоть раз притормозил (загрузка процессора), отставание само уже не уйдёт и копится до
    /// конца разговора. Пока отстаём больше LIVE_LAG_MAX, выкидываем тихие куски (паузы).
    pub fn write_live(&self, pcm: &[i16]) -> Result<(), &'static str> {
        {
            let mut cur = self.cur.lock().unwrap();
            let p = cur.as_mut().ok_or("плеер не запущен")?;
            let lag = p.queued.load(Ordering::Relaxed) as f64 / p.out_bps as f64;
            if lag < LIVE_LAG_OK && p.lag_noted {
                p.lag_noted = false;
                log::info!("динамик: голос догнал, выкинуто {:.2} с пауз", p.skipped);
                p.skipped = 0.0;
            }
            if lag > LIVE_LAG_MAX && quiet_chunk(pcm) {
                if !p.lag_noted {
                    p.lag_noted = true;
                    log::info!("динамик: голос отстаёт на {lag:.2} с, сокращаю паузы");
                }
                p.skipped += pcm.len() as f64 / p.in_rate as f64;
                return Ok(());
            }
        }
        self.write(pcm)
    }

    /// Доиграть то, что уже отдано, и закрыть.
    pub fn finish(&self, timeout: Duration) {
        if let Err(e) = self.finish_checked(timeout)
            && e.kind() != std::io::ErrorKind::Interrupted
        {
            log::warn!("динамик: {e}");
        }
    }

    pub fn finish_checked(&self, timeout: Duration) -> std::io::Result<()> {
        let (mut p, generation) = {
            let mut current = self.cur.lock().unwrap();
            let Some(p) = current.take() else {
                return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "воспроизведение уже остановлено"));
            };
            (p, self.generation.load(Ordering::Acquire))
        };
        let cancelled = || self.generation.load(Ordering::Acquire) != generation;
        p.queue.take();
        let start = Instant::now();
        let pump = p.pump;
        while !cancelled() && !pump.is_finished() && start.elapsed() < timeout {
            thread::sleep(Duration::from_millis(10));
        }
        let status = wait_child(&mut p.child, timeout.saturating_sub(start.elapsed()).max(Duration::from_millis(200)), cancelled)?;
        if !status.success() {
            return Err(std::io::Error::other(format!("проигрыватель завершился ({status})")));
        }
        if !pump.is_finished() {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "очередь звука не опустела вовремя"));
        }
        pump.join().map_err(|_| std::io::Error::other("поток вывода завершился аварийно"))?
    }

    /// Незамедлительно остановить звук. Ожидание aplay идёт в фоне.
    pub fn interrupt_now(&self) {
        let playing = {
            let mut current = self.cur.lock().unwrap();
            self.generation.fetch_add(1, Ordering::AcqRel);
            current.take()
        };
        if let Some(mut p) = playing {
            p.queue.take();
            interrupt(&p.child);
            thread::spawn(move || reap_interrupted(&mut p.child));
        }
    }

    /// Оборвать сразу (now) или дать доиграть буфер ALSA.
    pub fn stop(&self, now: bool) {
        let playing = {
            let mut current = self.cur.lock().unwrap();
            if now { self.generation.fetch_add(1, Ordering::AcqRel); }
            current.take()
        };
        let Some(mut p) = playing else { return };
        p.queue.take();
        if now {
            interrupt(&p.child);
            reap_interrupted(&mut p.child);
            return;
        }
        let _ = wait_child(&mut p.child, Duration::from_secs(2), || false);
    }
}

fn pump(mut stdin: ChildStdin, rx: Receiver<Vec<u8>>, queued: Arc<AtomicUsize>) -> std::io::Result<()> {
    use std::io::Write;
    for b in rx {
        stdin.write_all(&b)?;
        queued.fetch_sub(b.len(), Ordering::Relaxed);
    }
    Ok(())
}

/// Тихий кусок (пауза между словами/фразами) — его можно выкинуть, догоняя отставание.
fn quiet_chunk(pcm: &[i16]) -> bool {
    !pcm.is_empty() && pcm.iter().all(|v| v.unsigned_abs() < 300)
}

/// Pipe к aplay по умолчанию 64 КБ (~0.7 с при 48 кГц моно): отставание в нём не видно и не
/// догоняется. Ужимаем до 16 КБ, остальное ждёт в нашей очереди, где мы его видим.
fn shrink_pipe(stdin: &ChildStdin) {
    #[cfg(target_os = "linux")]
    unsafe {
        use std::os::unix::io::AsRawFd;
        libc::fcntl(stdin.as_raw_fd(), libc::F_SETPIPE_SZ, 16 * 1024);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = stdin;
}

fn log_aplay_exit(child: &mut Child, status: std::process::ExitStatus) {
    if status.success() {
        return;
    }
    // Если процесс завершился не по нашему SIGINT, а сам с кодом ошибки — покажем stderr ALSA в журнале.
    let Some(code) = status.code() else { return };
    use std::io::Read;
    let mut err = String::new();
    if let Some(stderr) = child.stderr.as_mut() {
        let _ = stderr.take(512).read_to_string(&mut err);
    }
    let detail = err.trim().replace('\n', " | ");
    if detail.is_empty() {
        log::warn!("динамик (aplay): завершился с кодом {code}");
    } else {
        log::warn!("динамик (aplay): код {code}: {detail}");
    }
}

fn interrupt(child: &Child) {
    #[cfg(unix)]
    unsafe {
        libc::kill(child.id() as i32, libc::SIGINT);
    }
    #[cfg(not(unix))]
    let _ = child;
}

fn wait_child(child: &mut Child, timeout: Duration, cancelled: impl Fn() -> bool) -> std::io::Result<std::process::ExitStatus> {
    let t0 = Instant::now();
    loop {
        if cancelled() {
            interrupt(child);
            let _ = wait_child_after_interrupt(child);
            return Err(std::io::ErrorKind::Interrupted.into());
        }
        if let Some(status) = child.try_wait()? {
            log_aplay_exit(child, status);
            return Ok(status);
        }
        if t0.elapsed() > timeout {
            interrupt(child);
            thread::sleep(Duration::from_secs(1));
            if let Some(status) = child.try_wait()? {
                log_aplay_exit(child, status);
            } else {
                let _ = child.kill();
                let _ = child.wait();
            }
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "проигрыватель не завершился вовремя"));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Дождаться aplay после нашего же SIGINT. Его «write error: Interrupted system call» и underrun
/// в этот момент ожидаемы, поэтому в журнал их не пишем.
fn reap_interrupted(child: &mut Child) {
    for _ in 0..200 {
        if !matches!(child.try_wait(), Ok(None)) { return; }
        thread::sleep(Duration::from_millis(10));
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn wait_child_after_interrupt(child: &mut Child) -> std::io::Result<()> {
    for _ in 0..20 {
        if child.try_wait()?.is_some() { return Ok(()); }
        thread::sleep(Duration::from_millis(10));
    }
    let _ = child.kill();
    child.wait().map(|_| ())
}

/// Отправить WAV (16 кГц моно) в сокет микрофона кусками по 10 мс в реальном времени — для проверки на колонке.
#[cfg(unix)]
pub fn send_wav(sock: &std::path::Path, wav: &std::path::Path) -> std::io::Result<()> {
    let raw = std::fs::read(wav)?;
    let pcm = if raw.len() > 44 && &raw[..4] == b"RIFF" { &raw[44..] } else { &raw[..] };
    let s = std::os::unix::net::UnixDatagram::unbound()?;
    let t0 = Instant::now();
    for (i, c) in pcm.chunks(320).enumerate() {
        let due = t0 + Duration::from_millis(10 * i as u64);
        if let Some(d) = due.checked_duration_since(Instant::now()) {
            thread::sleep(d);
        }
        s.send_to(c, sock)?;
    }
    Ok(())
}

/// Причина отсутствия сигнала с микрофона на Linux-колонке по результатам диагностики.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn why_from_state(
    no_mic: bool,
    no_alice: bool,
    maps: &[String],
    model_id: &str,
    has_hifi_dsp: bool,
) -> String {
    if no_mic {
        return "отключён файлом no-mic".into();
    }
    if maps.iter().any(|m| classify_platformd_maps(m) == "deleted") {
        return "библиотека микрофона обновилась, перезагрузите колонку".into();
    }
    if maps.iter().any(|m| classify_platformd_maps(m) == "missing") {
        return "перехват микрофона ещё не загружен в систему, перезагрузите колонку".into();
    }
    if (model_id == "street" || has_hifi_dsp) && !maps.is_empty() {
        return "перехват загружен, но звук с HiFi-DSP не поступает, попробуйте перезагрузить колонку".into();
    }
    if !maps.is_empty() {
        return "перехват загружен, но звук не поступает, попробуйте перезагрузить колонку".into();
    }
    if no_alice {
        return "автономный микрофон jarvis-vqe не передаёт звук, проверьте вкладку «Логи»".into();
    }
    String::new()
}

/// Проверить содержимое /proc/<pid>/maps голосового процесса maind на наличие vqe_tap.so.
pub(crate) fn classify_platformd_maps(maps: &str) -> &'static str {
    let mut loaded = false;
    for line in maps.lines() {
        if line.contains("vqe_tap.so") {
            if line.contains("(deleted)") {
                return "deleted";
            }
            loaded = true;
        }
    }
    if loaded { "loaded" } else { "missing" }
}

#[cfg(test)]
mod tests {
    use super::{classify_platformd_maps, quiet_chunk, why_from_state};

    #[test]
    fn only_pauses_are_dropped_when_catching_up() {
        assert!(quiet_chunk(&[0, 12, -40, 299]));
        assert!(!quiet_chunk(&[0, 12, -900, 5]));
        assert!(!quiet_chunk(&[]));
    }

    #[cfg(unix)]
    #[test]
    fn preview_drain_checks_the_player_exit_even_after_accepting_all_pcm() {
        use std::{fs, os::unix::fs::PermissionsExt, time::Duration};
        let dir = std::env::temp_dir().join(format!("jarvis-pcm-{}", crate::settings::rand_hex(6)));
        fs::create_dir(&dir).unwrap();
        let helper = dir.join("mini1-pcm");
        for code in [0, 1] {
            fs::write(&helper, format!("#!/bin/sh\n[ \"$1\" = 48000 ] || exit 2\ncat >/dev/null\nexit {code}\n")).unwrap();
            fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
            let player = super::Player::new(&dir, Box::new(|| 50), Box::new(|| 1.0));
            player.start(24000).unwrap();
            player.write(&[1000; 480]).unwrap();
            let result = player.finish_checked(Duration::from_secs(2));
            if code == 0 {
                result.unwrap();
            } else {
                assert!(result.unwrap_err().to_string().contains("exit status: 1"));
            }
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn detects_vqe_tap_state_in_proc_maps() {
        assert_eq!(
            classify_platformd_maps("7f8000-7f9000 r-xp 00000000 /data/opt/jarvisd/vqe_tap.so (deleted)\n"),
            "deleted"
        );
        assert_eq!(
            classify_platformd_maps("7f8000-7f9000 r-xp 00000000 /data/opt/jarvisd/vqe_tap.so\n"),
            "loaded"
        );
        assert_eq!(
            classify_platformd_maps("7f8000-7f9000 r-xp 00000000 /system/vendor/quasar/maind\n"),
            "missing"
        );
    }

    #[test]
    fn why_from_state_reports_street_and_standard_states() {
        assert_eq!(why_from_state(true, false, &[], "street", true), "отключён файлом no-mic");
        assert_eq!(
            why_from_state(false, false, &["7f8000 /data/opt/jarvisd/vqe_tap.so (deleted)\n".into()], "mini2", false),
            "библиотека микрофона обновилась, перезагрузите колонку"
        );
        assert_eq!(
            why_from_state(false, false, &["7f8000 /data/opt/jarvisd/vqe_tap.so\n".into()], "street", false),
            "перехват загружен, но звук с HiFi-DSP не поступает, попробуйте перезагрузить колонку"
        );
        assert_eq!(
            why_from_state(false, false, &["7f8000 /system/vendor/quasar/maind\n".into()], "unknown", true),
            "перехват микрофона ещё не загружен в систему, перезагрузите колонку"
        );
        assert_eq!(
            why_from_state(false, false, &["7f8000 /data/opt/jarvisd/vqe_tap.so\n".into()], "unknown", true),
            "перехват загружен, но звук с HiFi-DSP не поступает, попробуйте перезагрузить колонку"
        );
        assert_eq!(
            why_from_state(false, false, &["7f8000 /system/vendor/quasar/maind\n".into()], "mini2", false),
            "перехват микрофона ещё не загружен в систему, перезагрузите колонку"
        );
        assert_eq!(
            why_from_state(false, false, &["7f8000 /data/opt/jarvisd/vqe_tap.so\n".into()], "lite", false),
            "перехват загружен, но звук не поступает, попробуйте перезагрузить колонку"
        );
        assert_eq!(why_from_state(false, false, &[], "lite", false), "");
        assert_eq!(
            why_from_state(false, true, &[], "midi", false),
            "автономный микрофон jarvis-vqe не передаёт звук, проверьте вкладку «Логи»"
        );
    }

    #[test]
    fn raw_mic_discards_muted_audio_and_previous_context() {
        let ring = super::RawMicBuf::new(4);
        ring.push_frame(&[1, 2], false);
        ring.push_frame(&[3, 4], true);
        assert!(ring.recent(4).is_empty());
        ring.push_frame(&[5, 6], false);
        assert_eq!(ring.recent(4), vec![5, 6]);
    }

    #[test]
    fn muted_mic_keeps_clock_and_resumes_without_resubscribing() {
        let mic = super::Mic::new("unused.sock".into(), Box::new(|| 0));
        let (_, rx) = mic.subscribe(2);
        mic.set_muted(true);
        mic.publish(vec![200, -100]);
        assert_eq!(&*rx.try_recv().unwrap(), &[0, 0]);
        mic.set_muted(false);
        mic.publish(vec![200, -100]);
        assert_eq!(&*rx.try_recv().unwrap(), &[200, -100]);
    }

    #[cfg(unix)]
    #[test]
    fn lost_socket_exits_receive_loop_and_invalid_frames_are_ignored() {
        use std::os::unix::net::UnixDatagram;
        let path = std::env::temp_dir().join(format!("yj-{}.sock", crate::settings::rand_hex(6)));
        let dest = path.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let task = std::thread::spawn(move || super::receive_pcm(&dest, |pcm| tx.send(pcm).unwrap(), || false));
        let client = UnixDatagram::unbound().unwrap();
        for _ in 0..200 {
            if path.exists() { break; }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        client.send_to(&[1, 2, 3], &path).unwrap();
        client.send_to(&[1, 0, 255, 255], &path).unwrap();
        assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap(), vec![1, -1]);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(task.join().unwrap().unwrap_err().kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn slow_subscriber_does_not_block_mic_or_record_muted_signal() {
        let mic = super::Mic::new("unused.sock".into(), Box::new(|| 0));
        let (_, _slow) = mic.subscribe(1);
        let (_, fast) = mic.subscribe(2);
        mic.publish(vec![42]);
        mic.set_muted(true);
        mic.publish(vec![123]);
        assert_eq!(&*fast.try_recv().unwrap(), &[42]);
        assert_eq!(&*fast.try_recv().unwrap(), &[0]);
        assert_eq!(mic.stats(), "muted=true frames=2 nonzero=1 subscriber_drops=1");
    }

    #[test]
    fn station2_vqe_tail_survives_packet_boundaries() {
        let signal: Vec<i16> = (0..5 * 512).collect();
        let now = std::time::Instant::now();
        let mut packets = super::MicPackets::default();
        let mut output = Vec::new();
        for block in signal.chunks(512) {
            for packet in block.chunks(160) {
                packets.push(packet.to_vec(), now, |frame| {
                    assert_eq!(frame.len(), 160);
                    output.extend(frame);
                });
            }
        }
        assert_eq!(output, signal);
        assert!(packets.tail.is_empty());
        assert!(!packets.stale(now + std::time::Duration::from_millis(32)));
        assert!(packets.stale(now + std::time::Duration::from_millis(200)));
    }

    #[test]
    fn far_field_adds_gain_in_quiet_rooms_and_limits_it_in_noise() {
        for (noise, manual, min_peak, max_peak) in [(5, 0, 750, 795), (5, 6, 190, 200), (32, 0, 140, 155)] {
            let mut far = super::FarField::default();
            for _ in 0..120 {
                let mut room = [noise; 160];
                far.process(&mut room, manual);
                assert_eq!(room, [noise; 160]);
            }
            let mut syllable = vec![100; 3200];
            far.process(&mut syllable, manual);
            let peak = *syllable.iter().max().unwrap();
            assert!((min_peak..=max_peak).contains(&peak), "{noise} {manual} {peak}");
        }
    }

    #[test]
    fn far_field_lifts_quiet_syllables_but_not_steady_room_noise_or_peaks() {
        let mut far = super::FarField::default();
        for _ in 0..100 {
            let mut noise = [12i16; 160];
            far.process(&mut noise, 0);
            assert_eq!(noise, [12; 160]);
        }
        let mut spike = [12i16; 160];
        spike[23] = i16::MIN;
        let original = spike;
        far.process(&mut spike, 0);
        assert_eq!(spike, original);
        let mut weak: Vec<i16> = (0..3200).map(|i| {
            (55.0 * (i as f32 * std::f32::consts::TAU * 180.0 / 16000.0).sin()) as i16
        }).collect();
        let mut detector = crate::engine::InputActivity::with_background(12.0);
        assert!(!detector.observe(&weak, false, 0));
        far.process(&mut weak, 0);
        assert!(detector.observe(&weak[1600..], false, 0));
        let peak = weak.iter().map(|x| x.unsigned_abs()).max().unwrap();
        assert!((190..=220).contains(&peak));
        let mut loud = [16000i16; 160];
        far.process(&mut loud, 0);
        assert_eq!(loud, [16000; 160]);
        let mut manual = [100i16; 160];
        far.process(&mut manual, 12);
        assert_eq!(manual, [100; 160]);
    }

    #[test]
    fn button_rebind_is_one_shot_and_cancelled_by_frames_or_software_mute() {
        let mic = super::Mic::new("unused.sock".into(), Box::new(|| 0));
        assert!(!mic.take_rebind(u64::MAX));
        mic.check_after_button();
        mic.check_after_button();
        assert!(!mic.take_rebind(1));
        assert!(mic.take_rebind(u64::MAX));
        assert!(!mic.take_rebind(u64::MAX));
        mic.check_after_button();
        mic.publish(vec![0; 160]);
        assert!(!mic.take_rebind(u64::MAX));
        mic.set_muted(true);
        mic.check_after_button();
        assert!(!mic.take_rebind(u64::MAX));
        assert!(mic.is_muted());
    }

    #[cfg(unix)]
    #[test]
    fn station2_receiver_recovers_without_replacing_subscribers() {
        use std::{os::unix::net::UnixDatagram, time::Duration};
        let path = std::env::temp_dir().join(format!("yj-{}.sock", crate::settings::rand_hex(6)));
        let mic = super::Mic::new(path.clone(), Box::new(|| 0));
        let (_, rx) = mic.subscribe(4);
        let receiver = mic.clone();
        let (tx, rebound) = std::sync::mpsc::channel();
        let task = std::thread::spawn(move || {
            let path = &receiver.path;
            super::receive_pcm(path, |pcm| receiver.publish(pcm), || receiver.take_rebind(super::now_ms())).unwrap();
            std::fs::remove_file(path).unwrap();
            tx.send(()).unwrap();
            super::receive_pcm(path, |pcm| receiver.publish(pcm), || false)
        });
        let client = UnixDatagram::unbound().unwrap();
        for sample in [11u8, 22] {
            for _ in 0..200 {
                if client.send_to(&[sample, 0], &path).is_ok() { break; }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(&*rx.recv_timeout(Duration::from_secs(2)).unwrap(), &[sample as i16]);
            if sample == 11 {
                mic.check_after_button();
                rebound.recv_timeout(Duration::from_secs(6)).unwrap();
            }
        }
        std::fs::remove_file(path).unwrap();
        assert_eq!(task.join().unwrap().unwrap_err().kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn mic_online_tracks_published_frames() {
        let mic = super::Mic::new(std::path::PathBuf::from("unused.sock"), Box::new(|| 0));
        mic.publish(Vec::new());
        assert!(!mic.online());
        mic.publish(vec![0; 160]);
        assert!(mic.online());
    }
}

/// Оба микрофонных канала используют PCM16 LE. После удаления файла сокета
/// recv без таймаута навсегда остаётся на старом сокете, даже если VQE снова работает.
#[cfg(unix)]
fn receive_pcm(
    path: &Path,
    mut publish: impl FnMut(Vec<i16>),
    mut rebind: impl FnMut() -> bool,
) -> std::io::Result<()> {
    use std::io::ErrorKind;
    use std::os::unix::{fs::{FileTypeExt, MetadataExt, PermissionsExt}, net::UnixDatagram};
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if let Ok(meta) = path.symlink_metadata() {
        if !meta.file_type().is_socket() {
            return Err(std::io::Error::new(ErrorKind::AlreadyExists, "путь микрофона занят"));
        }
        std::fs::remove_file(path)?;
    }
    let sock = UnixDatagram::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666))?;
    let bound = path.symlink_metadata()?;
    sock.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut buf = [0u8; 4097];
    loop {
        match sock.recv(&mut buf) {
            Ok(n) if n > 0 && n % 2 == 0 => {
                let pcm = buf[..n].chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect();
                publish(pcm);
            }
            Ok(_) => continue,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                // Файл могли удалить и создать заново между двумя recv.
                let current = path.symlink_metadata()?;
                if (current.dev(), current.ino()) != (bound.dev(), bound.ino()) {
                    return Err(std::io::Error::new(ErrorKind::NotFound, "заменён сокет микрофона"));
                }
                if rebind() {
                    return Ok(());
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// Кольцевой буфер сырого микрофона (ch0 из raw_mic.sock) для контрактивации.
pub struct RawMicBuf {
    samples: Mutex<VecDeque<i16>>,
    cap: usize,
}

impl RawMicBuf {
    pub fn new(cap: usize) -> Arc<Self> {
        Arc::new(Self {
            samples: Mutex::new(VecDeque::with_capacity(cap)),
            cap,
        })
    }

    fn push_frame(&self, pcm: &[i16], muted: bool) {
        let mut g = self.samples.lock().unwrap();
        if muted {
            g.clear();
            return;
        }
        for &s in pcm {
            if g.len() >= self.cap {
                g.pop_front();
            }
            g.push_back(s);
        }
    }

    pub fn clear(&self) {
        self.samples.lock().unwrap().clear();
    }

    pub fn recent(&self, n: usize) -> Vec<i16> {
        let g = self.samples.lock().unwrap();
        let skip = g.len().saturating_sub(n);
        g.iter().skip(skip).copied().collect()
    }
}

pub fn spawn_raw_mic(path: PathBuf, mic: Arc<Mic>) -> Arc<RawMicBuf> {
    let ring = RawMicBuf::new(16000 * 3);
    #[cfg(unix)]
    {
        let r = ring.clone();
        thread::Builder::new()
            .name("raw-mic".into())
            .spawn(move || {
                loop {
                    if let Err(err) = receive_pcm(&path, |pcm| r.push_frame(&pcm, mic.is_muted()), || false) {
                        log::warn!("сырой микрофон: {err} — повтор через 3 с");
                    }
                    thread::sleep(Duration::from_secs(3));
                }
            })
            .ok();
    }
    #[cfg(not(unix))]
    let _ = (path, mic);
    ring
}
