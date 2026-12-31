//! Microphone capture in 30 ms blocks at 16 kHz mono, recording with an
//! automatic cutoff on silence, and the noise gate (voice-input/audio.py).
//!
//! Silence is judged against two references at once: the noise floor (the
//! quietest block of the last FLOOR_WINDOW_MS after WARMUP_MS, so it follows
//! the room; a floor fixed from the warming mic's near-zero blocks made
//! steady room noise count as speech forever),
//! and the typical speech level
//! heard so far in this recording (the user's own voice, closest to the
//! mic). Anything below `speech * peak_ratio` counts as silence even above
//! the floor: that keeps voices coming out of the speakers (a call, echo)
//! from holding the recording open. That speech level is the 75th
//! percentile of the loud blocks, not the loudest one, so a cough or a
//! knock on the desk doesn't make the user's normal voice count as silence.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

pub const SAMPLE_RATE: usize = 16_000;
pub const BLOCK_MS: usize = 30;
pub const BLOCK: usize = SAMPLE_RATE * BLOCK_MS / 1000;
/// A mic just opened reads near zero while it warms up (~400 ms measured);
/// those blocks are recorded but neither judged nor used for the floor.
const WARMUP_MS: usize = 450;
const MIN_SPEECH_MS: usize = 400;
const MAX_RECORDING_S: f64 = 300.0;
const SPEECH_PERCENTILE: f64 = 75.0;
const FLOOR_WINDOW_MS: usize = 1500;
/// Lowest noise floor. RNNoise leaves a near-silent room at ~0.00003 RMS
/// (p90 0.00016, measured); a lower floor made those leftovers count as
/// speech at high sensitivity. Raw mics sit far above it (0.003+).
pub const MIN_FLOOR: f32 = 3e-4;

pub struct Cancelled;

/// An open microphone. Blocks of BLOCK samples arrive on `blocks`; the
/// device closes when this is dropped.
pub struct Mic {
    /// The `input_device` and `noise_suppression` settings it was opened with.
    opened_with: (String, bool),
    /// dictation.json's date when those were last read.
    settings_date: std::cell::Cell<Option<std::time::SystemTime>>,
    _stream: cpal::Stream,
    blocks: Receiver<Vec<f32>>,
}

impl Mic {
    pub fn open() -> Result<Self, String> {
        let host = cpal::default_host();
        let date = settings_date();
        let (wanted, denoise) = mic_settings();
        // The picked mic, or the default one when it is unplugged.
        let picked = if wanted.is_empty() {
            None
        } else {
            host.input_devices().ok().and_then(|mut list| list.find(|d| d.description().is_ok_and(|x| x.name() == wanted)))
        };
        let device = picked.or_else(|| host.default_input_device()).ok_or("no microphone")?;
        let supported = device.default_input_config().map_err(|e| e.to_string())?;
        let channels = supported.channels() as usize;
        let rate = supported.sample_rate() as f64;
        let format = supported.sample_format();
        let config: cpal::StreamConfig = supported.into();
        // ~3 s of backlog; a stalled reader drops blocks instead of growing.
        // 15 s: the stop-phrase check runs Whisper on the recording thread (slow on CPU)
        let (tx, rx) = sync_channel::<Vec<f32>>(500);
        let mut chain = Chain::new(rate, denoise);
        let mut pending: Vec<f32> = Vec::with_capacity(BLOCK * 2);
        let mut mono: Vec<f32> = Vec::new();
        let mut push = move |mono: &[f32]| {
            chain.process(mono, &mut pending);
            while pending.len() >= BLOCK {
                let block: Vec<f32> = pending.drain(..BLOCK).collect();
                let _ = tx.try_send(block);
            }
        };
        let err = |e| eprintln!("[mic] stream error: {e}");
        macro_rules! build {
            ($t:ty, $conv:expr) => {
                device.build_input_stream::<$t, _, _>(
                    config.clone(),
                    move |data: &[$t], _| {
                        mono.clear();
                        mono.extend(data.chunks(channels).map(|f| f.iter().map(|&s| $conv(s)).sum::<f32>() / channels as f32));
                        push(&mono);
                    },
                    err,
                    None,
                )
            };
        }
        let stream = match format {
            cpal::SampleFormat::F32 => build!(f32, |s: f32| s),
            cpal::SampleFormat::I16 => build!(i16, |s: i16| s as f32 / 32768.0),
            cpal::SampleFormat::I32 => build!(i32, |s: i32| s as f32 / 2_147_483_648.0),
            cpal::SampleFormat::U16 => build!(u16, |s: u16| (s as f32 - 32768.0) / 32768.0),
            other => return Err(format!("unsupported mic format {other:?}")),
        }
        .map_err(|e| e.to_string())?;
        stream.play().map_err(|e| e.to_string())?;
        Ok(Self {
            opened_with: (wanted, denoise),
            settings_date: std::cell::Cell::new(date),
            _stream: stream,
            blocks: rx,
        })
    }

