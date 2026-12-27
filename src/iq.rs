//! I/Q panadapter: a spectrum and waterfall from a receiver's I/Q output, read through a
//! stereo sound-card input (for example the KX3's RX I/Q jack, or the PX3's RX I/Q PC jack).
//!
//! The left channel is taken as I and the right as Q. A worker thread reads the sound card
//! (WASAPI through cpal), removes the DC offset, applies the I/Q swap and the gain / phase
//! balance trims, runs an FFT and (optionally) cancels the mirror images automatically. The latest spectrum is shared with the UI, which draws it
//! into the panadapter area centred on VFO A, like the P3 picture, so the spot flags and
//! click / drag tuning work the same way.
//!
//! The samples can instead come from an RTL-SDR dongle on a radio's IF output (the K3's
//! 8.215 MHz IF OUT, as the P3 uses), through the rtl_tcp server: see `rtl`.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use eframe::egui;
use rustfft::{num_complex::Complex32, FftPlanner};
use std::sync::{
    atomic::{AtomicBool, AtomicU32, Ordering},
    mpsc, Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// FFT bins of about 11.7 Hz at any sample rate (4096 points at 48 kHz).
fn fft_size(rate: u32) -> usize {
    ((4096.0 * rate as f64 / 48_000.0) as usize)
        .next_power_of_two()
        .clamp(1024, 32_768)
}

/// Zoomed in to this half span or closer, the spectrum is worked out at this many times as many
/// points. It is no finer for that (the same piece of signal), but a carrier is drawn where it is
/// and not on the nearest of steps some 8 Hz apart.
const FINE_SPAN_HZ: i64 = 10_000;
const FINE: usize = 4;

/// Averaging of successive spectra (power): 1 = none. Smaller is steadier.
const AVG_ALPHA: f32 = 0.3;
/// How often the channel levels / correlation are reported, in samples per channel.
const LEVEL_WINDOW_S: f32 = 0.5;
/// Waterfall history (rows) and resolution (columns).
const WF_ROWS: usize = 256;
const WF_COLS: usize = 1024;
/// Share of the panel height given to the spectrum (the waterfall gets the rest), by
/// default; the line between them can be dragged (see `ViewParams::spectrum_frac`).
pub const SPECTRUM_FRAC: f32 = 0.40;
/// Limits for the dragged split.
pub const SPECTRUM_FRAC_MIN: f32 = 0.10;
pub const SPECTRUM_FRAC_MAX: f32 = 0.90;

/// Names of the sound-card inputs, for Setup.
pub fn input_devices() -> Vec<String> {
    cpal::default_host()
        .input_devices()
        .map(|it| it.filter_map(|d| d.name().ok()).collect())
        .unwrap_or_default()
}

/// Trims that can change while running.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Trims {
    /// Swap I and Q (mirrors the spectrum).
    pub swap: bool,
    /// Q gain relative to I (amplitude balance).
    pub gain: f32,
    /// Phase error to remove, degrees.
    pub phase_deg: f32,
    /// Automatic image rejection (per frequency) on top of the manual trims.
    pub auto: bool,
}

/// One spectrum: power in dBFS per FFT bin, lowest frequency first (bin 0 = -rate/2).
pub struct Spectrum {
    pub db: Vec<f32>,
    pub rate: u32,
    pub seq: u64,
    /// The frequency in the middle, when the source says so (the FT-710's scope); otherwise
    /// the middle is VFO A plus the I/Q offset
    pub center_hz: Option<i64>,
}

impl Spectrum {
    fn bin_hz(&self) -> f64 {
        self.rate as f64 / self.db.len() as f64
    }

    /// The strongest bin between `f0` and `f1` Hz from the centre (the I/Q zero), or None
    /// outside the sampled range.
    pub fn peak_db(&self, f0: f64, f1: f64) -> Option<f32> {
        let n = self.db.len() as f64;
        let half = self.rate as f64 / 2.0;
        if f1 < -half || f0 > half {
            return None;
        }
        // Bin k is centred on -half + k * bin_hz; the column takes the bins centred inside it
        let pos = |f: f64| (f + half) / self.bin_hz();
        let a = pos(f0).round().clamp(0.0, n) as usize;
        let b = pos(f1).round().clamp(0.0, n) as usize;
        let bin = |f: f64| pos(f).clamp(0.0, n - 1.0);
        if b <= a {
            // Bins wider than the column: interpolate at its centre
            let x = bin((f0 + f1) / 2.0);
            let i = x.floor() as usize;
            let j = (i + 1).min(self.db.len() - 1);
            let t = (x - i as f64) as f32;
            return Some(self.db[i] * (1.0 - t) + self.db[j] * t);
        }
        self.db[a..b.min(self.db.len())].iter().copied().reduce(f32::max)
    }

    /// The strongest bin between `lo` and `hi` Hz from the I/Q zero, leaving out `gap` Hz
    /// either side of zero (the DC blocker and LO leakage live there): (Hz, dB).
    pub fn strongest(&self, lo: f64, hi: f64, gap: f64) -> Option<(f64, f32)> {
        let half = self.rate as f64 / 2.0;
        let bw = self.bin_hz();
        self.db
            .iter()
            .enumerate()
            .map(|(k, &db)| (-half + k as f64 * bw, db))
            .filter(|(f, _)| *f >= lo && *f <= hi && f.abs() > gap)
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(f, db)| {
                // Between the bins, by the parabola through the three around it
                let k = ((f + half) / bw).round() as usize;
                let Some(&[a, b, c]) = k.checked_sub(1).and_then(|k| self.db.get(k..k + 3)).and_then(|s| s.first_chunk::<3>()) else {
                    return (f, db);
                };
                let bend = (a - 2.0 * b + c) as f64;
                (if bend < -0.01 { f + (0.5 * (a - c) as f64 / bend).clamp(-0.5, 0.5) * bw } else { f }, db)
            })
    }

    /// The typical (median) level: the noise floor, near enough.
    pub fn median_db(&self) -> f32 {
        let mut v = self.db.clone();
        v.sort_by(|a, b| a.total_cmp(b));
        v[v.len() / 2]
    }
}

/// The two input channels, as received (before the trims).
#[derive(Clone, Copy, Debug)]
pub struct Levels {
    /// Left (I) and right (Q) RMS, dBFS
    pub i_db: f32,
    pub q_db: f32,
    /// Correlation of left and right: near 0 for real I/Q (90 degrees apart), near +1 or -1
    /// when both carry the same signal (a mono input or cable)
    pub corr: f32,
}

impl Levels {
    /// A plain-language warning when the input cannot be I/Q.
    pub fn problem(&self) -> Option<&'static str> {
        if self.i_db < -100.0 && self.q_db < -100.0 {
            Some("no signal on either channel")
        } else if self.q_db < self.i_db - 20.0 {
            Some("right channel (Q) is silent: mono input or cable?")
        } else if self.i_db < self.q_db - 20.0 {
            Some("left channel (I) is silent: mono input or cable?")
        } else if self.corr.abs() > 0.7 {
            Some("left and right carry the same signal: mono input or cable?")
        } else {
            None
        }
    }
}

/// The finished spectrum, for the link between two PCs: the base reads it, the remote fills
/// it in (see remote.rs).
#[derive(Clone)]
pub struct Tap(Arc<Mutex<Shared>>);

impl Default for Tap {
    fn default() -> Self {
        Tap(Arc::new(Mutex::new(Shared::new())))
    }
}

impl Tap {
    pub fn spectrum(&self) -> Option<Arc<Spectrum>> {
        self.0.lock().unwrap().spectrum.clone()
    }

    pub fn put(&self, spectrum: Option<Spectrum>, status: &str, ok: bool) {
        let mut sh = self.0.lock().unwrap();
        sh.spectrum = spectrum.map(Arc::new);
        sh.status = status.to_string();
        sh.ok = ok;
    }
}

struct Shared {
    spectrum: Option<Arc<Spectrum>>,
    status: String,
    ok: bool,
    trims: Trims,
    levels: Option<Levels>,
    image: ImageInfo,
    /// Learn request from the UI: Some(true) start, Some(false) stop
    learn_req: Option<bool>,
    /// A new curve to save (Some(None): the saved one no longer applies)
    coef_update: Option<Option<ImageCoef>>,
    /// Last thing the learning did, for the UI
    image_note: String,
    /// The CW skimmer listens to the I/Q too
    skim: Option<crate::skimmer::Feed>,
    /// ... and what measures an RTL-SDR's drift
    drift: Option<crate::skimmer::Feed>,
    /// The display is zoomed in
    close: bool,
}

impl Shared {
    fn new() -> Self {
        Shared {
            spectrum: None,
            status: "I/Q off".into(),
            ok: false,
            trims: Trims { swap: false, gain: 1.0, phase_deg: 0.0, auto: true },
            levels: None,
            image: ImageInfo::default(),
            learn_req: None,
            coef_update: None,
            image_note: String::new(),
            skim: None,
            drift: None,
            close: false,
        }
    }
}

