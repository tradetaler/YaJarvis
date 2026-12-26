//! Слово «Джарвис» на признаках openWakeWord. Звук → мел-спектр (32 полосы, 10 мс) → сеть speech
//! embedding от Google (Apache 2.0, веса из openWakeWord) → «отпечаток» из 96 чисел каждые 80 мс → наша
//! маленькая сеть по 16 отпечаткам подряд → вероятность «Джарвис».
//!
//! Сеть отпечатков считается потоково: свёртки по времени без отступов, шаг по времени ровно 8 кадров,
//! поэтому каждые 80 мс досчитываются только новые строки каждого слоя.

use crate::{Bin, Wake, WakeGuard, dot, gemm2, gemm4, gemv, kws::Kws};

const STEP: usize = 1280; // 80 мс
const CTX: usize = 480;
const NFFT: usize = 512;
const HOP: usize = 160;
const MELS: usize = 32;
const BINS: usize = NFFT / 2 + 1;
const DROP: usize = 4; // окна сети начинаются с кадра 4 (как у openWakeWord при шаге 8)

/// После каких свёрток (1-based) пулинг (время×мелы).
fn pool_after(i: usize) -> Option<(usize, usize)> {
    match i {
        3 | 11 | 19 => Some((2, 2)),
        7 | 15 => Some((1, 2)),
        _ => None,
    }
}

#[derive(Clone)]
struct Conv {
    co: usize,
    ci: usize,
    kh: usize,
    kw: usize,
    w: Vec<f32>, // [kh][kw][ci][co]
    b: Vec<f32>,
    win: usize,
    wout: usize,
    row_len: usize,
    rows: Vec<f32>, // последние kh строк входа подряд, кольцевой буфер без аллокаций
    filled: usize,
    head: usize,
    out: Vec<f32>,
    act: bool,
}

impl Conv {
    fn reset(&mut self) {
        self.filled = 0;
        self.head = 0;
    }

    fn push_row(&mut self, row: &[f32]) {
        debug_assert_eq!(row.len(), self.row_len);
        let slot = if self.filled < self.kh {
            let slot = self.filled;
            self.filled += 1;
            slot
        } else {
            let slot = self.head;
            self.head = (self.head + 1) % self.kh;
            slot
        };
        let dst = &mut self.rows[slot * self.row_len..(slot + 1) * self.row_len];
        dst.copy_from_slice(row);
    }

    fn forward(&mut self) {
        let (co, ci, kw) = (self.co, self.ci, self.kw);
        let pad = kw / 2;
        let span = kw * ci;
        for x in 0..self.wout {
            self.out[x * co..(x + 1) * co].copy_from_slice(&self.b);
        }
        let mut x = 0usize;
        while x < self.wout {
            if x >= pad && x + 3 + kw <= self.win + pad && x + 4 <= self.wout {
                let start = x - pad;
                let dst = &mut self.out[x * co..];
                for dh in 0..self.kh {
                    let row_idx = (self.head + dh) % self.kh;
                    let off = row_idx * self.row_len + start * ci;
                    let src = &self.rows[off..off + 3 * ci + span];
                    let w = &self.w[dh * span * co..];
                    gemm4(dst, co, src, ci, w, span, co, co);
                }
                x += 4;
            } else if x >= pad && x + 1 + kw <= self.win + pad && x + 2 <= self.wout {
                let start = x - pad;
                let dst = &mut self.out[x * co..];
                for dh in 0..self.kh {
                    let row_idx = (self.head + dh) % self.kh;
                    let off = row_idx * self.row_len + start * ci;
                    let src = &self.rows[off..off + ci + span];
                    let w = &self.w[dh * span * co..];
                    gemm2(dst, co, src, ci, w, span, co, co);
                }
                x += 2;
            } else {
                let lo = x as isize - pad as isize;
                let skip = if lo < 0 { (-lo) as usize } else { 0 };
                let hi = ((lo + kw as isize) as usize).min(self.win);
                let start = (lo + skip as isize) as usize;
                let n = (hi - start) * ci;
                let dst = &mut self.out[x * co..(x + 1) * co];
                for dh in 0..self.kh {
                    let row_idx = (self.head + dh) % self.kh;
                    let off = row_idx * self.row_len + start * ci;
                    let src = &self.rows[off..off + n];
                    let w = &self.w[(dh * span + skip * ci) * co..];
                    gemv(dst, src, w, co);
                }
                x += 1;
            }
        }
        if self.act {
            for v in &mut self.out {
                if *v < 0.0 {
                    *v = (*v * 0.2).max(-0.4);
                }
            }
        }
    }
}

#[derive(Clone)]
struct Pool {
    ph: usize,
    pw: usize,
    win: usize,
    c: usize,
    has_pending: bool,
    pending: Vec<f32>,
    out: Vec<f32>,
}

impl Pool {
    fn reset(&mut self) {
        self.has_pending = false;
    }

    fn forward(&mut self, row: &[f32]) -> bool {
        if self.ph == 2 && !self.has_pending {
            self.pending.copy_from_slice(row);
            self.has_pending = true;
            return false;
        }
        let wout = self.win / self.pw;
        let has_pending = self.has_pending;
        for x in 0..wout {
            for ch in 0..self.c {
                let mut m = f32::NEG_INFINITY;
                for dw in 0..self.pw {
                    let i = (x * self.pw + dw) * self.c + ch;
                    m = m.max(row[i]);
                    if has_pending {
                        m = m.max(self.pending[i]);
                    }
                }
                self.out[x * self.c + ch] = m;
            }
        }
        self.has_pending = false;
        true
    }
}

// Второе окно сдвинуто на 40 мс. Первые 19 свёрток и спектр общие.
// У последнего пулинга с шагом 2 пропускаем одну строку только на старте.
struct HalfStep {
    pool: Pool,
    last: Conv,
    started: bool,
    ring: Vec<Vec<f32>>,
    score: f32,
}

impl HalfStep {
    fn push(&mut self, row: &[f32], seq: usize) {
        if !self.started {
            self.started = true;
            return;
        }
        if self.pool.forward(row) {
            self.last.push_row(&self.pool.out);
            if self.last.filled == self.last.kh {
                self.last.forward();
                push_embedding(&mut self.ring, seq, &self.last.out);
            }
        }
    }

    fn reset(&mut self) {
        self.started = false;
        self.pool.reset();
        self.last.reset();
        self.ring.clear();
        self.score = 0.0;
    }
}