    /// True when the gear panel changed the mic or the noise suppression
    /// since this one was opened (the wake listener then reopens it).
    pub fn stale(&self) -> bool {
        // Asked ~7 times a second: a date check, not a read and parse.
        let date = settings_date();
        if date == self.settings_date.get() {
            return false;
        }
        self.settings_date.set(date);
        mic_settings() != self.opened_with
    }

    /// Next 30 ms block; None if the device stopped delivering.
    pub fn read(&self) -> Option<Vec<f32>> {
        match self.blocks.recv_timeout(Duration::from_secs(2)) {
            Ok(b) => Some(b),
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => None,
        }
    }
}

fn settings_date() -> Option<std::time::SystemTime> {
    std::fs::metadata(ct_core::paths::settings_file()).and_then(|m| m.modified()).ok()
}

fn mic_settings() -> (String, bool) {
    let all = ct_core::settings::read_all();
    let device = all.get("input_device").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    (device, all.get("noise_suppression").is_none_or(ct_core::settings::truthy))
}

/// Device-rate mono to 16 kHz blocks' samples. With noise suppression on,
/// the audio goes through RNNoise first (nnnoiseless: 48 kHz, 480-sample
/// frames, i16 scale): steady noise like fans or hum is removed before the
/// silence detection and Whisper see it.
struct Chain {
    to16: Resampler,
    denoise: Option<Denoise>,
}

struct Denoise {
    /// None when the device already runs at 48 kHz.
    to48: Option<Resampler>,
    state: Box<nnnoiseless::DenoiseState<'static>>,
    at48: Vec<f32>,
    clean: Vec<f32>,
}

const DENOISE_RATE: f64 = 48_000.0;

impl Chain {
    fn new(rate: f64, denoise: bool) -> Self {
        if !denoise {
            return Self { to16: Resampler::new(rate, SAMPLE_RATE as f64), denoise: None };
        }
        let to48 = (rate != DENOISE_RATE).then(|| Resampler::new(rate, DENOISE_RATE));
        let d = Denoise { to48, state: nnnoiseless::DenoiseState::new(), at48: Vec::new(), clean: Vec::new() };
        Self { to16: Resampler::new(DENOISE_RATE, SAMPLE_RATE as f64), denoise: Some(d) }
    }

    fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        let Some(d) = &mut self.denoise else {
            self.to16.process(input, out);
            return;
        };
        match &mut d.to48 {
            Some(r) => r.process(input, &mut d.at48),
            None => d.at48.extend_from_slice(input),
        }
        const N: usize = nnnoiseless::DenoiseState::FRAME_SIZE;
        let (mut frame, mut cleaned) = ([0f32; N], [0f32; N]);
        let mut used = 0;
        while d.at48.len() - used >= N {
            for (f, s) in frame.iter_mut().zip(&d.at48[used..used + N]) {
                *f = s * 32768.0;
            }
            d.state.process_frame(&mut cleaned, &frame);
            d.clean.extend(cleaned.iter().map(|s| s / 32768.0));
            used += N;
        }
        d.at48.drain(..used);
        self.to16.process(&d.clean, out);
        d.clean.clear();
    }
}

/// Names of the microphones, as the panel lists them.
pub fn input_names() -> Vec<String> {
    match cpal::default_host().input_devices() {
        Ok(list) => list.filter_map(|d| d.description().ok().map(|x| x.name().to_string())).collect(),
        Err(_) => Vec::new(),
    }
}

/// Windowed-sinc resampler (Blackman window, 32 taps per side), streaming.
/// Low-passes at the lower of the two Nyquist frequencies.
///
/// The kernel is precomputed for PHASES fractional positions, so each
/// output sample is a dot product. Computing it per sample cost a sine and
/// two cosines per tap (193 taps at 48 kHz): ~9 million trig calls a
/// second, a quarter of a CPU core whenever the mic was open (wake phrase).
pub struct Resampler {
    ratio: f64, // input samples per output sample
    pos: f64,   // position of the next output sample in `hist` coordinates
    hist: Vec<f32>,
    /// Taps on each side of the center (K), rows of 2K+1 weights.
    k: isize,
    /// PHASES+1 normalized rows: row p is the kernel centered p/PHASES of a
    /// sample after an input sample.
    table: Vec<f32>,
}