/// The capture / FFT worker.
pub struct IqMonitor {
    shared: Arc<Mutex<Shared>>,
    running: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Default for IqMonitor {
    fn default() -> Self {
        Self::new()
    }
}

impl IqMonitor {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(Mutex::new(Shared::new())),
            running: Arc::new(AtomicBool::new(false)),
            handle: None,
        }
    }

    /// Start (or restart) reading `source`, with a saved image correction if there is one
    /// (sound card only).
    pub fn start(
        &mut self,
        source: Source,
        trims: Trims,
        image: Option<ImageCoef>,
        ctx: egui::Context,
    ) {
        self.stop();
        let running = Arc::new(AtomicBool::new(true));
        self.running = Arc::clone(&running);
        {
            let mut sh = self.shared.lock().unwrap();
            sh.spectrum = None;
            sh.levels = None;
            sh.image = ImageInfo::default();
            sh.learn_req = None;
            sh.coef_update = None;
            sh.trims = trims;
            sh.ok = false;
            sh.status = "I/Q starting".into();
        }
        let shared = Arc::clone(&self.shared);
        self.handle = Some(thread::spawn(move || {
            if let Err(e) = run(source, image, &shared, &running, &ctx) {
                let mut sh = shared.lock().unwrap();
                sh.ok = false;
                sh.status = format!("I/Q: {}", e);
                ctx.request_repaint();
            }
        }));
    }

    pub fn stop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let mut sh = self.shared.lock().unwrap();
        sh.spectrum = None;
        sh.levels = None;
        sh.ok = false;
        sh.status = "I/Q off".into();
    }

    pub fn is_running(&self) -> bool {
        self.handle.is_some()
    }

    pub fn tap(&self) -> Tap {
        Tap(Arc::clone(&self.shared))
    }

    pub fn set_skimmer(&self, feed: Option<crate::skimmer::Feed>) {
        self.shared.lock().unwrap().skim = feed;
    }

    pub fn set_drift_meter(&self, feed: Option<crate::skimmer::Feed>) {
        self.shared.lock().unwrap().drift = feed;
    }

    /// Half the span on screen
    pub fn set_span(&self, half_hz: i64) {
        self.shared.lock().unwrap().close = half_hz <= FINE_SPAN_HZ;
    }

    pub fn set_trims(&self, trims: Trims) {
        self.shared.lock().unwrap().trims = trims;
    }

    pub fn spectrum(&self) -> Option<Arc<Spectrum>> {
        self.shared.lock().unwrap().spectrum.clone()
    }

    /// Image correction: learning or not, and how much it removes.
    pub fn image(&self) -> ImageInfo {
        self.shared.lock().unwrap().image
    }

    /// What the last learning run did ("" if nothing yet).
    pub fn image_note(&self) -> String {
        self.shared.lock().unwrap().image_note.clone()
    }

    /// Start learning the image correction (it stops by itself), or stop it now.
    pub fn learn(&self, on: bool) {
        self.shared.lock().unwrap().learn_req = Some(on);
    }

    /// A correction to save: Some(Some(curve)) learned, Some(None) the saved one is void.
    pub fn take_coef_update(&self) -> Option<Option<ImageCoef>> {
        self.shared.lock().unwrap().coef_update.take()
    }

    pub fn levels(&self) -> Option<Levels> {
        self.shared.lock().unwrap().levels
    }

    /// (status text, working)
    pub fn status(&self) -> (String, bool) {
        let sh = self.shared.lock().unwrap();
        (sh.status.clone(), sh.ok)
    }
}

impl Drop for IqMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Pick the device and an input format with at least two channels.
fn open_device(name: &str, rate: u32) -> Result<(cpal::Device, cpal::SupportedStreamConfig), String> {
    let host = cpal::default_host();
    let device = if name.is_empty() {
        host.default_input_device()
    } else {
        host.input_devices()
            .map_err(|e| e.to_string())?
            .find(|d| d.name().map(|n| n == name).unwrap_or(false))
    }
    .ok_or_else(|| format!("sound card \"{}\" not found", name))?;

    let config = if rate == 0 {
        device.default_input_config().map_err(|e| e.to_string())?
    } else {
        device
            .supported_input_configs()
            .map_err(|e| e.to_string())?
            .filter(|c| c.channels() >= 2)
            .find(|c| c.min_sample_rate().0 <= rate && rate <= c.max_sample_rate().0)
            .map(|c| c.with_sample_rate(cpal::SampleRate(rate)))
            .ok_or_else(|| {
                format!(
                    "{} Hz stereo not offered (set the input's format in Windows Sound settings, \
                     or choose Device default)",
                    rate
                )
            })?
    };
    if config.channels() < 2 {
        return Err("the input is mono; I/Q needs a stereo (line) input".into());
    }
    Ok((device, config))
}

/// Build an input stream that sends (I, Q) pairs, as f32, in blocks (the first two channels;
/// a mono input's only one twice).
pub fn build_stream(
    device: &cpal::Device,
    config: &cpal::SupportedStreamConfig,
    tx: mpsc::SyncSender<Vec<f32>>,
) -> Result<cpal::Stream, String> {
    let ch = config.channels() as usize;
    let sc: cpal::StreamConfig = config.config();
    let err = |e: cpal::StreamError| eprintln!("I/Q stream error: {}", e);

    macro_rules! stream {
        ($t:ty, $conv:expr) => {{
            let tx = tx.clone();
            device.build_input_stream(
                &sc,
                move |data: &[$t], _: &cpal::InputCallbackInfo| {
                    let mut out = Vec::with_capacity(data.len() / ch * 2);
                    for frame in data.chunks_exact(ch) {
                        out.push($conv(frame[0]));
                        out.push($conv(frame[(ch > 1) as usize]));
                    }
                    let _ = tx.try_send(out);
                },
                err,
                None,
            )
        }};
    }

    use cpal::SampleFormat as F;
    let s = match config.sample_format() {
        F::F32 => stream!(f32, |v: f32| v),
        F::I16 => stream!(i16, |v: i16| v as f32 / 32_768.0),
        F::I32 => stream!(i32, |v: i32| v as f32 / 2_147_483_648.0),
        F::U16 => stream!(u16, |v: u16| (v as f32 - 32_768.0) / 32_768.0),
        f => return Err(format!("sample format {:?} not supported", f)),
    };
    s.map_err(|e| e.to_string())
}

/// 4-term Blackman-Harris window (low leakage, so weak signals near strong ones show).
fn window(n: usize) -> Vec<f32> {
    let (a0, a1, a2, a3) = (0.35875, 0.48829, 0.14128, 0.01168);
    (0..n)
        .map(|i| {
            let x = 2.0 * std::f64::consts::PI * i as f64 / n as f64;
            (a0 - a1 * x.cos() + a2 * (2.0 * x).cos() - a3 * (3.0 * x).cos()) as f32
        })
        .collect()
}

/// Automatic image rejection, per frequency.
///
/// With imperfect I/Q (gain or phase mismatch, or one channel sampled a little later than the
/// other) each FFT bin picks up a copy of its mirror bin: X(f) = S(f) + B(f)·S*(-f). Real
/// signals are "circular", so a bin is uncorrelated with its mirror; any correlation comes
/// from B. Wherever a strong signal sits on one side, B on the other side can be read off
/// directly. Those readings are fitted with a smooth curve across the band (B changes slowly
/// with frequency) and the fitted B is used everywhere: Y(f) = X(f) - B(f)·X*(-f).
///
/// It learns only when asked, and stops by itself once the curve stops changing. The curve
/// belongs to the sound card and the radio, not the band, so it can be saved and reused.
struct ImageCanceller {
    n: usize,
    rate: u32,
    bin_hz: f32,
    /// Correction per bin from the curve (FFT order: 0..+rate/2, then -rate/2..0)
    w: Vec<Complex32>,
    /// Latest reading per bin, how much it is trusted (decays when not refreshed), and how
    /// far over the noise its signal was (fit weight)
    est: Vec<Complex32>,
    conf: Vec<f32>,
    snr: Vec<f32>,
    /// Averaged power per bin, after correction
    pw: Vec<f32>,
    /// The fitted curve: B(u) = c0 + c1·u + c2·u² + ..., u = f / (rate/2). Empty: none yet.
    coef: Vec<Complex32>,
    learning: bool,
    learn_frames: u64,
    /// Fits in a row that hardly changed the correction
    stable: u32,
    /// Separate places (signals) the curve was fitted from
    places: usize,
    event: Option<ImageEvent>,
}

/// What the learning did, for the app to save.
#[derive(Clone, Debug, PartialEq)]
pub enum ImageEvent {
    /// Finished: the curve to keep, as (sample rate, coefficients)
    Learned(ImageCoef),
    /// Nothing strong enough to learn from within the time allowed
    GaveUp,
    /// The manual trims changed, so the saved curve no longer applies
    Cleared,
}

/// A learned image correction: the sample rate it is for, and its curve coefficients.
pub type ImageCoef = (u32, Vec<[f32; 2]>);

/// A side counts as strong this far over the noise (power ratio, 15 dB) ...
const STRONG_OVER_NOISE: f32 = 30.0;
/// ... and this far over its mirror (10 dB).
const STRONG_OVER_MIRROR: f32 = 10.0;
/// Readings per bin are smoothed with this weight; trust decays by CONF_DECAY each frame.
const EST_ALPHA: f32 = 0.25;
const CONF_DECAY: f32 = 0.998;
const CONF_MAX: f32 = 40.0;
/// Bins this close to the centre are left out (DC blocker, LO leakage, hum).
const CENTRE_GAP_HZ: f32 = 150.0;
/// Largest correction allowed (|B| = 1 means the image is as strong as the signal).
const W_MAX: f32 = 1.5;
/// Learning stops when this many fits in a row change the correction by less than
/// STABLE_DELTA (about -50 dB), after at least LEARN_MIN_S; with fewer than three signals to
/// learn from it keeps going until LEARN_FEW_S; it always stops at LEARN_MAX_S.
const STABLE_FITS: u32 = 8;
const STABLE_DELTA: f32 = 0.003;
const LEARN_MIN_S: f32 = 3.0;
const LEARN_FEW_S: f32 = 20.0;
const LEARN_MAX_S: f32 = 60.0;

impl ImageCanceller {
    fn new(n: usize, rate: u32) -> Self {
        let z = Complex32::new(0.0, 0.0);
        Self {
            n,
            rate,
            bin_hz: rate as f32 / n as f32,
            w: vec![z; n],
            est: vec![z; n],
            conf: vec![0.0; n],
            snr: vec![0.0; n],
            pw: vec![0.0; n],
            coef: Vec::new(),
            learning: false,
            learn_frames: 0,
            stable: 0,
            places: 0,
            event: None,
        }
    }

    /// Forget everything, including the curve.
    fn reset(&mut self) {
        let had = !self.coef.is_empty() || self.learning;
        *self = Self::new(self.n, self.rate);
        if had {
            self.event = Some(ImageEvent::Cleared);
        }
    }

    fn start_learning(&mut self) {
        let z = Complex32::new(0.0, 0.0);
        self.est.iter_mut().for_each(|e| *e = z);
        self.conf.iter_mut().for_each(|c| *c = 0.0);
        self.snr.iter_mut().for_each(|s| *s = 0.0);
        self.learning = true;
        self.learn_frames = 0;
        self.stable = 0;
        self.places = 0;
    }

    fn stop_learning(&mut self) {
        self.learning = false;
    }

    /// Use a saved curve (ignored if it was learned at another sample rate).
    fn set_coef(&mut self, saved: &ImageCoef) {
        if saved.0 != self.rate || saved.1.is_empty() {
            return;
        }
        self.coef = saved.1.iter().map(|c| Complex32::new(c[0], c[1])).collect();
        self.fill_from_coef();
    }

    fn saved(&self) -> ImageCoef {
        (self.rate, self.coef.iter().map(|c| [c.re, c.im]).collect())
    }

    fn frames_per_s(&self) -> f32 {
        self.rate as f32 / (self.n / 2) as f32
    }

    fn learn_secs(&self) -> f32 {
        self.learn_frames as f32 / self.frames_per_s()
    }

    /// Signed frequency of FFT bin `k`, Hz.
    fn freq(&self, k: usize) -> f32 {
        let k = if k < self.n / 2 { k as f32 } else { k as f32 - self.n as f32 };
        k * self.bin_hz
    }