fn push_embedding(ring: &mut Vec<Vec<f32>>, seq: usize, embedding: &[f32]) {
    if ring.len() < seq {
        ring.push(embedding.to_vec());
    } else {
        ring.rotate_left(1);
        ring.last_mut().unwrap().copy_from_slice(embedding);
    }
}

// Второй классификатор получает те же 10 мс звука. Усиление действует
// только на его вход. openWakeWord нередко достигает максимума
// на 1,1 с позже KWS. Храним 1,28 с оценок без копии записи.
const CONFIRMATION_FRAMES: usize = 128;

struct Confirmation {
    kws: Kws,
    envelope: f32,
    quiet_frames: usize,
    scores: [f32; CONFIRMATION_FRAMES],
    cursor: usize,
}

impl Confirmation {
    fn reset(&mut self) {
        self.kws.reset();
        self.scores.fill(0.0);
        self.envelope = 0.0;
        self.quiet_frames = 0;
        self.cursor = 0;
    }

    // Кадр мел-спектра — 10 мс. Дополнительное подавление шума
    // для слабого оклика разрешаем после секунды без фоновой речи.
    // Громкий слог или разговор снимает допуск до следующей паузы.
    fn filter_frame(&mut self, guard: WakeGuard) -> bool {
        const QUIET_FRAMES: usize = 100;
        match guard {
            WakeGuard::Quiet => {
                self.quiet_frames = (self.quiet_frames + 1).min(QUIET_FRAMES);
                false
            }
            WakeGuard::Distant if self.envelope < 1600.0 => self.quiet_frames == QUIET_FRAMES,
            _ => {
                self.quiet_frames = 0;
                guard == WakeGuard::Background
            }
        }
    }

    fn observe(&mut self, pcm: &[i16]) {
        let peak = pcm.iter().map(|x| x.unsigned_abs()).max().unwrap_or(0) as f32;
        self.envelope = (self.envelope * 0.97).max(peak).max(180.0);
        let gain = (12000.0 / self.envelope).clamp(1.0, 8.0);
        let mut scaled = [0; HOP];
        for (dst, &x) in scaled.iter_mut().zip(pcm) {
            *dst = (x as f32 * gain) as i16;
        }
        self.kws.feed(&scaled[..pcm.len()]);
        self.scores[self.cursor] = self.kws.last_prob();
        self.cursor = (self.cursor + 1) % self.scores.len();
    }

    // Короткое совпадение обеих сетей. При слабой основной оценке
    // единичного всплеска и сохранённого пика от прежнего слова мало.
    fn sustained_recent(&self) -> bool {
        let mut run = 0;
        for &score in self.scores[self.cursor..].iter().chain(&self.scores[..self.cursor]).rev().take(16) {
            if score >= 0.70 {
                run += 1;
                if run == 4 { return true; }
            } else {
                run = 0;
            }
        }
        false
    }

    // KWS обычно совпадает с основным пиком или опережает его примерно на секунду.
    fn background_scores(&self) -> (f32, f32) {
        // Кольцо начинается с самого старого значения. Шаг 10 мс.
        let mut recent = 0.0_f32;
        let mut early = 0.0_f32;
        for (i, &p) in self.scores[self.cursor..].iter().chain(&self.scores[..self.cursor]).enumerate() {
            match CONFIRMATION_FRAMES - i {
                1..=40 => recent = recent.max(p),
                80.. => early = early.max(p),
                _ => {}
            }
        }
        (recent, early)
    }

    fn score(&self) -> f32 {
        self.scores.iter().copied().fold(0.0, f32::max)
    }
}

#[derive(Clone, Copy)]
struct Scores {
    main: f32,
    shifted: f32,
}

impl Scores {
    fn peak(self) -> f32 { self.main.max(self.shifted) }
    fn floor(self) -> f32 { self.main.min(self.shifted) }
    fn supported_peak(self) -> f32 {
        if self.floor() >= 0.12 { self.peak() } else { 0.0 }
    }
}

// Средняя мощность в каждой мел-полосе за ~1,25 с. На фоне речи и при тихом
// дальнем обращении приглушаем устойчивые полосы, сохраняя краткие изменения спектра.
// Только для штатного openWakeWord. KWS и звук для диалога не меняются.
#[derive(Default)]
struct BackgroundSpectrum([f64; MELS]);

impl BackgroundSpectrum {
    fn filter(&mut self, band: usize, power: f64, mode: WakeGuard) -> f64 {
        let mean = &mut self.0[band];
        *mean += (power - *mean) * 0.008;
        // Во время тихого оклика глубокое подавление съедает согласные.
        // Оставляем не менее 70% мощности каждой полосы.
        let min_gain = match mode {
            WakeGuard::Background => 0.015,
            WakeGuard::Distant => 0.70,
            _ => return power,
        };
        if power == 0.0 { return 0.0; }
        let gain = power / (power + 1.5 * *mean);
        power * gain.max(min_gain)
    }
}

pub struct Oww {
    spectrum: BackgroundSpectrum,
    confirmation: Option<Box<Confirmation>>,
    window: Vec<f32>,
    mel_sparse: Vec<(usize, Vec<f32>)>, // разрежённые полосы мел-фильтра [m] -> (start_bin, weights)
    floor: f64,
    convs: Vec<Conv>,
    half: HalfStep,
    pools: Vec<Option<Pool>>, // pools[i] — после свёртки i (0-based)
    seq: usize,
    emb: usize,
    h: usize,
    w1: Vec<f32>,
    b1: Vec<f32>,
    w2: Vec<f32>,
    b2: Vec<f32>,
    w3: Vec<f32>,
    b3: f32,
    thresholds: [f32; 10],
    guard: crate::WakeGuard,
    sensitivity: Box<dyn Fn() -> i64 + Send>,
    buf: Vec<f32>,
    dropped: usize,
    pub ring: Vec<Vec<f32>>,
    cooldown: u32,
    pub last_prob: f32,
    candidate: Option<(f32, f32, f32)>,
    pub last_wake_prob: f32,
    fft: crate::Rfft,
    frame_buf: Vec<f32>,
    power: Vec<f32>,
    mel_buf: Vec<f32>,
    h1: Vec<f32>,
}

impl Oww {
    /// Только для штатного слова «Джарвис». У обученных слов другой классификатор.
    pub fn enable_confirmation(&mut self, kws: Kws) {
        self.confirmation = Some(Box::new(Confirmation {
            kws, envelope: 0.0, quiet_frames: 0, cursor: 0,
            scores: [0.0; CONFIRMATION_FRAMES],
        }));
    }