const TAPS: isize = 32;
const PHASES: usize = 256;

impl Resampler {
    pub fn new(from: f64, to: f64) -> Self {
        let ratio = from / to;
        let cutoff = (to / from).min(1.0) * 0.94;
        let half = TAPS as f64 * ratio.max(1.0);
        let k = half.ceil() as isize + 1;
        let width = (2 * k + 1) as usize;
        let mut table = vec![0.0f32; (PHASES + 1) * width];
        for p in 0..=PHASES {
            let frac = p as f64 / PHASES as f64;
            let row = &mut table[p * width..(p + 1) * width];
            let mut norm = 0.0f64;
            let mut w = vec![0.0f64; width];
            for j in -k..=k {
                let x = j as f64 - frac;
                if x.abs() > half {
                    continue;
                }
                let arg = x * cutoff;
                let sinc = if arg.abs() < 1e-9 { 1.0 } else { (std::f64::consts::PI * arg).sin() / (std::f64::consts::PI * arg) };
                let win = 0.42 + 0.5 * (std::f64::consts::PI * x / half).cos() + 0.08 * (2.0 * std::f64::consts::PI * x / half).cos();
                w[(j + k) as usize] = sinc * win;
                norm += sinc * win;
            }
            for (dst, v) in row.iter_mut().zip(w) {
                *dst = if norm.abs() > 1e-9 { (v / norm) as f32 } else { 0.0 };
            }
        }
        // start with a window's worth of silence behind the first sample
        Self { ratio, pos: k as f64, hist: vec![0.0; k as usize], k, table }
    }

    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if (self.ratio - 1.0).abs() < 1e-9 {
            out.extend_from_slice(input);
            return;
        }
        self.hist.extend_from_slice(input);
        let k = self.k;
        let width = (2 * k + 1) as usize;
        while self.pos + (k as f64) < self.hist.len() as f64 {
            let base = self.pos.floor();
            let p = ((self.pos - base) * PHASES as f64).round() as usize;
            let row = &self.table[p * width..(p + 1) * width];
            let first = base as isize - k;
            let acc: f32 = if first >= 0 {
                let src = &self.hist[first as usize..first as usize + width];
                dot(src, row)
            } else {
                (0..width).filter(|&j| first + j as isize >= 0).map(|j| self.hist[(first + j as isize) as usize] * row[j]).sum()
            };
            out.push(acc);
            self.pos += self.ratio;
        }
        // keep enough history for the next window
        let keep_from = (self.pos - k as f64).floor().max(0.0) as usize;
        if keep_from > 0 {
            self.hist.drain(..keep_from);
            self.pos -= keep_from as f64;
        }
    }
}

/// Dot product in 8 lanes, which the compiler turns into SIMD; a plain
/// `sum()` of floats must add one by one, in order.
fn dot(a: &[f32], b: &[f32]) -> f32 {
    let (a8, b8) = (a.chunks_exact(8), b.chunks_exact(8));
    let tail: f32 = a8.remainder().iter().zip(b8.remainder()).map(|(x, y)| x * y).sum();
    let mut lanes = [0.0f32; 8];
    for (x, y) in a8.zip(b8) {
        for i in 0..8 {
            lanes[i] += x[i] * y[i];
        }
    }
    lanes.iter().sum::<f32>() + tail
}

pub fn rms(block: &[f32]) -> f32 {
    if block.is_empty() {
        return 0.0;
    }
    (block.iter().map(|s| s * s).sum::<f32>() / block.len() as f32).sqrt()
}

/// numpy.percentile with linear interpolation.
pub fn percentile(values: &[f32], p: f64) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    let mut v = values.to_vec();
    v.sort_by(|a, b| a.total_cmp(b));
    let rank = p / 100.0 * (v.len() - 1) as f64;
    let (lo, hi) = (rank.floor() as usize, rank.ceil() as usize);
    let t = (rank - lo as f64) as f32;
    v[lo] + (v[hi] - v[lo]) * t
}

pub struct RecordParams {
    pub silence_hold_ms: usize,
    pub silence_margin: f32,
    pub peak_ratio: f32,
    /// Give up if no speech starts within this time (wake-word starts).
    pub start_timeout_ms: Option<f64>,
    /// Off: silence never ends the recording (only the keys or the stop phrase).
    pub stop_on_silence: bool,
}