    /// Correct the spectrum `x` into `y`, and learn from the result if learning.
    fn process(&mut self, x: &[Complex32], y: &mut [Complex32]) {
        let n = self.n;
        let h = n / 2;
        y[0] = x[0];
        y[h] = x[h];
        for k in 1..n {
            if k != h {
                y[k] = x[k] - self.w[k] * x[n - k].conj();
            }
        }
        if self.learning {
            self.learn(y);
        }
    }

    fn learn(&mut self, y: &[Complex32]) {
        let n = self.n;
        let h = n / 2;
        let first = self.learn_frames == 0;
        for k in 0..n {
            let p = y[k].norm_sqr();
            self.pw[k] = if first { p } else { self.pw[k] + (p - self.pw[k]) * 0.2 };
        }
        self.learn_frames += 1;

        let mut sorted = self.pw.clone();
        let mid = sorted.len() / 2;
        let noise = *sorted.select_nth_unstable_by(mid, |a, b| a.total_cmp(b)).1;

        for c in self.conf.iter_mut() {
            *c *= CONF_DECAY;
        }
        let gap_bins = (CENTRE_GAP_HZ / self.bin_hz).ceil() as usize;
        for k in gap_bins.max(1)..h {
            let m = n - k;
            for (s, t) in [(k, m), (m, k)] {
                // s strong, t its mirror: read B at t
                let (ps, pt) = (self.pw[s], self.pw[t]);
                if ps > STRONG_OVER_NOISE * noise && ps > STRONG_OVER_MIRROR * pt {
                    let ys2 = y[s].norm_sqr();
                    if ys2 <= 0.0 {
                        continue;
                    }
                    let reading = self.w[t] + y[s] * y[t] / ys2;
                    self.est[t] = if self.conf[t] < 0.05 {
                        reading
                    } else {
                        self.est[t] + (reading - self.est[t]) * EST_ALPHA
                    };
                    self.conf[t] = (self.conf[t] + 1.0).min(CONF_MAX);
                    self.snr[t] = (ps / noise.max(1e-30)).min(1e6);
                }
            }
        }
        if self.learn_frames % 4 != 0 {
            return;
        }
        let before: Vec<Complex32> = self.w.iter().step_by(16).copied().collect();
        let had_curve = !self.coef.is_empty();
        if self.fit() {
            let delta = self
                .w
                .iter()
                .step_by(16)
                .zip(&before)
                .map(|(a, b)| (a - b).norm())
                .sum::<f32>()
                / before.len() as f32;
            self.stable = if had_curve && delta < STABLE_DELTA { self.stable + 1 } else { 0 };
        }
        let secs = self.learn_secs();
        let settled = self.stable >= STABLE_FITS
            && secs >= LEARN_MIN_S
            && (self.places >= 3 || secs >= LEARN_FEW_S);
        if settled || secs >= LEARN_MAX_S {
            self.learning = false;
            self.event = Some(if self.coef.is_empty() {
                ImageEvent::GaveUp
            } else {
                ImageEvent::Learned(self.saved())
            });
        }
    }

    /// Fit B(u) = c0 + c1·u + c2·u² + c3·u³ (u = f / (rate/2)) to the trusted readings,
    /// using as many terms as their spread supports, and fill in every bin from it.
    /// False if there was nothing to fit.
    fn fit(&mut self) -> bool {
        let half = self.bin_hz * self.n as f32 / 2.0;
        let pts: Vec<(f64, f64, Complex32)> = (0..self.n)
            .filter(|&k| self.conf[k] > 1.0)
            .map(|k| {
                // Readings next to a strong signal's peak are cleaner than its skirts
                let w = self.conf[k] as f64 * (self.snr[k] as f64).sqrt();
                ((self.freq(k) / half) as f64, w, self.est[k])
            })
            .collect();
        if pts.is_empty() {
            return false;
        }
        let (lo, hi) = pts
            .iter()
            .fold((f64::MAX, f64::MIN), |(lo, hi), p| (lo.min(p.0), hi.max(p.0)));
        let spread = hi - lo;
        // Separate places the readings come from (a signal covers a few neighbouring bins):
        // no more curve terms than that, or the fit swings wildly between them
        let mut us: Vec<f64> = pts.iter().map(|p| p.0).collect();
        us.sort_by(|a, b| a.total_cmp(b));
        self.places = 1 + us.windows(2).filter(|w| w[1] - w[0] > 0.02).count();
        let mut terms = if spread < 0.05 {
            1
        } else if spread < 0.3 {
            2
        } else if spread < 0.8 {
            3
        } else {
            4
        }
        .min(self.places);
        self.coef = loop {
            if let Some(c) = weighted_poly_fit(&pts, terms) {
                break c;
            }
            if terms == 1 {
                return false;
            }
            terms -= 1;
        };
        self.fill_from_coef();
        true
    }

    fn fill_from_coef(&mut self) {
        let half = self.bin_hz * self.n as f32 / 2.0;
        for k in 0..self.n {
            if k == 0 || k == self.n / 2 {
                continue;
            }
            let u = (self.freq(k) / half) as f64;
            let mut v = Complex32::new(0.0, 0.0);
            let mut up = 1.0f64;
            for c in &self.coef {
                v += *c * up as f32;
                up *= u;
            }
            let mag = v.norm();
            self.w[k] = if mag > W_MAX { v * (W_MAX / mag) } else { v };
        }
    }

    /// Typical leakage being cancelled, dB (image level relative to the signal), once there
    /// is a curve.
    fn leakage_db(&self) -> Option<f32> {
        if self.coef.is_empty() {
            return None;
        }
        let mut m: Vec<f32> = self.w.iter().map(|w| w.norm()).collect();
        let mid = m.len() / 2;
        let v = *m.select_nth_unstable_by(mid, |a, b| a.total_cmp(b)).1;
        Some(20.0 * (v + 1e-6).log10())
    }

    fn info(&self) -> ImageInfo {
        ImageInfo {
            learning: self.learning,
            secs: self.learn_secs(),
            places: self.places,
            leakage_db: self.leakage_db(),
        }
    }
}

/// The image canceller's state, for the UI.
#[derive(Clone, Copy, Debug, Default)]
pub struct ImageInfo {
    pub learning: bool,
    /// Seconds spent learning so far
    pub secs: f32,
    /// Signals it has learned from
    pub places: usize,
    /// Typical leakage the curve removes, dB (None: no curve)
    pub leakage_db: Option<f32>,
}

/// Weighted least squares of complex values on real powers of u: coefficients c0.. for
/// `terms` terms, or None if the system is singular.
fn weighted_poly_fit(pts: &[(f64, f64, Complex32)], terms: usize) -> Option<Vec<Complex32>> {
    let t = terms;
    let mut a = vec![vec![0f64; t]; t];
    let mut br = vec![0f64; t];
    let mut bi = vec![0f64; t];
    for &(u, w, v) in pts {
        let mut pw = vec![1f64; t];
        for j in 1..t {
            pw[j] = pw[j - 1] * u;
        }
        for r in 0..t {
            for c in 0..t {
                a[r][c] += w * pw[r] * pw[c];
            }
            br[r] += w * pw[r] * v.re as f64;
            bi[r] += w * pw[r] * v.im as f64;
        }
    }
    // Gaussian elimination with partial pivoting, both right-hand sides at once
    for col in 0..t {
        let piv = (col..t).max_by(|&i, &j| a[i][col].abs().total_cmp(&a[j][col].abs()))?;
        if a[piv][col].abs() < 1e-9 {
            return None;
        }
        a.swap(col, piv);
        br.swap(col, piv);
        bi.swap(col, piv);
        for r in 0..t {
            if r != col {
                let f = a[r][col] / a[col][col];
                for c in col..t {
                    a[r][c] -= f * a[col][c];
                }
                br[r] -= f * br[col];
                bi[r] -= f * bi[col];
            }
        }
    }
    Some(
        (0..t)
            .map(|r| Complex32::new((br[r] / a[r][r]) as f32, (bi[r] / a[r][r]) as f32))
            .collect(),
    )
}

/// From (I, Q) sample pairs to spectra: DC removal, swap / gain / phase trims, windowed FFT,
/// automatic image rejection, averaging.
pub struct Processor {
    rate: u32,
    n: usize,
    hop: usize,
    fft: Arc<dyn rustfft::Fft<f32>>,
    win: Vec<f32>,
    norm: f32,
    buf: Vec<Complex32>,
    work: Vec<Complex32>,
    /// The larger transform for the zoomed display, when it is on
    fine: Option<Arc<dyn rustfft::Fft<f32>>>,
    out: Vec<Complex32>,
    avg: Vec<f32>,
    have_avg: bool,
    mi: f32,
    mq: f32,
    dc_alpha: f32,
    trims: Option<Trims>,
    canceller: ImageCanceller,
    /// The samples as corrected, for the CW skimmer when it listens. With their own DC
    /// removal: the one above follows within a tenth of a second, which takes the keying
    /// off a signal in the very middle. `copy_dc`: how fast (0: there is none to remove)
    copy: Option<Vec<Complex32>>,
    copy_dc: f32,
    slow: (f32, f32),
    // Channel statistics (after DC removal, before the trims)
    sii: f64,
    sqq: f64,
    siq: f64,
    cnt: usize,
}

impl Processor {
    /// A processor for `rate`, starting with `trims` and a saved image correction.
    pub fn new(rate: u32, trims: Trims, image: Option<&ImageCoef>) -> Self {
        let n = fft_size(rate);
        let mut canceller = ImageCanceller::new(n, rate);
        if let Some(c) = image {
            canceller.set_coef(c);
        }
        let win = window(n);
        let wsum: f32 = win.iter().sum();
        let z = Complex32::new(0.0, 0.0);
        Self {
            rate,
            n,
            hop: n / 2,
            fft: FftPlanner::<f32>::new().plan_fft_forward(n),
            win,
            norm: 1.0 / (wsum * wsum),
            buf: Vec::with_capacity(n * 2),
            work: vec![z; n],
            fine: None,
            out: vec![z; n],
            avg: vec![0.0; n],
            have_avg: false,
            mi: 0.0,
            mq: 0.0,
            dc_alpha: 1.0 / (rate as f32 * 0.1),
            trims: Some(trims),
            canceller,
            copy: None,
            copy_dc: 1.0 / (rate as f32 * 4.0),
            slow: (0.0, 0.0),
            sii: 0.0,
            sqq: 0.0,
            siq: 0.0,
            cnt: 0,
        }
    }