    /// feat: oww.bin (мел и сеть отпечатков), head: wake_oww.bin (наша сеть «Джарвис»).
    pub fn load(feat: &[u8], head: &[u8], sensitivity: Box<dyn Fn() -> i64 + Send>) -> Result<Oww, String> {
        let feat_compact = match feat.get(..4) {
            Some(b"OWW1") => false,
            Some(b"OWW2") => true,
            _ => return Err("не те файлы модели openWakeWord".into()),
        };
        let head_compact = match head.get(..4) {
            Some(b"OWWH") => false,
            Some(b"OWH2") => true,
            _ => return Err("не те файлы модели openWakeWord".into()),
        };
        if feat.len() < 8 || head.len() < 16 {
            return Err("не те файлы модели openWakeWord".into());
        }
        let mut r = Bin::new(&feat[4..]);
        let floor = r.f32s(1)[0] as f64;
        let window = r.f32s(NFFT);
        let melmat = r.f32s(BINS * MELS);
        let mel_sparse = (0..MELS)
            .map(|m| {
                let mut first = BINS;
                let mut last = 0;
                for b in 0..BINS {
                    if melmat[b * MELS + m] != 0.0 {
                        first = first.min(b);
                        last = b + 1;
                    }
                }
                if first >= last {
                    (0, Vec::new())
                } else {
                    let w: Vec<f32> = (first..last).map(|b| melmat[b * MELS + m]).collect();
                    (first, w)
                }
            })
            .collect();
        let n = r.u32();
        let mut width = MELS;
        let mut convs = vec![];
        let mut pools = vec![];
        for i in 1..=n {
            if r.err {
                break;
            }
            let (co, ci, kh, kw) = (r.u32(), r.u32(), r.u32(), r.u32());
            let Some(nw) = co
                .checked_mul(ci)
                .and_then(|v| v.checked_mul(kh))
                .and_then(|v| v.checked_mul(kw))
            else {
                r.err = true;
                break;
            };
            let raw = if feat_compact {
                r.i16s_scaled(co, ci * kh * kw)
            } else {
                r.f32s(nw) // [co][ci][kh][kw]
            };
            let b = r.f32s(co);
            if r.err || raw.len() != nw || b.len() != co {
                r.err = true;
                break;
            }
            let mut w = vec![0f32; nw];
            for o in 0..co {
                for c in 0..ci {
                    for dh in 0..kh {
                        for dw in 0..kw {
                            w[((dh * kw + dw) * ci + c) * co + o] = raw[((o * ci + c) * kh + dh) * kw + dw];
                        }
                    }
                }
            }
            let row_len = width * ci;
            convs.push(Conv {
                co,
                ci,
                kh,
                kw,
                w,
                b,
                win: width,
                wout: width,
                row_len,
                rows: vec![0.0; kh * row_len],
                filled: 0,
                head: 0,
                out: vec![0.0; width * co],
                act: true,
            });
            match pool_after(i) {
                Some((ph, pw)) => {
                    pools.push(Some(Pool {
                        ph,
                        pw,
                        win: width,
                        c: co,
                        has_pending: false,
                        pending: if ph == 2 { vec![0.0; width * co] } else { Vec::new() },
                        out: vec![0.0; (width / pw) * co],
                    }));
                    width /= pw;
                }
                None => pools.push(None),
            }
        }
        if r.err || (feat_compact && r.rest() != 0) || convs.len() != 20 || width != 1 {
            return Err("модель признаков повреждена".into());
        }
        convs.last_mut().unwrap().act = false;

        let mut hr = Bin::new(&head[4..]);
        let (seq, emb, h) = (hr.u32(), hr.u32(), hr.u32());
        let expected_head_len = if head_compact {
            16 + 4 * (10 + 5 * h + 1) + 2 * (h * seq * emb + h * h)
        } else {
            16 + 4 * (10 + h * seq * emb + h * h + 3 * h + 1)
        };
        if !(1..=40).contains(&seq) || emb != 96 || !(1..=256).contains(&h)
            || head.len() != expected_head_len
        {
            return Err("Неверные размеры классификатора openWakeWord".into());
        }
        let th = hr.f32s(10);
        let w1 = if head_compact { hr.i16s_scaled(h, seq * emb) } else { hr.f32s(h * seq * emb) };
        let b1 = hr.f32s(h);
        let w2 = if head_compact { hr.i16s_scaled(h, h) } else { hr.f32s(h * h) };
        let b2 = hr.f32s(h);
        let w3 = hr.f32s(h);
        let b3 = hr.f32s(1)[0];
        if hr.err || !b3.is_finite() || th.iter().any(|p| !(0.0..=1.0).contains(p))
            || w1.len() != h * seq * emb || w2.len() != h * h
            || w1.iter().chain(&w2).chain(&w3).chain(&b1).chain(&b2).any(|v| !v.is_finite()) {

            return Err("модель «Джарвис» повреждена".into());
        }
        let mut thresholds = [0f32; 10];
        thresholds.copy_from_slice(&th);
        let frames_per_step = STEP / HOP;
        Ok(Oww {
            window,
            mel_sparse,
            floor,
            half: HalfStep {
                pool: pools[18].as_ref().unwrap().clone(),
                last: convs[19].clone(),
                started: false,
                ring: Vec::with_capacity(seq),
                score: 0.0,
            },
            convs,
            pools,
            seq,
            emb,
            h,
            w1,
            b1,
            w2,
            b2,
            w3,
            b3,
            thresholds,
            guard: crate::WakeGuard::Off,
            confirmation: None,
            sensitivity,
            buf: vec![0.0; CTX],
            dropped: 0,
            ring: Vec::with_capacity(seq),
            cooldown: 0,
            last_prob: 0.0,
            candidate: None,
            last_wake_prob: 0.0,
            fft: crate::Rfft::new(NFFT),
            frame_buf: vec![0.0; NFFT],
            power: vec![0.0; BINS],
            spectrum: BackgroundSpectrum::default(),
            mel_buf: vec![0.0; frames_per_step * MELS],
            h1: vec![0.0; h],
        })
    }

    fn stream(&mut self, pcm: &[i16], mut emit: impl FnMut(&mut Self, usize)) {
        for (index, &sample) in pcm.iter().enumerate() {
            self.buf.push(sample as f32);
            if self.buf.len() != CTX + STEP { continue; }
            let n = self.mel();
            for t in 0..n {
                if self.dropped < DROP {
                    self.dropped += 1;
                } else if self.push_mel(t) {
                    emit(self, index + 1);
                }
            }
            self.buf.copy_within(STEP.., 0);
            self.buf.truncate(CTX);
        }
    }