/// What the recording loop does next, asked every block.
#[derive(PartialEq)]
pub enum Control {
    Go,
    /// Second hotkey tap: end and keep what was said.
    End,
    /// Esc: throw it away.
    Cancel,
}

/// A pause this long after speech asks `on_pause` whether the stop phrase was said.
const PAUSE_CHECK_MS: usize = 600;
/// The audio `on_pause` gets: the end of the recording, enough for the phrase.
const PAUSE_TAIL_MS: usize = 3000;

/// Records until sustained silence (if `stop_on_silence`). `control` is
/// polled every block (second hotkey tap, Esc); `on_pause` gets the last
/// seconds at each pause after speech and returns true to end there;
/// `on_level` gets 0..1 for the level bars.
///
/// `on_pause` (a Whisper pass, a few hundred ms) runs on its own thread so
/// blocks and levels keep flowing meanwhile: run inline, it froze the bars
/// at every pause. On a hit the recording is cut back to where it was asked.
pub fn record_until_silence(
    next_block: impl FnMut() -> Option<Vec<f32>>,
    p: &RecordParams,
    control: impl FnMut() -> Control,
    on_pause: impl Fn(&[f32]) -> bool + Sync,
    on_level: impl FnMut(f32),
) -> Result<Vec<f32>, Cancelled> {
    std::thread::scope(|s| record_loop(s, next_block, p, control, &on_pause, on_level))
}