    /// More points for the zoomed display, or not
    pub fn set_fine(&mut self, on: bool) {
        if on != self.fine.is_some() {
            self.fine = on.then(|| FftPlanner::<f32>::new().plan_fft_forward(self.n * FINE));
            self.have_avg = false;
        }
    }

    /// Interleaved (I, Q) samples in; `on_spectrum` gets each new spectrum (dBFS per bin,
    /// lowest frequency first).
    pub fn push(&mut self, block: &[f32], trims: Trims, mut on_spectrum: impl FnMut(Vec<f32>)) {
        // Different trims change what the canceller has learned: start it again
        let manual = |t: &Trims| (t.swap, t.gain, t.phase_deg);
        if self.trims.as_ref().map(manual) != Some(manual(&trims)) {
            self.canceller.reset();
        }
        self.trims = Some(trims);
        let (sin_p, cos_p) = trims.phase_deg.to_radians().sin_cos();
        for pair in block.chunks_exact(2) {
            let (mut i, mut q) = (pair[0], pair[1]);
            if let Some(c) = &mut self.copy {
                self.slow.0 += (i - self.slow.0) * self.copy_dc;
                self.slow.1 += (q - self.slow.1) * self.copy_dc;
                let (mut i, mut q) = (i - self.slow.0, q - self.slow.1);
                if trims.swap {
                    std::mem::swap(&mut i, &mut q);
                }
                c.push(Complex32::new(i, (q * trims.gain - i * sin_p) / cos_p));
            }
            self.mi += (i - self.mi) * self.dc_alpha;
            self.mq += (q - self.mq) * self.dc_alpha;
            i -= self.mi;
            q -= self.mq;
            self.sii += (i * i) as f64;
            self.sqq += (q * q) as f64;
            self.siq += (i * q) as f64;
            self.cnt += 1;
            if trims.swap {
                std::mem::swap(&mut i, &mut q);
            }
            let q = (q * trims.gain - i * sin_p) / cos_p;
            self.buf.push(Complex32::new(i, q));
        }

        let n = self.n;
        while self.buf.len() >= n {
            // (the image canceller works bin by bin, at its own size)
            let fine = self.fine.as_ref().filter(|_| !(trims.auto || self.canceller.learning));
            let points = if fine.is_some() { n * FINE } else { n };
            self.work.clear();
            self.work.extend(self.buf.iter().zip(&self.win).map(|(s, w)| s * w));
            self.work.resize(points, Complex32::new(0.0, 0.0));
            self.buf.drain(..self.hop);
            fine.unwrap_or(&self.fft).process(&mut self.work);
            if self.avg.len() != points {
                self.avg = vec![0.0; points];
                self.have_avg = false;
            }
            let n = points;
            let spec: &[Complex32] = if trims.auto || self.canceller.learning {
                self.canceller.process(&self.work, &mut self.out);
                &self.out
            } else {
                &self.work
            };
            // FFT order is 0..+rate/2 then -rate/2..0: shift so bin 0 is -rate/2
            for k in 0..n {
                let p = spec[(k + n / 2) % n].norm_sqr() * self.norm;
                self.avg[k] = if self.have_avg { self.avg[k] + (p - self.avg[k]) * AVG_ALPHA } else { p };
            }
            self.have_avg = true;
            on_spectrum(self.avg.iter().map(|p| 10.0 * (p + 1e-20).log10()).collect());
        }
    }

    /// Channel levels once `LEVEL_WINDOW_S` of audio has been seen (then counting again).
    pub fn take_levels(&mut self) -> Option<Levels> {
        if self.cnt < (self.rate as f32 * LEVEL_WINDOW_S) as usize {
            return None;
        }
        let cnt = self.cnt as f64;
        let db = |v: f64| (10.0 * (v / cnt + 1e-20).log10()) as f32;
        let lv = Levels {
            i_db: db(self.sii),
            q_db: db(self.sqq),
            corr: (self.siq / (self.sii * self.sqq).sqrt().max(1e-30)) as f32,
        };
        (self.sii, self.sqq, self.siq, self.cnt) = (0.0, 0.0, 0.0, 0);
        Some(lv)
    }

    pub fn start_learning(&mut self) {
        self.canceller.start_learning();
    }

    pub fn stop_learning(&mut self) {
        self.canceller.stop_learning();
    }

    pub fn image_info(&self) -> ImageInfo {
        self.canceller.info()
    }

    /// What learning has done since last asked (finished, gave up, or cleared).
    pub fn take_image_event(&mut self) -> Option<ImageEvent> {
        self.canceller.event.take()
    }
}

/// Where the I/Q samples come from.
#[derive(Clone, Debug)]
pub enum Source {
    /// A stereo sound-card input ("" = the default) at a rate (0 = the device's own)
    Sound { device: String, rate: u32 },
    /// An RTL-SDR on the radio's IF output, through rtl_tcp
    Rtl(rtl::Params),
    /// The FT-710's own scope over USB (the radio's state says when it is transmitting)
    /// and how many frames to average
    Ft710(Arc<Mutex<crate::comms::RigState>>, Arc<AtomicU32>),
    /// The base's spectrum, put in through `Tap` by the link to it
    Remote,
}

/// The FT-710's scope: its spectra are shown as they come, with no I/Q to process.
fn run_ft710(
    rig: &Arc<Mutex<crate::comms::RigState>>,
    avg: &AtomicU32,
    shared: &Arc<Mutex<Shared>>,
    running: &AtomicBool,
    ctx: &egui::Context,
) -> Result<(), String> {
    let mut slow = crate::ft710::Smoother::default();
    let is_tx = || rig.lock().map_or(false, |st| st.connected && st.is_tx);
    crate::ft710::run(running, is_tx, |ev| {
        let mut sh = shared.lock().unwrap();
        match ev {
            crate::ft710::Event::Status(msg, ok) => {
                sh.status = msg;
                sh.ok = ok;
            }
            crate::ft710::Event::Frame(f) => {
                // Every frame eases the trace along; a waterfall line (a new `seq`) comes
                // once in so many
                slow.add(&f, avg.load(Ordering::Relaxed));
                sh.spectrum = Some(Arc::new(Spectrum {
                    db: slow.db.clone(),
                    rate: f.width_hz as u32,
                    seq: slow.lines,
                    center_hz: Some(f.center_hz),
                }));
            }
        }
        drop(sh);
        ctx.request_repaint();
    })
}

fn run(
    source: Source,
    image: Option<ImageCoef>,
    shared: &Arc<Mutex<Shared>>,
    running: &Arc<AtomicBool>,
    ctx: &egui::Context,
) -> Result<(), String> {
    if let Source::Ft710(rig, avg) = &source {
        return run_ft710(rig, avg, shared, running, ctx);
    }
    if let Source::Remote = &source {
        shared.lock().unwrap().status = "Waiting for the base".into();
        while running.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(50));
        }
        return Ok(());
    }
    let (tx, rx) = mpsc::sync_channel::<Vec<f32>>(64);
    // Keeps the capture alive (the sound-card stream, or the rtl_tcp reader thread)
    let _keep: Box<dyn std::any::Any>;
    let (rate, dev_label, is_sound) = match &source {
        Source::Sound { device, rate } => {
            let (device, config) = open_device(device, *rate)?;
            let rate = config.sample_rate().0;
            let stream = build_stream(&device, &config, tx)?;
            stream.play().map_err(|e| e.to_string())?;
            _keep = Box::new(stream);
            (rate, device.name().unwrap_or_else(|_| "sound card".into()), true)
        }
        Source::Rtl(p) => {
            // Connects (starting rtl_tcp if need be) and reconnects by itself
            let reader = rtl::start(p, tx, Arc::clone(running), Arc::clone(shared), ctx.clone());
            _keep = Box::new(reader);
            (rtl::OUT_RATE, format!("RTL-SDR {}", p.addr), false)
        }
        Source::Ft710(..) | Source::Remote => unreachable!("handled above"),
    };
    let image = if is_sound { image } else { None };

    let trims = shared.lock().unwrap().trims;
    let mut proc = Processor::new(rate, trims, image.as_ref());
    if !is_sound {
        // (the dongle's own DC is filtered out before)
        proc.copy_dc = 0.0;
        // ... and a carrier in the very middle (WWV, put right) is not to be taken for it
        proc.dc_alpha = 0.0;
    }
    let mut seq = 0u64;
    let mut got_audio = false;
    let status_ok = format!("I/Q: {} {} Hz", dev_label, rate);

    if is_sound {
        let mut sh = shared.lock().unwrap();
        sh.status = format!("I/Q: {} {} Hz, waiting for audio", dev_label, rate);
    }

    while running.load(Ordering::SeqCst) {
        let block = match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(b) => b,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // (The RTL reader reports its own connection state)
                if got_audio && is_sound {
                    let mut sh = shared.lock().unwrap();
                    sh.ok = false;
                    sh.status = format!("I/Q: {} stopped sending audio", dev_label);
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if running.load(Ordering::SeqCst) {
                    return Err(format!("{} stopped", dev_label));
                }
                break;
            }
        };
        {
            // Data again (first time, or after an RTL reconnect)
            let mut sh = shared.lock().unwrap();
            if !got_audio || (!is_sound && !sh.ok) {
                got_audio = true;
                sh.ok = true;
                sh.status = status_ok.clone();
            }
        }
        let (trims, req, skim, drift, close) = {
            let mut sh = shared.lock().unwrap();
            (sh.trims, sh.learn_req.take(), sh.skim.clone(), sh.drift.clone(), sh.close)
        };
        match req {
            Some(true) => proc.start_learning(),
            Some(false) => proc.stop_learning(),
            None => {}
        }
        let mut latest = None;
        proc.set_fine(close && !is_sound);
        proc.copy = (skim.is_some() || drift.is_some()).then(Vec::new);
        proc.push(&block, trims, |db| latest = Some(db));
        if let Some(samples) = proc.copy.take() {
            if let Some(feed) = drift {
                feed.send(samples.clone(), rate);
            }
            if let Some(feed) = skim {
                feed.send(samples, rate);
            }
        }

        let levels = proc.take_levels();
        let event = proc.take_image_event();
        let mut sh = shared.lock().unwrap();
        sh.image = proc.image_info();
        match event {
            Some(ImageEvent::Learned(c)) => {
                sh.image_note = format!(
                    "Learned from {} signal{}: images reduced by about {:.0} dB.",
                    sh.image.places,
                    if sh.image.places == 1 { "" } else { "s" },
                    -sh.image.leakage_db.unwrap_or(0.0)
                );
                sh.coef_update = Some(Some(c));
            }
            Some(ImageEvent::GaveUp) => {
                sh.image_note =
                    "No signal strong enough to learn from. Try again on a busy band.".into();
            }
            Some(ImageEvent::Cleared) => {
                sh.image_note = "Swap / gain / phase changed: learn the image again.".into();
                sh.coef_update = Some(None);
            }
            None => {}
        }
        if let Some(lv) = levels.filter(|_| is_sound) {
            sh.levels = Some(lv);
            match lv.problem() {
                Some(p) => {
                    sh.ok = false;
                    sh.status = format!("I/Q: {}", p);
                }
                None => {
                    sh.ok = true;
                    sh.status = status_ok.clone();
                }
            }
        }
        if let Some(db) = latest {
            seq += 1;
            sh.spectrum = Some(Arc::new(Spectrum { db, rate, seq, center_hz: None }));
            drop(sh);
            ctx.request_repaint();
        }
    }
    Ok(())
}