    /// Feature extraction for enrollment. Each recording starts with independent DSP state.
    pub fn embeddings(&mut self, pcm: &[i16]) -> Vec<(usize, Vec<f32>)> {
        self.buf.resize(CTX, 0.0);
        self.buf.fill(0.0);
        self.dropped = 0;
        for convolution in &mut self.convs { convolution.reset(); }
        for pool in self.pools.iter_mut().flatten() { pool.reset(); }
        self.ring.clear();
        self.spectrum = BackgroundSpectrum::default();
        self.half.reset();
        self.cooldown = 0;
        self.candidate = None;
        self.last_prob = 0.0;
        let mut features = Vec::with_capacity(pcm.len() / STEP);
        self.stream(pcm, |me, end| {
            features.push((end, me.convs.last().unwrap().out.clone()));
        });
        features
    }

    fn mel(&mut self) -> usize {
        let n = (self.buf.len() - NFFT) / HOP + 1;
        if self.mel_buf.len() < n * MELS {
            self.mel_buf.resize(n * MELS, 0.0);
        }
        let mut top = f64::NEG_INFINITY;
        for t in 0..n {
            let filter = if self.confirmation.as_mut().is_some_and(|c| c.filter_frame(self.guard)) {
                self.guard
            } else {
                WakeGuard::Off
            };
            let src = &self.buf[t * HOP..t * HOP + NFFT];
            for (dst, (&x, &w)) in self.frame_buf.iter_mut().zip(src.iter().zip(&self.window)) {
                *dst = x * w;
            }
            self.fft.power(&self.frame_buf, &mut self.power);
            let row = &mut self.mel_buf[t * MELS..(t + 1) * MELS];
            for (band, (cell, (start, weights))) in row.iter_mut().zip(&self.mel_sparse).enumerate() {
                let mut acc = 0f64;
                let p = &self.power[*start..*start + weights.len()];
                for (&pwr, &w) in p.iter().zip(weights) {
                    acc += pwr as f64 * w as f64;
                }
                if self.confirmation.is_some() && self.guard != WakeGuard::Off {
                    acc = self.spectrum.filter(band, acc, filter);
                }
                let db = 10.0 * acc.max(self.floor).log10();
                *cell = db as f32;
                top = top.max(db);
            }
        }
        let norm_floor = top - 80.0;
        for v in &mut self.mel_buf[..n * MELS] {
            *v = ((*v as f64).max(norm_floor) / 10.0 + 2.0) as f32;
        }
        n
    }

    /// Новая строка на вход сети; при возврате true отпечаток (96 чисел) лежит в последнем слое `convs`.
    fn push_mel(&mut self, t: usize) -> bool {
        let row = &self.mel_buf[t * MELS..(t + 1) * MELS];
        self.convs[0].push_row(row);
        let len = self.convs.len();
        for i in 0..len {
            if i + 1 < len {
                let (left, right) = self.convs.split_at_mut(i + 1);
                let c = &mut left[i];
                if c.filled < c.kh {
                    return false;
                }
                c.forward();
                if i == 18 {
                    self.half.push(&c.out, self.seq);
                }
                let next_row: &[f32] = if let Some(p) = self.pools[i].as_mut() {
                    if !p.forward(&c.out) {
                        return false;
                    }
                    &p.out
                } else {
                    &c.out
                };
                right[0].push_row(next_row);
            } else {
                let c = &mut self.convs[i];
                if c.filled < c.kh {
                    return false;
                }
                c.forward();
            }
        }
        true
    }

    /// Новый отпечаток в `convs.last().unwrap().out`: по последним seq считаем вероятность «Джарвис».
    fn head_current(&mut self) -> bool {
        push_embedding(&mut self.ring, self.seq, &self.convs.last().unwrap().out);
        if self.ring.len() < self.seq {
            return false;
        }
        let p = self.score(false);
        let previous = self.half.score;
        self.half.score = if self.use_shifted_window() && self.half.ring.len() == self.seq {
            self.score(true)
        } else {
            0.0
        };
        self.detect_pair(p, previous)
    }

    fn score(&mut self, shifted: bool) -> f32 {
        let ring = if shifted { &self.half.ring } else { &self.ring };
        let inp = self.emb * self.seq;
        for (j, out) in self.h1.iter_mut().enumerate() {
            let mut acc = self.b1[j];
            let wj = &self.w1[j * inp..(j + 1) * inp];
            for (t, v) in ring.iter().enumerate() {
                acc += dot(v, &wj[t * self.emb..(t + 1) * self.emb]);
            }
            *out = acc.max(0.0);
        }
        let mut acc = self.b3;
        for j in 0..self.h {
            let a = (self.b2[j] + dot(&self.h1, &self.w2[j * self.h..(j + 1) * self.h])).max(0.0);
            acc += a * self.w3[j];
        }
        (1.0 / (1.0 + (-(acc as f64)).exp())) as f32
    }

    #[cfg(test)]
    fn detect(&mut self, p: f32) -> bool {
        self.detect_pair(p, 0.0)
    }

    fn use_shifted_window(&self) -> bool {
        self.guard == WakeGuard::Distant
            || (self.guard != WakeGuard::Off && self.confirmation.is_some())
    }