fn record_loop<'s, F: Fn(&[f32]) -> bool + Sync>(
    s: &'s std::thread::Scope<'s, '_>,
    mut next_block: impl FnMut() -> Option<Vec<f32>>,
    p: &RecordParams,
    mut control: impl FnMut() -> Control,
    on_pause: &'s F,
    mut on_level: impl FnMut(f32),
) -> Result<Vec<f32>, Cancelled> {
    // The stop-phrase check running: the recording's length when it was asked, and its answer.
    let mut check: Option<(usize, std::thread::ScopedJoinHandle<'s, bool>)> = None;
    let said_it = |c: (usize, std::thread::ScopedJoinHandle<'s, bool>)| c.1.join().unwrap_or(false).then_some(c.0);
    let mut pcm: Vec<f32> = Vec::new();
    let mut recent: std::collections::VecDeque<f32> = std::collections::VecDeque::new();
    let mut loud: Vec<f32> = Vec::new();
    let mut peak = 0.0f32;
    let (mut silence_ms, mut speech_ms, mut unchecked_ms) = (0usize, 0usize, 0usize);
    let start = Instant::now();
    loop {
        match control() {
            Control::Go => {}
            Control::End => break,
            Control::Cancel => return Err(Cancelled),
        }
        let elapsed = start.elapsed().as_secs_f64() * 1000.0;
        if elapsed > MAX_RECORDING_S * 1000.0 {
            break;
        }
        if check.as_ref().is_some_and(|c| c.1.is_finished()) {
            if let Some(len) = check.take().and_then(said_it) {
                pcm.truncate(len);
                break;
            }
        }
        let Some(block) = next_block() else { break };
        let level = rms(&block);
        pcm.extend_from_slice(&block);
        if pcm.len() * 1000 / SAMPLE_RATE <= WARMUP_MS {
            on_level(0.0);
            continue;
        }
        if recent.len() == FLOOR_WINDOW_MS / BLOCK_MS {
            recent.pop_front();
        }
        recent.push_back(level);
        let nf = recent.iter().cloned().fold(f32::MAX, f32::min).max(MIN_FLOOR);
        let floor_threshold = nf * p.silence_margin;
        if level > floor_threshold {
            loud.push(level);
            peak = percentile(&loud, SPEECH_PERCENTILE);
        }
        let threshold = floor_threshold.max(peak * p.peak_ratio);
        on_level((level / (threshold * 2.5)).min(1.0));
        if level > threshold {
            silence_ms = 0;
            speech_ms += BLOCK_MS;
            unchecked_ms += BLOCK_MS;
        } else {
            silence_ms += BLOCK_MS;
        }
        if p.stop_on_silence && speech_ms >= MIN_SPEECH_MS && silence_ms >= p.silence_hold_ms {
            break;
        }
        if silence_ms >= PAUSE_CHECK_MS && unchecked_ms >= MIN_SPEECH_MS {
            unchecked_ms = 0;
            // The last pause's check, if still running (pauses are over a second apart): its answer first.
            if let Some(len) = check.take().and_then(said_it) {
                pcm.truncate(len);
                break;
            }
            let tail = pcm[pcm.len().saturating_sub(PAUSE_TAIL_MS * SAMPLE_RATE / 1000)..].to_vec();
            check = Some((pcm.len(), s.spawn(move || on_pause(&tail))));
        }
        if let Some(t) = p.start_timeout_ms {
            if speech_ms < MIN_SPEECH_MS && elapsed > t {
                return Err(Cancelled);
            }
        }
    }
    // Ended by the keys, the cap or the mic while a check ran: the phrase may still have been said.
    if let Some(len) = check.take().and_then(said_it) {
        pcm.truncate(len);
    }
    // Ended by the keys (or the cap) with nothing said: Whisper would make up text.
    if speech_ms < MIN_SPEECH_MS / 4 {
        return Err(Cancelled);
    }
    Ok(pcm)
}

/// Mutes every 30 ms block quieter than `peak_ratio` of the speech level,
/// keeping one block of context on each side so word edges survive.
pub fn noise_gate(pcm: &mut [f32], peak_ratio: f32) {
    if pcm.is_empty() {
        return;
    }
    let n = pcm.len().div_ceil(BLOCK);
    let levels: Vec<f32> = (0..n).map(|i| rms(&pcm[i * BLOCK..((i + 1) * BLOCK).min(pcm.len())]).max(0.0)).collect();
    // numpy pads the last block with zeros before the mean
    let levels: Vec<f32> = levels
        .iter()
        .enumerate()
        .map(|(i, &l)| {
            let len = ((i + 1) * BLOCK).min(pcm.len()) - i * BLOCK;
            if len < BLOCK {
                (l * l * len as f32 / BLOCK as f32).sqrt()
            } else {
                l
            }
        })
        .collect();
    let max = levels.iter().cloned().fold(0.0f32, f32::max);
    let voiced: Vec<f32> = levels.iter().cloned().filter(|&l| l > max * 0.02).collect();
    let peak = if voiced.is_empty() { 0.0 } else { percentile(&voiced, SPEECH_PERCENTILE) };
    if peak <= 0.0 {
        return;
    }
    let keep: Vec<bool> = levels.iter().map(|&l| l >= peak * peak_ratio).collect();
    for i in 0..n {
        // np.roll wraps around: the first and last blocks see each other
        let prev = keep[(i + n - 1) % n];
        let next = keep[(i + 1) % n];
        if !(keep[i] || prev || next) {
            let end = ((i + 1) * BLOCK).min(pcm.len());
            pcm[i * BLOCK..end].fill(0.0);
        }
    }
}

/// Mic sensitivity (0..100) -> (silence margin, peak ratio), interpolated.
pub fn sensitivity(value: f64) -> (f32, f32) {
    const POINTS: [(f64, f64, f64); 5] = [(0.0, 6.0, 0.30), (25.0, 5.0, 0.25), (50.0, 3.5, 0.12), (75.0, 2.5, 0.05), (100.0, 1.8, 0.02)];
    let v = value.clamp(0.0, 100.0);
    for w in POINTS.windows(2) {
        let ((x0, m0, r0), (x1, m1, r1)) = (w[0], w[1]);
        if v <= x1 {
            let t = (v - x0) / (x1 - x0);
            return ((m0 + (m1 - m0) * t) as f32, (r0 + (r1 - r0) * t) as f32);
        }
    }
    (1.8, 0.02)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dot_matches_a_plain_sum() {
        let a: Vec<f32> = (0..195).map(|i| (i as f32 * 0.37).sin()).collect();
        let b: Vec<f32> = (0..195).map(|i| (i as f32 * 0.11).cos()).collect();
        for n in [0, 7, 8, 67, 195] {
            let plain: f32 = a[..n].iter().zip(&b[..n]).map(|(x, y)| x * y).sum();
            assert!((dot(&a[..n], &b[..n]) - plain).abs() < 1e-4, "{n}");
        }
    }

    #[test]
    fn percentile_like_numpy() {
        assert_eq!(percentile(&[1.0, 2.0, 3.0, 4.0], 75.0), 3.25);
        assert_eq!(percentile(&[5.0], 75.0), 5.0);
    }

    #[test]
    fn sensitivity_points() {
        assert_eq!(sensitivity(50.0), (3.5, 0.12));
        let (m, r) = sensitivity(62.5);
        assert!((m - 3.0).abs() < 1e-5 && (r - 0.085).abs() < 1e-5);
    }

    #[test]
    fn resampler_keeps_a_tone() {
        let mut r = Resampler::new(48_000.0, 16_000.0);
        let input: Vec<f32> = (0..48_000).map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin()).collect();
        let mut out = Vec::new();
        for chunk in input.chunks(441) {
            r.process(chunk, &mut out);
        }
        assert!((out.len() as i64 - 16_000).abs() < 80, "{}", out.len());
        let expect: Vec<f32> = (0..out.len()).map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 16_000.0).sin()).collect();
        // skip the start-up window; compare amplitude, not phase
        assert!((rms(&out[400..]) - rms(&expect[400..])).abs() < 0.02);
    }

    // the per-sample kernel this replaced, to check the table against it
    /// Windowed-sinc resampler (Blackman window, 32 taps per side), streaming.
    /// Low-passes at the lower of the two Nyquist frequencies.
    struct Reference {
        ratio: f64, // input samples per output sample
        pos: f64,   // position of the next output sample in `hist` coordinates
        hist: Vec<f32>,
        cutoff: f64,
    }


    impl Reference {
        fn new(from: f64, to: f64) -> Self {
            Self { ratio: from / to, pos: TAPS as f64, hist: vec![0.0; TAPS as usize], cutoff: (to / from).min(1.0) * 0.94 }
        }

        fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
            if (self.ratio - 1.0).abs() < 1e-9 {
                out.extend_from_slice(input);
                return;
            }
            self.hist.extend_from_slice(input);
            let half = TAPS as f64 * self.ratio.max(1.0);
            while self.pos + half < self.hist.len() as f64 {
                let center = self.pos;
                let lo = (center - half).ceil() as isize;
                let hi = (center + half).floor() as isize;
                let (mut acc, mut norm) = (0.0f64, 0.0f64);
                for i in lo.max(0)..=hi.min(self.hist.len() as isize - 1) {
                    let x = i as f64 - center;
                    let arg = x * self.cutoff;
                    let sinc = if arg.abs() < 1e-9 { 1.0 } else { (std::f64::consts::PI * arg).sin() / (std::f64::consts::PI * arg) };
                    let w = 0.42 + 0.5 * (std::f64::consts::PI * x / half).cos() + 0.08 * (2.0 * std::f64::consts::PI * x / half).cos();
                    let k = sinc * w;
                    acc += self.hist[i as usize] as f64 * k;
                    norm += k;
                }
                out.push(if norm.abs() > 1e-9 { (acc / norm) as f32 } else { 0.0 });
                self.pos += self.ratio;
            }
            // keep enough history for the next window
            let keep_from = (self.pos - half).floor().max(0.0) as usize;
            if keep_from > 0 {
                self.hist.drain(..keep_from);
                self.pos -= keep_from as f64;
            }
        }
    }

    #[test]
    fn table_matches_the_per_sample_kernel() {
        for rate in [48_000.0, 44_100.0, 32_000.0] {
            let input: Vec<f32> = (0..(rate as usize / 2))
                .map(|i| {
                    let t = i as f32 / rate as f32;
                    0.5 * (2.0 * std::f32::consts::PI * 300.0 * t).sin() + 0.3 * (2.0 * std::f32::consts::PI * 2_900.0 * t).sin()
                })
                .collect();
            let (mut a, mut b) = (Resampler::new(rate, 16_000.0), Reference::new(rate, 16_000.0));
            let (mut oa, mut ob) = (Vec::new(), Vec::new());
            for chunk in input.chunks(480) {
                a.process(chunk, &mut oa);
                b.process(chunk, &mut ob);
            }
            let n = oa.len().min(ob.len());
            assert!((oa.len() as i64 - ob.len() as i64).abs() <= 2, "{rate}: {} vs {}", oa.len(), ob.len());
            // after the start-up window both follow the same curve
            let worst = (400..n - 10).map(|i| (oa[i] - ob[i]).abs()).fold(0.0f32, f32::max);
            assert!(worst < 0.01, "{rate}: max diff {worst}");
        }
    }

    #[test]
    fn resampling_is_cheap() {
        let input = vec![0.1f32; 48_000 * 5];
        let mut r = Resampler::new(48_000.0, 16_000.0);
        let mut out = Vec::new();
        let t0 = std::time::Instant::now();
        for chunk in input.chunks(480) {
            r.process(chunk, &mut out);
        }
        let per_second = t0.elapsed().as_secs_f64() / 5.0;
        let mut reference = Reference::new(48_000.0, 16_000.0);
        let mut out2 = Vec::new();
        let t1 = std::time::Instant::now();
        for chunk in input.chunks(480) {
            reference.process(chunk, &mut out2);
        }
        let before = t1.elapsed().as_secs_f64() / 5.0;
        eprintln!("resampler: {:.2} ms per second of audio (per-sample kernel: {:.2} ms)", per_second * 1000.0, before * 1000.0);
        // a debug build is ~20x slower than release; this still catches trig
        // creeping back into the inner loop
        assert!(per_second < 0.25, "{:.3} s per second of audio", per_second);
    }

    /// Room noise levels of the real mic, raw and through RNNoise, from the
    /// same audio (diagnosis only; stay quiet while it runs).
    #[test]
    #[ignore]
    fn live_denoise_levels() {
        let mic = Mic::open().unwrap(); // whatever the settings say
        drop(mic);
        let host = cpal::default_host();
        let device = host.default_input_device().unwrap();
        let cfg = device.default_input_config().unwrap();
        let (ch, rate) = (cfg.channels() as usize, cfg.sample_rate() as f64);
        assert_eq!(cfg.sample_format(), cpal::SampleFormat::F32);
        let (tx, rx) = std::sync::mpsc::channel::<Vec<f32>>();
        let stream = device
            .build_input_stream::<f32, _, _>(cfg.into(), move |d: &[f32], _| {
                let _ = tx.send(d.chunks(ch).map(|f| f.iter().sum::<f32>() / ch as f32).collect());
            }, |_| {}, None)
            .unwrap();
        stream.play().unwrap();
        let (mut raw, mut clean) = (Chain::new(rate, false), Chain::new(rate, true));
        let (mut a, mut b) = (Vec::new(), Vec::new());
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(5) {
            if let Ok(m) = rx.recv_timeout(Duration::from_secs(1)) {
                raw.process(&m, &mut a);
                clean.process(&m, &mut b);
            }
        }
        let skip = SAMPLE_RATE; // warm-up
        let lv = |v: &[f32]| v[skip..].chunks(BLOCK).map(rms).collect::<Vec<f32>>();
        let (la, lb) = (lv(&a), lv(&b));
        let med = |v: &[f32]| percentile(v, 50.0);
        eprintln!("raw   median {:.5} p90 {:.5}", med(&la), percentile(&la, 90.0));
        eprintln!("clean median {:.5} p90 {:.5}", med(&lb), percentile(&lb, 90.0));
    }

    #[test]
    fn denoise_is_cheap() {
        let input: Vec<f32> = (0..48_000 * 5).map(|i| ((i as f32) * 0.01).sin() * 0.1).collect();
        let mut c = Chain::new(48_000.0, true);
        let mut out = Vec::new();
        let t0 = std::time::Instant::now();
        for chunk in input.chunks(480) {
            c.process(chunk, &mut out);
        }
        let per_second = t0.elapsed().as_secs_f64() / 5.0;
        eprintln!("denoise chain: {:.2} ms per second of audio", per_second * 1000.0);
        assert!((out.len() as i64 - 16_000 * 5).abs() < 1_000, "{} samples out", out.len());
        assert!(per_second < 0.5, "{:.3} s per second of audio", per_second);
    }

    /// The daemon (cpal 0.18) and `/talk set mic` (cpal 0.17 via rodio)
    /// must see the same device names.
    #[test]
    fn device_names_match_ct_core() {
        assert_eq!(input_names(), ct_core::audio_out::input_names());
    }

    /// Prints the real mic's block levels for 4 s (diagnosis only).
    #[test]
    #[ignore]
    fn live_mic_levels() {
        let mic = Mic::open().unwrap();
        let levels: Vec<f32> = (0..133).filter_map(|_| mic.read()).map(|b| rms(&b)).collect();
        for (i, c) in levels.chunks(10).enumerate() {
            eprintln!("{:>5} ms: {:?}", i * 300, c.iter().map(|l| (l * 1e4).round() / 1e4).collect::<Vec<_>>());
        }
    }

    #[test]
    fn warming_mic_does_not_hold_the_recording_open() {
        // measured on a real mic: ~0.0005 while it warms up, then room
        // noise between 0.0035 and 0.0107
        let noise = |i: usize| [0.006f32, 0.0035, 0.0107, 0.005, 0.008][i % 5];
        let mut blocks: Vec<f32> = vec![0.0005; 15];
        blocks.extend((0..30).map(noise)); // room noise before speaking
        blocks.extend((0..30).map(|_| 0.1)); // ~1 s of speech
        blocks.extend((0..400).map(noise)); // 12 s of room noise
        let total = blocks.len();
        let mut it = blocks.into_iter().map(|l| vec![l; BLOCK]);
        let p = RecordParams { silence_hold_ms: 2000, silence_margin: 3.5, peak_ratio: 0.12, start_timeout_ms: None, stop_on_silence: true };
        let mut bars = Vec::new();
        let pcm = record_until_silence(|| it.next(), &p, || Control::Go, |_| false, |l| bars.push(l)).ok().unwrap();
        assert!(pcm.len() < total * BLOCK / 2, "stopped after {} of {total} blocks", pcm.len() / BLOCK);
        // the bars stay low over the room noise before speech
        let quiet = bars[..45].iter().cloned().fold(0.0f32, f32::max);
        assert!(quiet < 0.5, "bars at {quiet} over room noise");
    }

    #[test]
    fn manual_mode_ignores_silence_and_ends_on_the_phrase_or_the_keys() {
        // 1 s of speech, 12 s of quiet, 1 s of speech (the phrase), quiet
        let mut blocks: Vec<f32> = vec![0.005; 30];
        blocks.extend((0..30).map(|_| 0.1));
        blocks.extend((0..400).map(|_| 0.005));
        blocks.extend((0..30).map(|_| 0.1));
        blocks.extend((0..400).map(|_| 0.005));
        let p = RecordParams { silence_hold_ms: 2000, silence_margin: 3.5, peak_ratio: 0.12, start_timeout_ms: None, stop_on_silence: false };
        let pauses = std::sync::atomic::AtomicUsize::new(0);
        let mut it = blocks.iter().map(|&l| vec![l; BLOCK]);
        let pcm = record_until_silence(|| it.next(), &p, || Control::Go, |_| pauses.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1, |_| {}).ok().unwrap();
        // past the first pause and the 12 s of quiet, ended at the second pause
        assert_eq!(pauses.into_inner(), 2);
        let n = pcm.len() / BLOCK;
        assert!(n > 490 && n < 520, "stopped after {n} blocks");
        // with no phrase, only the keys end it
        let mut it = blocks.iter().map(|&l| vec![l; BLOCK]);
        let mut polls = 0;
        let pcm = record_until_silence(|| it.next(), &p, || { polls += 1; if polls > 600 { Control::End } else { Control::Go } }, |_| false, |_| {}).ok().unwrap();
        assert_eq!(pcm.len() / BLOCK, 600);
        // keys tapped twice with nothing said: nothing to transcribe
        let mut it = std::iter::repeat_with(|| vec![0.005f32; BLOCK]);
        let mut polls = 0;
        assert!(record_until_silence(|| it.next(), &p, || { polls += 1; if polls > 100 { Control::End } else { Control::Go } }, |_| false, |_| {}).is_err());
    }

    #[test]
    fn bars_keep_moving_while_the_stop_phrase_is_checked() {
        // 1 s of speech, then quiet; the check is slow and finds the phrase
        let mut blocks: Vec<f32> = vec![0.005; 30];
        blocks.extend((0..30).map(|_| 0.1));
        blocks.extend((0..400).map(|_| 0.005));
        let p = RecordParams { silence_hold_ms: 2000, silence_margin: 3.5, peak_ratio: 0.12, start_timeout_ms: None, stop_on_silence: false };
        let mut it = blocks.iter().map(|&l| vec![l; BLOCK]);
        let mut bars = 0;
        let slow_hit = |_: &[f32]| {
            std::thread::sleep(std::time::Duration::from_millis(200));
            true
        };
        let pcm = record_until_silence(|| it.next(), &p, || Control::Go, slow_hit, |_| bars += 1).ok().unwrap();
        // cut back to the pause the phrase was heard at...
        let n = pcm.len() / BLOCK;
        assert!(n > 75 && n < 90, "stopped after {n} blocks");
        // ...while the bars got every block read during the check
        assert!(bars > n + 300, "{bars} levels for {n} blocks");
    }

    #[test]
    fn gate_mutes_quiet_blocks() {
        let mut pcm = vec![0.001f32; BLOCK * 10];
        for s in &mut pcm[BLOCK * 4..BLOCK * 6] {
            *s = 0.5;
        }
        noise_gate(&mut pcm, 0.12);
        assert_eq!(pcm[0], 0.0);
        assert_eq!(pcm[BLOCK * 3], 0.001); // context block kept
        assert_eq!(pcm[BLOCK * 5], 0.5);
        assert_eq!(pcm[BLOCK * 8], 0.0);
    }
}