/// RTL-SDR input through rtl_tcp: the dongle samples the radio's IF output, and this turns
/// that into I/Q centred on the IF at `OUT_RATE`, like a sound card's.
///
/// The dongle is tuned `SHIFT_HZ` above the IF, so its own DC spike sits away from the
/// signals; the samples are moved back down by that much, low-pass filtered and taken
/// every `DECIM`th (the spike is filtered out with everything else outside the band).
pub mod rtl {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpStream, ToSocketAddrs};

    /// Dongle sample rate
    pub const IN_RATE: u32 = 1_024_000;
    /// Decimation: 1.024 MS/s down to 256 kHz (wide enough for the 200 kHz span)
    pub const DECIM: usize = 4;
    pub const OUT_RATE: u32 = IN_RATE / DECIM as u32;
    /// How far above the IF the dongle is tuned (a 128th fraction of IN_RATE, 25/128, so
    /// the mixer is an exact 128-step table)
    pub const SHIFT_HZ: u32 = IN_RATE / 128 * 25;
    /// Low-pass filter length (taps) and cutoff before decimating
    const TAPS: usize = 127;
    const CUTOFF_HZ: f64 = 125_000.0;

    /// Settings for the rtl_tcp connection.
    #[derive(Clone, Debug)]
    pub struct Params {
        /// host:port of rtl_tcp
        pub addr: String,
        /// The radio's IF centre, Hz
        pub if_hz: u32,
        /// 0 off, 1 I branch, 2 Q branch
        pub direct: u8,
        /// The RTL2832's AGC
        pub agc: bool,
        /// Whether (and with what) to start rtl_tcp when nothing is listening
        pub launch: Launch,
    }

    /// Starting rtl_tcp when it is not running (on this PC only).
    #[derive(Clone, Debug)]
    pub enum Launch {
        /// Never: it is started by hand, or runs on another PC
        Off,
        /// This rtl_tcp.exe
        Exe(std::path::PathBuf),
        /// Wanted, but no rtl_tcp.exe was found
        NotFound,
    }

    /// Where to look for rtl_tcp.exe when no path is set: an rtl-sdr folder beside the
    /// program, beside the program, and the same two in the working folder.
    pub fn find_rtl_tcp(path: &str) -> Option<std::path::PathBuf> {
        rtl_tcp_candidates(path).into_iter().find(|p| p.is_file())
    }

    /// Every place find_rtl_tcp looks, in order (for "not found" messages).
    pub fn rtl_tcp_candidates(path: &str) -> Vec<std::path::PathBuf> {
        let path = path.trim();
        if !path.is_empty() {
            return vec![std::path::PathBuf::from(path)];
        }
        let mut dirs = Vec::new();
        if let Some(d) = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.to_path_buf())) {
            dirs.push(d);
        }
        if let Ok(d) = std::env::current_dir() {
            if !dirs.contains(&d) {
                dirs.push(d);
            }
        }
        let name = crate::platform::RTL_TCP_NAME;
        #[cfg_attr(windows, allow(unused_mut))]
        let mut found: Vec<std::path::PathBuf> = dirs
            .iter()
            .flat_map(|d| [d.join("rtl-sdr").join(name), d.join(name)])
            .collect();
        // Linux: the distro's rtl-sdr package puts rtl_tcp on the PATH
        #[cfg(not(windows))]
        if let Some(path) = std::env::var_os("PATH") {
            for d in std::env::split_paths(&path) {
                let p = d.join(name);
                if !found.contains(&p) {
                    found.push(p);
                }
            }
        }
        found
    }

    /// (host, port) of a host:port address, if the host is this PC.
    fn local_host_port(addr: &str) -> Option<(String, String)> {
        let (host, port) = addr.rsplit_once(':')?;
        let host = match host.trim_matches(|c| c == '[' || c == ']') {
            "127.0.0.1" | "localhost" => "127.0.0.1",
            "::1" => "::1",
            _ => return None,
        };
        Some((host.to_string(), port.to_string()))
    }

    /// Start rtl_tcp with no console window.
    fn launch(exe: &std::path::Path, host: &str, port: &str) -> std::io::Result<std::process::Child> {
        let mut c = std::process::Command::new(exe);
        c.args(["-a", host, "-p", port])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if let Some(dir) = exe.parent() {
            c.current_dir(dir);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            c.creation_flags(CREATE_NO_WINDOW);
        }
        c.spawn()
    }

    /// One rtl_tcp command: a byte, then a 32-bit big-endian value.
    fn cmd(s: &mut TcpStream, c: u8, v: u32) -> std::io::Result<()> {
        let mut b = [0u8; 5];
        b[0] = c;
        b[1..].copy_from_slice(&v.to_be_bytes());
        s.write_all(&b)
    }

    /// The reader thread; stops when `running` goes false or the server goes away.
    pub struct Reader {
        handle: Option<JoinHandle<()>>,
        stop: Arc<AtomicBool>,
    }

    impl Drop for Reader {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    /// Connect to rtl_tcp and set the dongle up.
    fn connect(p: &Params) -> Result<TcpStream, String> {
        let addr = p
            .addr
            .to_socket_addrs()
            .map_err(|e| format!("rtl_tcp address {}: {}", p.addr, e))?
            .next()
            .ok_or_else(|| format!("rtl_tcp address {}: not found", p.addr))?;
        let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(2))
            .map_err(|_| format!("cannot reach rtl_tcp at {}", p.addr))?;
        s.set_read_timeout(Some(Duration::from_millis(500))).ok();
        s.set_nodelay(true).ok();
        // 12-byte greeting: "RTL0", tuner type, gain count
        let mut hello = [0u8; 12];
        s.read_exact(&mut hello)
            .map_err(|e| format!("rtl_tcp at {} sent no greeting ({})", p.addr, e))?;
        if &hello[..4] != b"RTL0" {
            return Err(format!("{} is not rtl_tcp", p.addr));
        }
        let setup = |s: &mut TcpStream| -> std::io::Result<()> {
            cmd(s, 0x0e, 0)?; // bias tee OFF: never put DC on the radio's IF output
            cmd(s, 0x09, p.direct as u32)?; // direct sampling
            cmd(s, 0x02, IN_RATE)?; // sample rate
            cmd(s, 0x03, 0)?; // tuner gain: automatic
            cmd(s, 0x08, p.agc as u32)?; // RTL2832 AGC
            cmd(s, 0x01, p.if_hz + SHIFT_HZ) // frequency
        };
        setup(&mut s).map_err(|e| format!("rtl_tcp at {}: {}", p.addr, e))?;
        Ok(s)
    }

    /// How long to wait between connection attempts
    const RETRY: Duration = Duration::from_secs(3);
    /// How long a freshly started rtl_tcp gets to start listening
    const LAUNCH_WAIT: Duration = Duration::from_secs(6);

    /// Start the reader: it connects to rtl_tcp (starting it first if `p.launch` says so
    /// and nothing is listening), sends I/Q blocks on `tx`, and reconnects whenever the
    /// connection drops, until `running` goes false. An rtl_tcp it started is closed when
    /// it stops; one started by hand is left alone. Progress goes to the status line.
    pub(super) fn start(
        p: &Params,
        tx: mpsc::SyncSender<Vec<f32>>,
        running: Arc<AtomicBool>,
        shared: Arc<Mutex<Shared>>,
        ctx: egui::Context,
    ) -> Reader {
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = Arc::clone(&stop);
        let p = p.clone();
        let handle = thread::spawn(move || {
            let alive = || running.load(Ordering::SeqCst) && !stop2.load(Ordering::SeqCst);
            let say = |msg: String| {
                let mut sh = shared.lock().unwrap();
                sh.ok = false;
                sh.status = format!("I/Q: {}", msg);
                drop(sh);
                ctx.request_repaint();
            };
            // Sleep in short steps so stopping is quick
            let nap = |d: Duration| {
                let until = std::time::Instant::now() + d;
                while alive() && std::time::Instant::now() < until {
                    thread::sleep(Duration::from_millis(100));
                }
            };
            let mut child: Option<std::process::Child> = None;
            let mut dsp = Dsp::new();
            let mut raw = vec![0u8; 32_768];

            while alive() {
                say(format!("RTL-SDR: connecting to {}", p.addr));
                let mut conn = connect(&p);

                // Nothing listening: start rtl_tcp here, if allowed and not already running
                if conn.is_err() {
                    let ours_running = child.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None)));
                    match (&p.launch, local_host_port(&p.addr)) {
                        (Launch::Exe(exe), Some((host, port))) if !ours_running => {
                            say("RTL-SDR: starting rtl_tcp".into());
                            match launch(exe, &host, &port) {
                                Ok(c) => {
                                    child = Some(c);
                                    let until = std::time::Instant::now() + LAUNCH_WAIT;
                                    while alive() && std::time::Instant::now() < until {
                                        thread::sleep(Duration::from_millis(300));
                                        if let Some(Ok(Some(st))) = child.as_mut().map(|c| c.try_wait()) {
                                            conn = Err(format!(
                                                "rtl_tcp stopped ({}): is the dongle plugged in, {}?",
                                                st,
                                                if cfg!(windows) {
                                                    "with its WinUSB driver (Zadig)"
                                                } else {
                                                    "with the DVB driver blacklisted and the rtl-sdr udev rules"
                                                }
                                            ));
                                            child = None;
                                            break;
                                        }
                                        conn = connect(&p);
                                        if conn.is_ok() {
                                            break;
                                        }
                                    }
                                }
                                Err(e) => conn = Err(format!("cannot start {} ({})", exe.display(), e)),
                            }
                        }
                        (Launch::NotFound, Some(_)) => {
                            conn = conn.map_err(|e| {
                                format!(
                                    "{}; {} not found (put it in an rtl-sdr folder beside \
                                     the program{}, or set its path in Setup)",
                                    e,
                                    crate::platform::RTL_TCP_NAME,
                                    if cfg!(windows) { "" } else { ", or install the rtl-sdr package" }
                                )
                            });
                        }
                        _ => {}
                    }
                }

                let mut s = match conn {
                    Ok(s) => s,
                    Err(e) => {
                        say(format!("RTL-SDR: {}; retrying", e));
                        nap(RETRY);
                        continue;
                    }
                };
                say(format!("RTL-SDR: connected to {}, waiting for data", p.addr));

                // Stream until the connection drops or we are stopped
                let mut odd: Option<u8> = None;
                while alive() {
                    let n = match s.read(&mut raw) {
                        Ok(0) => break, // server closed
                        Ok(n) => n,
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) =>
                        {
                            continue
                        }
                        Err(_) => break,
                    };
                    // Bytes come in I, Q pairs; a read may split one
                    let mut bytes: Vec<u8> = Vec::with_capacity(n + 1);
                    if let Some(b) = odd.take() {
                        bytes.push(b);
                    }
                    bytes.extend_from_slice(&raw[..n]);
                    if bytes.len() % 2 == 1 {
                        odd = bytes.pop();
                    }
                    let out = dsp.process(&bytes);
                    if !out.is_empty() {
                        // Drop a block rather than fall behind
                        let _ = tx.try_send(out);
                    }
                }
                if alive() {
                    say(format!("RTL-SDR: lost {}; reconnecting", p.addr));
                    nap(Duration::from_secs(1));
                }
            }
            // Close an rtl_tcp we started
            if let Some(mut c) = child {
                let _ = c.kill();
                let _ = c.wait();
            }
        });
        Reader { handle: Some(handle), stop }
    }

    /// Mixer, low-pass filter and decimator: dongle bytes in, (I, Q) at OUT_RATE out.
    pub struct Dsp {
        mix: Vec<Complex32>,
        mix_pos: usize,
        taps: Vec<f32>,
        /// Filter history, written twice (at i and i + TAPS) so it reads as one slice
        hist: Vec<Complex32>,
        pos: usize,
        phase: usize,
    }

    impl Default for Dsp {
        fn default() -> Self {
            Self::new()
        }
    }

    impl Dsp {
        pub fn new() -> Self {
            // exp(+j 2 pi SHIFT/IN_RATE n): moves the IF (at -SHIFT) back up to 0 Hz
            let mix = (0..128)
                .map(|n| {
                    let a = 2.0 * std::f64::consts::PI * (SHIFT_HZ as f64 / IN_RATE as f64) * n as f64;
                    Complex32::new(a.cos() as f32, a.sin() as f32)
                })
                .collect();
            // Windowed-sinc low-pass (Blackman), unity gain at DC
            let fc = CUTOFF_HZ / IN_RATE as f64;
            let m = (TAPS - 1) as f64;
            let mut taps: Vec<f32> = (0..TAPS)
                .map(|k| {
                    let x = k as f64 - m / 2.0;
                    let sinc = if x == 0.0 {
                        2.0 * fc
                    } else {
                        (2.0 * std::f64::consts::PI * fc * x).sin() / (std::f64::consts::PI * x)
                    };
                    let w = 0.42 - 0.5 * (2.0 * std::f64::consts::PI * k as f64 / m).cos()
                        + 0.08 * (4.0 * std::f64::consts::PI * k as f64 / m).cos();
                    (sinc * w) as f32
                })
                .collect();
            let sum: f32 = taps.iter().sum();
            taps.iter_mut().for_each(|t| *t /= sum);
            Self {
                mix,
                mix_pos: 0,
                taps,
                hist: vec![Complex32::new(0.0, 0.0); 2 * TAPS],
                pos: 0,
                phase: 0,
            }
        }

        /// Interleaved unsigned 8-bit I, Q in; interleaved f32 I, Q out.
        pub fn process(&mut self, bytes: &[u8]) -> Vec<f32> {
            let mut out = Vec::with_capacity(bytes.len() / DECIM + 2);
            for pair in bytes.chunks_exact(2) {
                let x = Complex32::new(
                    (pair[0] as f32 - 127.4) / 128.0,
                    (pair[1] as f32 - 127.4) / 128.0,
                ) * self.mix[self.mix_pos];
                self.mix_pos = (self.mix_pos + 1) & 127;
                self.hist[self.pos] = x;
                self.hist[self.pos + TAPS] = x;
                self.pos = (self.pos + 1) % TAPS;
                self.phase += 1;
                if self.phase == DECIM {
                    self.phase = 0;
                    // Oldest first: hist[pos .. pos + TAPS]
                    let h = &self.hist[self.pos..self.pos + TAPS];
                    let mut acc = Complex32::new(0.0, 0.0);
                    for (s, t) in h.iter().zip(self.taps.iter()) {
                        acc += s * t;
                    }
                    out.push(acc.re);
                    out.push(acc.im);
                }
            }
            out
        }
    }
}