    // Два среза через 40 мс. Проверяем и предыдущую пару, поскольку
    // KWS может закончить слово на один шаг позже основной сети.
    fn joint_match(&self, now: Scores, prev: Scores, threshold: f32, kws: f32) -> Option<f32> {
        if self.confirmation.is_none() || !self.use_shifted_window() {
            return None;
        }
        if self.guard == WakeGuard::Background {
            // Сохраняем строгий порог при чувствительности 1–5. На фоне
            // нужны оба среза и отдельное подтверждение KWS. Для позднего
            // пика учитываем отдельный интервал опережения KWS.
            if threshold > self.thresholds[4] {
                return None;
            }
            let confirmation = self.confirmation.as_ref()?;
            let (recent, early) = confirmation.background_scores();
            // При наложении голосов оба среза могут быть слабыми.
            // Нужны четыре оценки KWS подряд за последние 160 мс.
            if recent >= 0.70 && now.peak() >= 0.04 && now.floor() >= 0.012
                && confirmation.sustained_recent()
            {
                return Some(recent);
            }
            // При сильном перекрытии KWS лучше выделяет слово. Нужен
            // также сигнал от обоих срезов основной сети, даже если он слаб.
            if recent.max(early) >= 0.85 {
                let agrees = |s: Scores| s.peak() >= 0.12 && s.floor() >= 0.06;
                // Для прошлой пары нужен след слова и в текущей.
                // Иначе пик KWS может уже относиться к другой фразе.
                if agrees(now) || (agrees(prev) && now.peak() >= 0.02) {
                    return Some(recent.max(early));
                }
            }
            let peak = now.supported_peak().max(prev.supported_peak());
            if (peak >= 0.70 && recent >= 0.40)
                || (peak >= 0.55 && early >= 0.50)
                || (peak >= 0.30 && recent >= 0.55 && now.floor().min(prev.floor()) >= 0.12)
            {
                return Some(peak);
            }
            return None;
        }
        // Четыре подряд уверенных среза за 120 мс достаточны даже при
        // слабой оценке KWS. Одиночный выброс этого условия не выполнит.
        if now.floor().min(prev.floor()) >= threshold.max(0.96)
            && now.peak() >= threshold.max(0.995)
        {
            return Some(now.peak());
        }
        let mut peak = now.supported_peak();
        // Когда первый пик уже прошёл, нужна более уверенная вторая модель.
        if kws >= 0.75 {
            peak = peak.max(prev.supported_peak());
        }
        if kws >= 0.55 && peak >= threshold {
            return Some(peak);
        }
        // Только со штатной чувствительности 6. На уровнях 1–5
        // сохраняем повышенные требования к основной модели.
        if threshold <= self.thresholds[5] {
            if (kws >= 0.65 && peak >= 0.15) || (kws >= 0.55 && peak >= 0.50) {
                return Some(peak.max(kws));
            }
            if kws >= 0.50 && now.peak() >= 0.85 && now.floor() >= 0.50 {
                return Some(now.peak());
            }
        }
        None
    }

    fn detect_pair(&mut self, p: f32, previous_half: f32) -> bool {
        let prev = Scores { main: self.last_prob, shifted: previous_half };
        self.last_prob = p;
        if self.cooldown > 0 {
            self.cooldown -= 1;
            return false;
        }
        let index = self.guard.index((self.sensitivity)());
        let mut threshold = self.thresholds[index];
        if self.guard == WakeGuard::Distant && index < 5 {
            threshold -= (threshold - self.thresholds[index + 1]).max(0.0) / 3.0;
        }
        let now = Scores { main: p, shifted: self.half.score };
        let kws = self.confirmation.as_ref().map_or(0.0, |c| c.score());
        let hit = self.joint_match(now, prev, threshold, kws).or_else(|| {
            let required = match self.guard {
                WakeGuard::Off => 0.0,
                WakeGuard::Background => 0.60,
                WakeGuard::Quiet | WakeGuard::Distant => 0.55,
            };
            if self.confirmation.is_some() && kws < required {
                return None;
            }
            self.primary_match(now, prev, threshold)
        });
        if let Some(probability) = hit {
            self.candidate = None;
            self.last_wake_prob = probability;
            self.cooldown = 21;
            return true;
        }
        self.candidate = (p >= threshold).then_some((prev.main, p, threshold));
        false
    }

    // Обычный путь openWakeWord, включая автономную работу без KWS.
    fn primary_match(&self, now: Scores, prev: Scores, threshold: f32) -> Option<f32> {
        if self.guard == WakeGuard::Distant {
            if now.main >= threshold.max(0.90) && prev.main >= threshold * 0.8 {
                return Some(now.main.max(prev.main));
            }
            let support = now.floor().max(now.shifted.min(prev.shifted));
            if (now.peak() >= threshold.max(0.96) && support >= threshold * 0.8)
                || now.floor() >= threshold.max(0.84)
            {
                return Some(now.peak());
            }
        }
        let (before, peak, previous_threshold) = self.candidate?;
        let required = threshold.max(previous_threshold);
        let supported = self.guard == WakeGuard::Distant
            && ((now.shifted >= required && now.main >= required * 0.9)
                || (peak >= 0.96 && now.shifted >= required * 0.8));
        (peak >= required && (supported || self.guard.confirms(before, peak, now.main, required)))
            .then_some(peak.max(now.main))
    }
}

impl crate::Wake for Oww {
    fn set_guard(&mut self, guard: crate::WakeGuard) {
        if self.guard != guard && (guard == WakeGuard::Off || self.guard == WakeGuard::Off) {
            self.candidate = None;
            self.last_prob = 0.0;
            self.half.score = 0.0;
            self.spectrum = BackgroundSpectrum::default();
            if let Some(c) = &mut self.confirmation { c.reset(); }
        }
        self.guard = guard;
    }

    fn feed(&mut self, pcm: &[i16]) -> bool {
        let mut hit = false;
        for chunk in pcm.chunks(HOP) {
            if self.guard != WakeGuard::Off && let Some(c) = &mut self.confirmation {
                c.observe(chunk);
            }
            self.stream(chunk, |model, _| hit |= model.head_current());
        }
        hit
    }

    fn reset(&mut self) {
        // сеть потоковая: сброс контекста давал ~2,5 с «глухоты»; подавляем лишь повторный оклик
        if let Some(c) = &mut self.confirmation { c.reset(); }
        self.spectrum = BackgroundSpectrum::default();
        self.cooldown = 12;
        self.half.score = 0.0;
        self.candidate = None;
        self.last_prob = 0.0;
    }

    fn reject_hit(&mut self) {
        self.cooldown = 0;
    }

    fn last_prob(&self) -> f32 {
        self.last_prob.max(self.half.score)
    }

    fn confirmation_score(&self) -> Option<f32> {
        if self.guard == WakeGuard::Off {
            return None;
        }
        self.confirmation.as_ref().map(|c| c.score())
    }