/// Waterfall colours: black, blue, cyan, yellow, red, white as the level rises.
pub fn heat(t: f32) -> egui::Color32 {
    const STOPS: [(f32, [u8; 3]); 6] = [
        (0.00, [0, 0, 0]),
        (0.25, [0, 0, 160]),
        (0.45, [0, 170, 220]),
        (0.65, [240, 230, 0]),
        (0.85, [230, 30, 0]),
        (1.00, [255, 255, 255]),
    ];
    let t = t.clamp(0.0, 1.0);
    for w in STOPS.windows(2) {
        let ((t0, c0), (t1, c1)) = (w[0], w[1]);
        if t <= t1 {
            let f = (t - t0) / (t1 - t0);
            let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * f) as u8;
            return egui::Color32::from_rgb(mix(c0[0], c1[0]), mix(c0[1], c1[1]), mix(c0[2], c1[2]));
        }
    }
    egui::Color32::WHITE
}

/// What the panel shows: span and levels.
pub struct ViewParams {
    /// VFO A, Hz (the display centre), for the frequency labels
    pub center_hz: i64,
    /// Half the displayed width, Hz (as the P3 spans: 25 000 for "50K").
    pub half_span_hz: f64,
    /// Where the I/Q zero sits relative to VFO A, Hz (the display stays centred on VFO A).
    pub offset_hz: f64,
    /// Level at the top of the spectrum, dBFS.
    pub ref_db: f32,
    /// dB from the top to the bottom of the spectrum (and the waterfall's colour range).
    pub range_db: f32,
    /// Passband bars, shaded over the spectrum behind the trace: (low Hz, high Hz, colour),
    /// absolute frequencies. The last one is drawn on top.
    pub bars: Vec<(f64, f64, egui::Color32)>,
    /// Share of the height given to the spectrum (the waterfall gets the rest).
    pub spectrum_frac: f32,
}

/// Drawing state on the UI side: the waterfall image.
pub struct IqView {
    image: egui::ColorImage,
    texture: Option<egui::TextureHandle>,
    last_seq: u64,
    /// Half the width the waterfall's rows are drawn for, Hz (0: none yet)
    half_span_hz: f64,
}

/// A waterfall drawn for one span, stretched or shrunk to another with the same middle. Where
/// the old one has nothing it is black.
fn rescale(pixels: &mut [egui::Color32], cols: usize, from: f64, to: f64) {
    let mid = (cols as f64 - 1.0) / 2.0;
    let source: Vec<Option<usize>> = (0..cols)
        .map(|c| ((c as f64 - mid) * to / from + mid).round())
        .map(|c| (c >= 0.0 && c < cols as f64).then_some(c as usize))
        .collect();
    for row in pixels.chunks_exact_mut(cols) {
        let old = row.to_vec();
        for (px, s) in row.iter_mut().zip(&source) {
            *px = s.map_or(egui::Color32::BLACK, |s| old[s]);
        }
    }
}

impl Default for IqView {
    fn default() -> Self {
        Self::new()
    }
}

impl IqView {
    pub fn new() -> Self {
        Self {
            image: egui::ColorImage::new([WF_COLS, WF_ROWS], egui::Color32::BLACK),
            texture: None,
            last_seq: 0,
            half_span_hz: 0.0,
        }
    }

    /// Forget the waterfall (e.g. when the panadapter is switched off).
    pub fn clear(&mut self) {
        self.image = egui::ColorImage::new([WF_COLS, WF_ROWS], egui::Color32::BLACK);
        self.texture = None;
        self.last_seq = 0;
        self.half_span_hz = 0.0;
    }

    /// Level per column across `cols` columns of the display.
    fn columns(spec: &Spectrum, p: &ViewParams, cols: usize) -> Vec<Option<f32>> {
        let width = 2.0 * p.half_span_hz;
        (0..cols)
            .map(|c| {
                let f0 = -p.half_span_hz + width * c as f64 / cols as f64 - p.offset_hz;
                let f1 = f0 + width / cols as f64;
                spec.peak_db(f0, f1)
            })
            .collect()
    }

    /// Draw the spectrum (top) and waterfall (below) into `rect`.
    pub fn draw(
        &mut self,
        ui: &egui::Ui,
        rect: egui::Rect,
        spec: Option<&Spectrum>,
        p: &ViewParams,
        status: &str,
    ) {
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, egui::Color32::BLACK);
        let spec_rect =
            egui::Rect::from_min_size(rect.min, egui::vec2(
            rect.width(),
            rect.height() * p.spectrum_frac.clamp(SPECTRUM_FRAC_MIN, SPECTRUM_FRAC_MAX),
        ));
        let wf_rect = egui::Rect::from_min_max(egui::pos2(rect.left(), spec_rect.bottom()), rect.max);
        let level = |db: f32| ((db - (p.ref_db - p.range_db)) / p.range_db).clamp(0.0, 1.0);

        // Another span: what the waterfall shows stays under its frequencies
        let was = std::mem::replace(&mut self.half_span_hz, p.half_span_hz);
        if was > 0.0 && was != p.half_span_hz {
            rescale(&mut self.image.pixels, WF_COLS, was, p.half_span_hz);
            if let Some(t) = &mut self.texture {
                t.set(self.image.clone(), egui::TextureOptions::LINEAR);
            }
        }
        // New spectrum: add a waterfall row (newest at the top)
        if let Some(s) = spec {
            if s.seq != self.last_seq {
                self.last_seq = s.seq;
                let row: Vec<egui::Color32> = Self::columns(s, p, WF_COLS)
                    .into_iter()
                    .map(|v| v.map_or(egui::Color32::BLACK, |db| heat(level(db))))
                    .collect();
                self.image.pixels.copy_within(0..WF_COLS * (WF_ROWS - 1), WF_COLS);
                self.image.pixels[..WF_COLS].copy_from_slice(&row);
                match &mut self.texture {
                    Some(t) => t.set(self.image.clone(), egui::TextureOptions::LINEAR),
                    None => {
                        self.texture = Some(ui.ctx().load_texture(
                            "iq_waterfall",
                            self.image.clone(),
                            egui::TextureOptions::LINEAR,
                        ))
                    }
                }
            }
        }
        if let Some(t) = &self.texture {
            painter.image(
                t.id(),
                wf_rect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
        }

        // dB grid every 10 dB, labelled at the left
        let grid = egui::Color32::from_gray(55);
        let mut db = (p.ref_db / 10.0).floor() * 10.0;
        while db > p.ref_db - p.range_db {
            let y = spec_rect.bottom() - level(db) * spec_rect.height();
            painter.line_segment([egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)], (1.0, grid));
            painter.text(
                egui::pos2(rect.left() + 3.0, y - 1.0),
                egui::Align2::LEFT_BOTTOM,
                format!("{:.0}", db),
                egui::FontId::monospace(10.0),
                egui::Color32::from_gray(120),
            );
            db -= 10.0;
        }
        // Frequency grid: a line every tenth of the span (labelled after the trace)
        let step_hz = 2.0 * p.half_span_hz / 10.0;
        for k in 1..10 {
            let x = rect.left() + rect.width() * k as f32 / 10.0;
            painter.line_segment([egui::pos2(x, spec_rect.top()), egui::pos2(x, spec_rect.bottom())], (1.0, grid));
        }

        // Passband bars (like the P3's), behind the trace
        let hz_per_px = 2.0 * p.half_span_hz / rect.width().max(1.0) as f64;
        let x_of = |hz: f64| rect.center().x + ((hz - p.center_hz as f64) / hz_per_px) as f32;
        for &(lo, hi, col) in &p.bars {
            let (mut x0, mut x1) = (x_of(lo), x_of(hi));
            if x1 - x0 < 2.0 {
                let mid = (x0 + x1) / 2.0;
                (x0, x1) = (mid - 1.0, mid + 1.0);
            }
            if x1 < rect.left() || x0 > rect.right() {
                continue;
            }
            let band = egui::Rect::from_x_y_ranges(x0..=x1, spec_rect.y_range());
            painter.rect_filled(band, 0.0, col.gamma_multiply(0.55));
            let edge = egui::Stroke::new(1.0_f32, col.gamma_multiply(0.8));
            painter.vline(x0, spec_rect.y_range(), edge);
            painter.vline(x1, spec_rect.y_range(), edge);
        }

        // Spectrum trace with a filled area beneath it
        if let Some(s) = spec {
            let cols = (spec_rect.width().round() as usize).clamp(2, 4096);
            let vals = Self::columns(s, p, cols);
            let fill = egui::Color32::from_rgba_unmultiplied(40, 140, 255, 70);
            let mut mesh = egui::Mesh::default();
            let mut line: Vec<egui::Pos2> = Vec::with_capacity(cols);
            for (c, v) in vals.iter().enumerate() {
                let Some(db) = v else { continue };
                let x = spec_rect.left() + spec_rect.width() * c as f32 / (cols - 1) as f32;
                let y = spec_rect.bottom() - level(*db) * spec_rect.height();
                line.push(egui::pos2(x, y));
                let base = mesh.vertices.len() as u32;
                mesh.colored_vertex(egui::pos2(x, y), fill);
                mesh.colored_vertex(egui::pos2(x, spec_rect.bottom()), fill);
                if base >= 2 {
                    mesh.add_triangle(base - 2, base - 1, base);
                    mesh.add_triangle(base - 1, base, base + 1);
                }
            }
            painter.add(egui::Shape::mesh(mesh));
            painter.add(egui::Shape::line(line, (1.2, egui::Color32::from_rgb(120, 200, 255))));
        }

        // kHz labels along the top edge, clear of the noise (every other grid line, with one
        // decimal on narrow spans), on a dark backing so a tall peak does not hide them
        for k in (2..10).step_by(2) {
            let x = rect.left() + rect.width() * k as f32 / 10.0;
            let f = p.center_hz as f64 + (k as f64 - 5.0) * step_hz;
            let text = if step_hz < 2_000.0 {
                format!("{:.1}", f / 1_000.0)
            } else {
                format!("{:.0}", f / 1_000.0)
            };
            let galley =
                painter.layout_no_wrap(text, egui::FontId::monospace(11.0), egui::Color32::from_gray(210));
            let r = egui::Align2::CENTER_TOP.anchor_size(egui::pos2(x, spec_rect.top() + 2.0), galley.size());
            painter.rect_filled(r.expand2(egui::vec2(3.0, 1.0)), 2.0, egui::Color32::from_black_alpha(190));
            painter.galley(r.min, galley, egui::Color32::from_gray(210));
        }

        // The tuned VFO at the centre
        let cx = rect.center().x;
        painter.line_segment(
            [egui::pos2(cx, rect.top()), egui::pos2(cx, rect.bottom())],
            (1.0, egui::Color32::from_rgba_unmultiplied(255, 220, 0, 90)),
        );

        if spec.is_none() {
            painter.text(
                spec_rect.center(),
                egui::Align2::CENTER_CENTER,
                status,
                egui::FontId::proportional(15.0),
                egui::Color32::GRAY,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_waterfall_keeps_its_frequencies() {
        let (k, w) = (egui::Color32::BLACK, egui::Color32::WHITE);
        // A signal a quarter of the way out from the middle, in both rows
        let mut px = vec![k; 82];
        (px[25], px[41 + 25]) = (w, w);
        rescale(&mut px, 41, 50_000.0, 25_000.0);
        assert!(px[30] == w && px[41 + 30] == w && px[24] == k, "twice as far out");
        rescale(&mut px, 41, 25_000.0, 100_000.0);
        assert!(px[..41].iter().filter(|p| **p == w).count() <= 1 && px[5] == k && px[35] == k);
        // Nothing was seen out there
        let mut px = vec![w; 41];
        rescale(&mut px, 41, 25_000.0, 50_000.0);
        assert!(px[0] == k && px[40] == k && px[20] == w && px[11] == w);
    }

    #[test]
    fn sizes_and_lookup() {
        assert_eq!(fft_size(48_000), 4096);
        assert_eq!(fft_size(96_000), 8192);
        assert_eq!(fft_size(192_000), 16_384);
        // 8 bins over 8 kHz: 1 kHz each, bin 0 = -4 kHz
        let s = Spectrum { db: vec![0., 1., 2., 3., 4., 5., 6., 7.], rate: 8000, seq: 1, center_hz: None };
        assert_eq!(s.peak_db(-4000.0, -2000.0), Some(1.0));
        assert_eq!(s.peak_db(1000.0, 3500.0), Some(7.0));
        assert_eq!(s.peak_db(5000.0, 6000.0), None);
        assert_eq!(s.median_db(), 4.0);
        // Bin 4 is 0 Hz: left out by the gap
        assert_eq!(s.strongest(-2500.0, 500.0, 100.0), Some((-1000.0, 3.0)));
    }

    /// Synthetic I/Q: tones at the given (Hz, amplitude), with Q scaled by `gain`, rotated by
    /// `phase_deg` and sampled `skew` samples late, plus a little noise.
    fn synth(rate: u32, secs: f32, tones: &[(f64, f64)], gain: f64, phase_deg: f64, skew: f64) -> Vec<f32> {
        let n = (rate as f32 * secs) as usize;
        let mut seed = 12345u32;
        let mut noise = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed as f64 / u32::MAX as f64 - 0.5) * 2e-5
        };
        let ph = phase_deg.to_radians();
        let mut out = Vec::with_capacity(n * 2);
        for k in 0..n {
            let t = k as f64 / rate as f64;
            let tq = (k as f64 - skew) / rate as f64;
            let (mut i, mut q) = (0.0, 0.0);
            for &(f, a) in tones {
                let w = 2.0 * std::f64::consts::PI * f;
                i += a * (w * t).cos();
                q += a * gain * (w * tq + ph).sin();
            }
            out.push((i + noise()) as f32);
            out.push((q + noise()) as f32);
        }
        out
    }

    /// Run samples through a processor; the last spectrum.
    fn spectrum_of(rate: u32, samples: &[f32], trims: Trims) -> Spectrum {
        let mut p = Processor::new(rate, trims, None);
        if trims.auto {
            p.start_learning();
        }
        let mut last = Vec::new();
        for block in samples.chunks(2 * 960) {
            p.push(block, trims, |db| last = db);
        }
        Spectrum { db: last, rate, seq: 1, center_hz: None }
    }

    fn at(s: &Spectrum, f: f64) -> f32 {
        s.peak_db(f - 40.0, f + 40.0).unwrap()
    }

    const PLAIN: Trims = Trims { swap: false, gain: 1.0, phase_deg: 0.0, auto: false };

    #[test]
    fn clean_iq_has_no_image() {
        let x = synth(48_000, 1.0, &[(6_000.0, 0.1)], 1.0, 0.0, 0.0);
        let s = spectrum_of(48_000, &x, PLAIN);
        let (sig, img) = (at(&s, 6_000.0), at(&s, -6_000.0));
        println!("clean: signal {:.1} image {:.1}", sig, img);
        assert!(sig - img > 70.0);
        // Swapped I and Q: the tone moves to the other side
        let s = spectrum_of(48_000, &x, Trims { swap: true, ..PLAIN });
        assert!(at(&s, -6_000.0) - at(&s, 6_000.0) > 70.0);
    }

    #[test]
    fn mono_gives_equal_mirrors() {
        // I = Q: a real signal, so the spectrum is symmetric
        let x: Vec<f32> = synth(48_000, 1.0, &[(6_000.0, 0.1)], 1.0, 0.0, 0.0)
            .chunks(2)
            .flat_map(|p| [p[0], p[0]])
            .collect();
        let s = spectrum_of(48_000, &x, PLAIN);
        assert!((at(&s, 6_000.0) - at(&s, -6_000.0)).abs() < 1.0);
    }

    #[test]
    fn manual_trims_fix_flat_imbalance() {
        let x = synth(48_000, 1.0, &[(6_000.0, 0.1)], 1.2, 8.0, 0.0);
        let raw = spectrum_of(48_000, &x, PLAIN);
        // The exact inverse: Q gain 1/1.2, phase -8 degrees
        let fixed = spectrum_of(48_000, &x, Trims { gain: 1.0 / 1.2, phase_deg: 8.0, ..PLAIN });
        let r = at(&raw, 6_000.0) - at(&raw, -6_000.0);
        let f = at(&fixed, 6_000.0) - at(&fixed, -6_000.0);
        println!("flat: raw {:.1} dB, trimmed {:.1} dB", r, f);
        assert!(r < 25.0 && f > 60.0);
    }