    fn wake_prob(&self) -> f32 {
        self.last_wake_prob
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Wake;

    /// Те же входы и «золотые» отпечатки, что у Go (jarvisd/testdata/oww-stream.bin).
    #[test]
    fn stream_matches_go_golden() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let (Ok(feat), Ok(head)) = (std::fs::read(root.join("models/oww.bin")), std::fs::read(root.join("models/wake_oww.bin"))) else {
            eprintln!("нет моделей — пропускаю");
            return;
        };
        let gold = std::env::var("JARVIS_OWW_GOLDEN").map(std::path::PathBuf::from).unwrap_or_else(|_| root.join("jarvisd/testdata/oww-stream.bin"));
        let Ok(gold) = std::fs::read(gold) else {
            eprintln!("нет oww-stream.bin — пропускаю");
            return;
        };
        let want: Vec<f32> = gold.chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect();
        let mut o = Oww::load(&feat, &head, Box::new(|| 5)).unwrap();
        let mut values = vec![];
        let mut seed: u32 = 17;
        let mut pcm = vec![0i16; STEP];
        let t0 = std::time::Instant::now();
        for _ in 0..80 {
            for s in pcm.iter_mut() {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                *s = (seed >> 16) as u16 as i16;
            }
            o.feed(&pcm);
            if let Some(last) = o.ring.last() {
                values.extend_from_slice(last);
                values.push(o.last_prob);
            }
        }
        eprintln!("80 шагов (6,4 с звука) за {:?}", t0.elapsed());
        assert_eq!(values.len(), want.len());
        let compact = &feat[..4] == b"OWW2" || &head[..4] == b"OWH2";
        for (i, (a, b)) in values.iter().zip(&want).enumerate() {
            let tol = if !compact {
                0.001
            } else if (i + 1) % 97 == 0 {
                0.005
            } else {
                0.05
            };
            assert!(!a.is_nan() && (a - b).abs() <= tol, "отпечаток/вероятность {i}: {a} против {b}");
        }
    }

    #[test]
    fn compact_i16_format_loads_and_rejects_bad_lengths() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let feat = std::fs::read(root.join("models/oww.bin")).unwrap();
        let head = std::fs::read(root.join("models/wake_oww.bin")).unwrap();
        assert_eq!(&feat[..4], b"OWW2");
        assert_eq!(&head[..4], b"OWH2");
        let mut oww = Oww::load(&feat, &head, Box::new(|| 5)).unwrap();
        let embs = oww.embeddings(&vec![0i16; STEP * 10]);
        assert!(!embs.is_empty());
        assert_eq!(embs[0].1.len(), 96);

        let mut extra_feat = feat.clone();
        extra_feat.push(0);
        assert!(Oww::load(&feat[..feat.len() - 1], &head, Box::new(|| 5)).is_err());
        assert!(Oww::load(&extra_feat, &head, Box::new(|| 5)).is_err());

        let mut extra_head = head.clone();
        extra_head.push(0);
        assert!(Oww::load(&feat, &head[..head.len() - 1], Box::new(|| 5)).is_err());
        assert!(Oww::load(&feat, &extra_head, Box::new(|| 5)).is_err());
    }

    fn test_jarvis() -> Oww {
        Oww::load(include_bytes!("../../../models/oww.bin"),
            include_bytes!("../../../models/wake_oww.bin"), Box::new(|| 6)).unwrap()
    }

    #[test]
    fn shifted_window_matches_an_independent_40_ms_offset() {
        let mut shared = test_jarvis();
        let mut reference = test_jarvis();
        let mut seed = 391u32;
        let signal: Vec<i16> = (0..STEP * 48).map(|_| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 18) as i16 - 8192
        }).collect();
        for chunk in signal.chunks(160) { shared.feed(chunk); }
        reference.feed(&signal[STEP / 2..]);
        assert_eq!(shared.half.ring.len(), shared.seq);
        assert_eq!(shared.half.ring, reference.ring);
        shared.embeddings(&[0; STEP]);
        assert!(shared.half.ring.is_empty());
    }

    #[test]
    fn confirmed_quiet_wake_is_immediate_but_isolated_scores_and_tv_are_rejected() {
        let mut model = test_jarvis();
        model.set_guard(crate::WakeGuard::Distant);
        model.half.score = 0.99;
        assert!(!model.detect_pair(0.01, 0.0));
        assert!(model.detect_pair(0.80, 0.0));
        assert_eq!(model.wake_prob(), 0.99);
        assert!(!model.detect_pair(0.99, 0.99));
        model.reset();
        assert_eq!(model.last_prob(), 0.0);
        model.cooldown = 0;
        model.set_guard(crate::WakeGuard::Background);
        model.half.score = 0.99;
        assert!(!model.detect_pair(0.80, 0.99));
    }

    #[test]
    fn two_strong_windows_can_confirm_first_call_only_in_distant_mode() {
        for guard in [crate::WakeGuard::Quiet, crate::WakeGuard::Background, crate::WakeGuard::Distant] {
            let mut model = test_jarvis();
            model.set_guard(guard);
            model.half.score = 0.88;
            assert_eq!(model.detect_pair(0.86, 0.0), guard == crate::WakeGuard::Distant);
        }
        let mut model = test_jarvis();
        model.set_guard(crate::WakeGuard::Distant);
        model.half.score = 0.83;
        assert!(!model.detect_pair(0.86, 0.0));
    }

    fn with_confirmation() -> Oww {
        let mut model = test_jarvis();
        let data = include_bytes!("../../../models/wake.bin");
        model.enable_confirmation(Kws::load(data, Box::new(|| 6)).unwrap());
        model
    }

    #[test]
    fn isolated_peak_or_kws_alone_cannot_wake() {
        for guard in [WakeGuard::Quiet, WakeGuard::Background, WakeGuard::Distant] {
            let mut model = with_confirmation();
            model.set_guard(guard);
            model.half.score = 1.0;
            assert!(!model.detect(1.0));
            assert!(!model.detect(1.0));
            assert_eq!(model.cooldown, 0);
            model.confirmation.as_mut().unwrap().scores[0] = 0.95;
            assert!(model.detect(0.99));
        }
        let mut model = with_confirmation();
        model.set_guard(WakeGuard::Distant);
        model.confirmation.as_mut().unwrap().scores[0] = 1.0;
        assert!(!model.detect(0.05));
        assert!(!model.detect(0.05));
    }

    #[test]
    fn soft_call_over_speech_needs_two_pairs_instead_of_one() {
        for guard in [WakeGuard::Distant, WakeGuard::Background, WakeGuard::Quiet] {
            let mut model = with_confirmation();
            model.set_guard(guard);
            model.half.score = 0.35;
            let c = model.confirmation.as_mut().unwrap();
            c.scores[0] = 0.60;
            c.cursor = 1;
            assert_eq!(model.detect(0.52), guard != WakeGuard::Background);
            if guard == WakeGuard::Background {
                assert!(model.detect_pair(0.45, 0.35));
            }
        }
    }

    #[test]
    fn strong_kws_cannot_replace_both_slices_in_background() {
        let mut model = with_confirmation();
        model.set_guard(WakeGuard::Background);
        let c = model.confirmation.as_mut().unwrap();
        c.scores[0] = 0.89;
        c.cursor = 1;
        model.half.score = 0.01;
        assert!(!model.detect(0.27));
        model.half.score = 0.09;
        assert!(!model.detect(0.03));
        assert!(model.detect(0.15));
        assert_eq!(model.wake_prob(), 0.89);
    }

    #[test]
    fn late_background_confirmation_needs_a_current_tail() {
        let mut model = with_confirmation();
        model.set_guard(WakeGuard::Background);
        model.half.score = 0.18;
        assert!(!model.detect(0.35));
        model.confirmation.as_mut().unwrap().scores[0] = 0.92;
        model.half.score = 0.0;
        assert!(!model.detect_pair(0.006, 0.18));
        assert_eq!(model.cooldown, 0);
    }

    #[test]
    fn distant_filter_requires_quiet_and_does_not_carry_over_from_tv() {
        let mut model = with_confirmation();
        let c = model.confirmation.as_mut().unwrap();
        for _ in 0..99 { assert!(!c.filter_frame(WakeGuard::Quiet)); }
        assert!(!c.filter_frame(WakeGuard::Distant));
        assert!(!c.filter_frame(WakeGuard::Quiet));
        assert!(c.filter_frame(WakeGuard::Distant));
        assert!(c.filter_frame(WakeGuard::Background));
        assert!(!c.filter_frame(WakeGuard::Distant));
        for _ in 0..100 { c.filter_frame(WakeGuard::Quiet); }
        c.observe(&[1800; HOP]);
        assert!(!c.filter_frame(WakeGuard::Distant));
        c.reset();
        assert!(!c.filter_frame(WakeGuard::Distant));
    }

    #[test]
    fn masked_word_requires_sustained_recent_confirmation_and_both_windows() {
        let mut model = with_confirmation();
        model.set_guard(WakeGuard::Background);
        model.half.score = 0.025;
        let c = model.confirmation.as_mut().unwrap();
        c.scores[CONFIRMATION_FRAMES - 2..].fill(0.76);
        c.scores[0] = 0.72;
        c.cursor = 1;
        assert!(!model.detect(0.08));
        let c = model.confirmation.as_mut().unwrap();
        c.scores[1] = 0.74;
        c.cursor = 2;
        assert!(c.sustained_recent());
        c.cursor = 15;
        assert!(!c.sustained_recent());
        c.cursor = 2;
        model.half.score = 0.0;
        assert!(!model.detect(0.08));
        model.half.score = 0.025;
        assert!(model.detect(0.08));
        assert!(!model.detect(0.08));
    }

    #[test]
    fn background_spectrum_preserves_other_modes_and_transients() {
        let mut spectrum = BackgroundSpectrum::default();
        for _ in 0..500 {
            assert_eq!(spectrum.filter(0, 100.0, WakeGuard::Quiet), 100.0);
        }
        let steady = spectrum.filter(0, 100.0, WakeGuard::Background);
        assert!(steady > 0.0 && steady < 50.0);
        assert_eq!(spectrum.filter(0, 100.0, WakeGuard::Distant), 70.0);
        assert!(spectrum.filter(0, 10000.0, WakeGuard::Background) > 9500.0);
        assert!(spectrum.filter(1, 100.0, WakeGuard::Background) > 95.0);
        assert_eq!(spectrum.filter(0, 0.0, WakeGuard::Background), 0.0);
    }

    #[test]
    fn background_window_wraps_and_reset_forgets_the_room() {
        let mut model = with_confirmation();
        model.set_guard(WakeGuard::Background);
        assert!(model.use_shifted_window());
        let c = model.confirmation.as_mut().unwrap();
        c.cursor = 3;
        c.scores[CONFIRMATION_FRAMES - 1] = 0.73;
        c.scores[60] = 0.56;
        assert_eq!(c.background_scores(), (0.73, 0.0));
        c.cursor = 45;
        assert_eq!(c.background_scores(), (0.0, 0.56));
        model.spectrum.filter(0, 10.0, WakeGuard::Background);
        model.reset();
        assert_eq!(model.spectrum.0, [0.0; MELS]);
        assert_eq!(model.confirmation.unwrap().background_scores(), (0.0, 0.0));
    }

    #[test]
    fn background_requires_aligned_confirmation_and_shifted_support() {
        for (age, expected) in [(1, true), (39, true), (50, false), (79, true), (127, true)] {
            let mut model = with_confirmation();
            model.set_guard(WakeGuard::Background);
            let c = model.confirmation.as_mut().unwrap();
            c.scores[0] = 0.53;
            c.cursor = age + 1;
            c.cursor %= CONFIRMATION_FRAMES;
            assert!(!model.detect(0.98));
            model.half.score = 0.48;
            assert_eq!(model.detect_pair(0.78, 0.0), expected);
        }
    }

    #[test]
    fn four_consistent_slices_survive_weak_kws_only_outside_background() {
        for guard in [WakeGuard::Quiet, WakeGuard::Distant, WakeGuard::Background] {
            let mut model = with_confirmation();
            model.set_guard(guard);
            model.half.score = 0.98;
            assert!(!model.detect_pair(0.97, 0.0));
            assert_eq!(model.detect_pair(0.999, 0.98), guard != WakeGuard::Background);
        }
    }

    #[test]
    fn late_kws_has_one_step_and_cannot_repeat_an_accepted_word() {
        let mut model = with_confirmation();
        model.set_guard(WakeGuard::Quiet);
        model.half.score = 0.25;
        assert!(!model.detect(0.3));
        model.half.score = 0.0;
        model.confirmation.as_mut().unwrap().scores[0] = 0.8;
        assert!(model.detect_pair(0.0, 0.25));
        assert_eq!(model.wake_prob(), 0.8);
        model.half.score = 0.4;
        assert!(!model.detect(0.4));
        model.reject_hit();
        assert!(model.detect(0.4));
        assert!(!model.detect(0.4));
    }

    #[test]
    fn quiet_word_with_two_moderate_scores_still_requires_shifted_support() {
        let mut model = with_confirmation();
        model.set_guard(WakeGuard::Distant);
        model.confirmation.as_mut().unwrap().scores[0] = 0.60;
        model.half.score = 0.01;
        assert!(!model.detect(0.55));
        model.half.score = 0.30;
        assert!(model.detect(0.55));
    }

    #[test]
    fn moderate_kws_needs_support_in_both_current_slices() {
        let mut model = with_confirmation();
        model.set_guard(WakeGuard::Quiet);
        model.confirmation.as_mut().unwrap().scores[0] = 0.51;
        model.half.score = 0.02;
        assert!(!model.detect(0.9));
        model.half.score = 0.61;
        assert!(model.detect(0.9));
        assert_eq!(model.wake_prob(), 0.9);
    }

    #[test]
    fn cautious_sensitivity_and_background_do_not_take_weak_agreement() {
        for guard in [WakeGuard::Quiet, WakeGuard::Distant, WakeGuard::Background] {
            let mut model = with_confirmation();
            model.sensitivity = Box::new(|| 5);
            model.set_guard(guard);
            model.half.score = 0.35;
            model.confirmation.as_mut().unwrap().scores[0] = 0.95;
            assert!(!model.detect(0.52));
            assert!(!model.detect(0.52));
        }
    }

    #[test]
    fn confirmation_expires_and_cannot_cross_playback_or_reset() {
        let mut model = with_confirmation();
        model.set_guard(WakeGuard::Distant);
        let c = model.confirmation.as_mut().unwrap();
        c.scores[0] = 1.0;
        c.cursor = 1;
        for _ in 1..CONFIRMATION_FRAMES {
            c.observe(&[0; HOP]);
        }
        assert_eq!(c.score(), 1.0);
        c.observe(&[0; HOP]);
        assert!(c.score() < 1.0);
        assert!(model.confirmation_score().is_some());
        model.set_guard(WakeGuard::Off);
        assert!(model.confirmation_score().is_none());
        assert_eq!(model.confirmation.as_ref().unwrap().score(), 0.0);
        assert!(!model.detect(0.99));
        assert!(model.detect(0.99));
        model.confirmation.as_mut().unwrap().scores[0] = 1.0;
        model.reset();
        assert_eq!(model.confirmation.unwrap().score(), 0.0);
    }

    #[test]
    fn weak_old_kws_peak_does_not_confirm_a_new_word() {
        let mut model = with_confirmation();
        model.set_guard(WakeGuard::Distant);
        let c = model.confirmation.as_mut().unwrap();
        c.scores[0] = 0.41;
        c.cursor = 101;
        model.half.score = 0.99;
        assert!(!model.detect_pair(0.99, 0.0));
        assert!(!model.detect_pair(0.20, 0.99));
        assert_eq!(model.cooldown, 0);
    }

    #[test]
    fn protected_modes_reject_spikes_and_conversation_fragments() {
        for guard in [crate::WakeGuard::Quiet, crate::WakeGuard::Distant, crate::WakeGuard::Background] {
            let mut model = test_jarvis();
            model.set_guard(guard);
            for score in [0.01, 0.999, 0.01] {
                assert!(!model.detect(score));
            }
            assert_eq!(model.cooldown, 0);
        }
        let mut model = test_jarvis();
        model.set_guard(crate::WakeGuard::Distant);
        // Фрагменты синтетической речи с отражениями, без обращения.
        for (main, half) in [(0.817, 0.407), (0.750, 0.731), (0.01, 0.01),
            (0.577, 0.144), (0.946, 0.802), (0.663, 0.853), (0.024, 0.242),
            (0.944, 0.821), (0.406, 0.930), (0.01, 0.01)]
        {
            let last = model.half.score;
            model.half.score = half;
            assert!(!model.detect_pair(main, last));
        }
        assert_eq!(model.cooldown, 0);
        assert!(!model.detect_pair(0.79, 0.0));
        model.half.score = 0.81;
        assert!(model.detect_pair(0.72, 0.0));
    }

    #[test]
    fn distant_guard_keeps_neighbor_check_and_yields_to_background() {
        let mut model = Oww::load(include_bytes!("../../../models/oww.bin"),
            include_bytes!("../../../models/wake_oww.bin"), Box::new(|| 5)).unwrap();
        model.set_guard(crate::WakeGuard::Distant);
        assert!(!model.detect(0.85));
        assert!(!model.detect(0.79));
        assert!(!model.detect(0.89));
        model.set_guard(crate::WakeGuard::Background);
        assert!(!model.detect(0.87));
        assert!(!model.detect(0.01));
        model.set_guard(crate::WakeGuard::Distant);
        assert!(!model.detect(0.93));
        assert!(!model.detect(0.01));
        assert!(!model.detect(0.89));
        assert!(model.detect(0.80));
    }

    #[test]
    fn background_rejects_isolated_peaks_without_muting_the_next_word() {
        let mut model = Oww::load(include_bytes!("../../../models/oww.bin"),
            include_bytes!("../../../models/wake_oww.bin"), Box::new(|| 5)).unwrap();
        model.set_guard(crate::WakeGuard::Background);
        assert!(!model.detect(0.93));
        assert!(!model.detect(0.93));
        assert!(!model.detect(0.01));
        assert!(!model.detect(0.999));
        assert!(!model.detect(0.02));
        assert_eq!(model.cooldown, 0);
        assert!(!model.detect(0.99));
        assert!(model.detect(0.91));
        model.reset();
        model.cooldown = 0;
        assert!(!model.detect(0.94));
        assert!(!model.detect(0.81));
        assert!(!model.detect(0.94));
        assert!(model.detect(0.90));
        model.reset();
        model.cooldown = 0;
        model.set_guard(crate::WakeGuard::Quiet);
        assert!(!model.detect(0.93));
        assert!(!model.detect(0.01));
        assert!(!model.detect(0.65));
        assert!(!model.detect(0.94));
        assert!(!model.detect(0.01));
        assert!(!model.detect(0.82));
        assert!(!model.detect(0.94));
        assert!(model.detect(0.01));
    }

    #[test]
    fn detect_fires_after_one_tail_frame_and_respects_cooldown() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let feat = std::fs::read(root.join("models/oww.bin")).unwrap();
        let head = std::fs::read(root.join("models/wake_oww.bin")).unwrap();
        let mut oww = Oww::load(&feat, &head, Box::new(|| 5)).unwrap();
        let thr = oww.thresholds[4];
        assert!(!oww.detect(0.01));
        assert!(!oww.detect((thr - 0.01).max(0.0)));
        assert!(!oww.detect(thr));
        assert!(oww.detect(0.99));
        assert_eq!(oww.wake_prob(), 0.99);
        for _ in 0..21 {
            assert!(!oww.detect(0.99));
        }
        assert!(!oww.detect(0.99));
        assert!(oww.detect(0.99));
    }
}