    #[test]
    fn auto_cancels_imbalance_and_skew() {
        // Gain 1.15, phase 10 degrees, Q half a sample late, at 192 kHz; tones on both sides
        let rate = 192_000;
        let tones = [(39_000.0, 0.1), (-20_000.0, 0.03), (8_000.0, 0.05)];
        let x = synth(rate, 4.0, &tones, 1.15, 10.0, 0.5);
        let off = spectrum_of(rate, &x, PLAIN);
        let on = spectrum_of(rate, &x, Trims { auto: true, ..PLAIN });

        // Learning stops by itself, and the saved curve does the same job on its own
        let mut p = Processor::new(rate, PLAIN, None);
        p.start_learning();
        let mut learned = None;
        for block in x.chunks(2 * 960) {
            p.push(block, Trims { auto: true, ..PLAIN }, |_| {});
            if let Some(ImageEvent::Learned(c)) = p.take_image_event() {
                learned = Some(c);
            }
        }
        let learned = learned.expect("learning did not finish");
        let info = p.image_info();
        println!("learned in {:.1} s from {} places, {:?} dB", info.secs, info.places, info.leakage_db);
        assert!(!info.learning);
        let mut q = Processor::new(rate, Trims { auto: true, ..PLAIN }, Some(&learned));
        let mut last = Vec::new();
        for block in x.chunks(2 * 960) {
            q.push(block, Trims { auto: true, ..PLAIN }, |db| last = db);
        }
        let saved = Spectrum { db: last, rate, seq: 1, center_hz: None };
        for &(f, _) in &tones {
            let d = at(&saved, f) - at(&saved, -f);
            println!("saved curve, {:+} Hz: image {:.1} dB down", f, d);
            assert!(d > 45.0);
        }
        // Changing a manual trim voids it
        q.push(&x[..2000], Trims { auto: true, gain: 1.01, ..PLAIN }, |_| {});
        assert_eq!(q.take_image_event(), Some(ImageEvent::Cleared));
        for &(f, _) in &tones {
            let before = at(&off, f) - at(&off, -f);
            let after = at(&on, f) - at(&on, -f);
            println!("{:+} Hz: image {:.1} dB down without, {:.1} dB down with auto", f, before, after);
            assert!(before < 25.0, "imbalance too small to test at {}", f);
            assert!(after > 45.0, "auto left the image at {} only {:.1} dB down", f, after);
        }
    }

    /// Reads the default sound input for two seconds (needs a stereo input on this PC).
    #[test]
    #[ignore]
    fn live_capture() {
        println!("inputs: {:?}", input_devices());
        let mut m = IqMonitor::new();
        m.start(Source::Sound { device: std::env::var("IQ_DEV").unwrap_or_default(), rate: 0 }, Trims { swap: false, gain: 1.0, phase_deg: 0.0, auto: true }, None, egui::Context::default());
        std::thread::sleep(Duration::from_secs(2));
        let (status, ok) = m.status();
        println!("status: {} ok={}", status, ok);
        println!("levels: {:?}", m.levels());
        if let Some(s) = m.spectrum() {
            println!("rate {} bins {} frames {} median {:.1} dBFS", s.rate, s.db.len(), s.seq, s.median_db());
        }
        m.stop();
    }

    #[test]
    fn heat_ends() {
        assert_eq!(heat(0.0), egui::Color32::from_rgb(0, 0, 0));
        assert_eq!(heat(1.0), egui::Color32::from_rgb(255, 255, 255));
    }

    /// Dongle bytes (8-bit I/Q at rtl::IN_RATE, tuned SHIFT_HZ above the IF) for tones at
    /// `tones` Hz from the IF, plus a DC offset like the dongle's own.
    fn dongle_bytes(secs: f64, tones: &[(f64, f64)], dc: f64) -> Vec<u8> {
        let n = (rtl::IN_RATE as f64 * secs) as usize;
        let mut out = Vec::with_capacity(2 * n);
        // Noise of about one step, as a real dongle always has (simple LCG, repeatable)
        let mut seed = 12345u64;
        let mut noise = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((seed >> 33) as f64 / (1u64 << 31) as f64 - 0.5) * (2.0 / 128.0)
        };
        for k in 0..n {
            let t = k as f64 / rtl::IN_RATE as f64;
            let (mut i, mut q) = (dc + noise(), dc + noise());
            for &(f, a) in tones {
                // At the dongle the IF sits SHIFT_HZ below its centre
                let ph = 2.0 * std::f64::consts::PI * (f - rtl::SHIFT_HZ as f64) * t;
                i += a * ph.cos();
                q += a * ph.sin();
            }
            let b = |v: f64| (127.4 + 128.0 * v).round().clamp(0.0, 255.0) as u8;
            out.push(b(i));
            out.push(b(q));
        }
        out
    }

    #[test]
    fn rtl_dsp_centres_the_if_and_drops_the_spike() {
        // Tones 20 kHz above and 60 kHz below the IF, a big DC offset at the dongle
        let bytes = dongle_bytes(0.6, &[(20_000.0, 0.3), (-60_000.0, 0.1)], 0.05);
        let mut dsp = rtl::Dsp::new();
        let mut iq = Vec::new();
        for chunk in bytes.chunks(32_768) {
            iq.extend(dsp.process(chunk));
        }
        assert_eq!(iq.len(), bytes.len() / rtl::DECIM);
        let s = spectrum_of(rtl::OUT_RATE, &iq, PLAIN);
        let floor = s.median_db();
        let (a, b) = (at(&s, 20_000.0), at(&s, -60_000.0));
        println!("rtl: +20 kHz {:.1}, -60 kHz {:.1}, floor {:.1}", a, b, floor);
        assert!(a - floor > 60.0 && b - floor > 50.0);
        // Their mirrors are absent (the dongle's I/Q is clean)
        assert!(a - at(&s, -20_000.0) > 60.0);
        // The dongle's DC spike (SHIFT_HZ above the IF) is filtered out, and so is its alias
        let alias = rtl::SHIFT_HZ as f64 - rtl::OUT_RATE as f64;
        println!("rtl: spike alias at {:+.0} Hz: {:.1}", alias, at(&s, alias));
        assert!(at(&s, alias) - floor < 10.0);
        // A tone outside the band (300 kHz off) does not fold back in
        let bytes = dongle_bytes(0.6, &[(300_000.0, 0.3)], 0.0);
        let mut dsp = rtl::Dsp::new();
        let iq: Vec<f32> = bytes.chunks(32_768).flat_map(|c| dsp.process(c)).collect();
        let s = spectrum_of(rtl::OUT_RATE, &iq, PLAIN);
        let worst = s.peak_db(-100_000.0, 100_000.0).unwrap();
        println!("rtl: out-of-band tone, worst in band {:.1} dBFS (floor {:.1})", worst, s.median_db());
        assert!(worst - s.median_db() < 10.0);
    }

    #[test]
    fn rtl_tcp_handshake_and_stream() {
        use std::io::{Read, Write};
        // A pretend rtl_tcp: greeting, then record the commands and stream a tone
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = thread::spawn(move || {
            let (mut c, _) = listener.accept().unwrap();
            c.write_all(b"RTL0\0\0\0\x05\0\0\0\x1d").unwrap();
            let mut cmds = [0u8; 30];
            c.read_exact(&mut cmds).unwrap();
            let bytes = dongle_bytes(0.2, &[(10_000.0, 0.3)], 0.0);
            let _ = c.write_all(&bytes);
            cmds
        });
        let params = rtl::Params {
            addr,
            if_hz: 8_215_000,
            direct: 2,
            agc: true,
            launch: rtl::Launch::Off,
        };
        let (tx, rx) = mpsc::sync_channel(64);
        let running = Arc::new(AtomicBool::new(true));
        let shared = Arc::new(Mutex::new(Shared::new()));
        let reader = rtl::start(&params, tx, Arc::clone(&running), Arc::clone(&shared), egui::Context::default());
        let cmds = server.join().unwrap();
        let get = |i: usize| (cmds[5 * i], u32::from_be_bytes(cmds[5 * i + 1..5 * i + 5].try_into().unwrap()));
        assert_eq!(get(0), (0x0e, 0), "bias tee off first");
        assert_eq!(get(1), (0x09, 2), "direct sampling, Q branch");
        assert_eq!(get(2), (0x02, rtl::IN_RATE));
        assert_eq!(get(5), (0x01, 8_215_000 + rtl::SHIFT_HZ));
        let mut got = 0;
        while let Ok(b) = rx.recv_timeout(Duration::from_secs(2)) {
            got += b.len();
        }
        println!("rtl_tcp: {} floats received", got);
        assert!(got > 40_000);
        // The server is gone: the reader says so and keeps trying
        thread::sleep(Duration::from_millis(1500));
        let status = shared.lock().unwrap().status.clone();
        println!("status after the server left: {}", status);
        assert!(status.contains("RTL-SDR") && (status.contains("retrying") || status.contains("connect")));
        drop(reader);
    }

    /// Zoomed in, a carrier is drawn where it is, at the same strength
    #[test]
    fn zoomed_in_a_carrier_is_in_its_place() {
        let rate = 256_000;
        let trims = Trims { swap: false, gain: 1.0, phase_deg: 0.0, auto: false };
        for hz in [-11.6f64, -4.0, 0.0, 3.0, 1234.5] {
            let block: Vec<f32> = (0..rate as usize / 2)
                .flat_map(|i| {
                    let a = (hz * i as f64 / rate as f64).fract() * std::f64::consts::TAU;
                    [0.1 * a.cos() as f32, 0.1 * a.sin() as f32]
                })
                .collect();
            let mut p = Processor::new(rate, trims, None);
            p.dc_alpha = 0.0;
            for fine in [true, false, true] {
                p.set_fine(fine);
                let mut last = None;
                p.push(&block, trims, |db| last = Some(db));
                let s = Spectrum { db: last.unwrap(), rate, seq: 0, center_hz: None };
                let k = (0..s.db.len()).max_by(|&a, &b| s.db[a].total_cmp(&s.db[b])).unwrap();
                let at = k as f64 * s.bin_hz() - rate as f64 / 2.0;
                assert!((at - hz).abs() <= if fine { 1.0 } else { 4.0 }, "{} drawn at {}", hz, at);
                assert!((s.db[k] + 20.0).abs() < if fine { 0.2 } else { 1.6 }, "{} dB", s.db[k]);
                let (at, _) = s.strongest(-3_000.0, 3_000.0, -1.0).unwrap();
                assert!((at - hz).abs() < 0.7, "{} found at {}", hz, at);
            }
        }
    }
}
