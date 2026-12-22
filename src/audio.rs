//! The radio's received audio, from a sound-card input: the USB sound of an FT-710, or an
//! interface on another radio's data jack or line output.

use crate::iq;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::atomic::{AtomicBool, Ordering};
use std::collections::VecDeque;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// Wait this long before trying an input again that is not there or went away.
const RETRY: Duration = Duration::from_secs(3);

/// Read `device` ("" = the PC's default input) until `running` is cleared: mono blocks with their sample rate go to
/// `block`, what is going on to `status` (text, working). An input that is missing or stops
/// (a USB plug pulled, a radio switched off) is tried again until it is back.
pub fn read_input(
    device: &str,
    running: &AtomicBool,
    mut status: impl FnMut(String, bool),
    mut block: impl FnMut(&[f32], u32),
) {
    while running.load(Ordering::SeqCst) {
        if let Err(e) = read_once(device, running, &mut status, &mut block) {
            status(e, false);
        }
        let since = Instant::now();
        while running.load(Ordering::SeqCst) && since.elapsed() < RETRY {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn read_once(
    name: &str,
    running: &AtomicBool,
    status: &mut impl FnMut(String, bool),
    block: &mut impl FnMut(&[f32], u32),
) -> Result<(), String> {
    let host = cpal::default_host();
    let device = if name.is_empty() {
        host.default_input_device().ok_or("this PC has no sound input")?
    } else {
        host.input_devices()
            .map_err(|e| e.to_string())?
            .find(|d| d.name().is_ok_and(|n| n == name))
            .ok_or_else(|| format!("sound input \"{}\" not found", name))?
    };
    let config = device.default_input_config().map_err(|e| e.to_string())?;
    let rate = config.sample_rate().0;
    let (tx, rx) = mpsc::sync_channel::<Vec<f32>>(64);
    let stream = iq::build_stream(&device, &config, tx)?;
    stream.play().map_err(|e| e.to_string())?;
    let mut heard = false;
    while running.load(Ordering::SeqCst) {
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(pairs) => {
                if !heard {
                    heard = true;
                    status(format!("{}, {} Hz", name, rate), true);
                }
                // Some interfaces carry the audio on one channel only, others on both
                let mono: Vec<f32> = pairs.chunks_exact(2).map(|p| (p[0] + p[1]) / 2.0).collect();
                block(&mono, rate);
            }
            Err(_) => return Err(format!("no sound coming from \"{}\"", name)),
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------
// Playing sound that arrives over the network
// ---------------------------------------------------------------------

/// Sound kept waiting, so that late packets do not leave holes: to begin with, and at most
/// after running dry on a poor Wi-Fi. Seconds. (VARA's connections count on quick answers.)
pub const WAIT_MIN: f64 = 0.045;
const WAIT_MAX: f64 = 0.4;
/// Seconds without running dry before the player waits a little less
const STEADY: f64 = 20.0;

/// A tone made here for what the radio sends, when its own sidetone does not come over: the
/// text it was given, at its keyer's speed, or a carrier.
#[derive(Default)]
pub struct Sidetone {
    /// Characters still to come, then the elements of the one under way: (tone on, dits)
    text: VecDeque<char>,
    parts: VecDeque<(bool, f32)>,
    /// Samples left of the element under way
    left: f32,
    on: bool,
    phase: f32,
    level: f32,
    pub pitch: f32,
    pub wpm: f32,
    /// The radio is sending: the text goes on only then
    pub going: bool,
    pub carrier: bool,
}

impl Sidetone {
    pub fn add(&mut self, text: &str) {
        self.text.extend(text.chars());
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.parts.clear();
        self.left = 0.0;
        self.on = false;
    }

    fn next(&mut self, rate: f32) -> f32 {
        if self.going && !self.carrier {
            while self.left <= 0.0 {
                if let Some((on, dits)) = self.parts.pop_front() {
                    self.on = on;
                    self.left += dits * 1.2 / self.wpm.max(5.0) * rate;
                    continue;
                }
                let Some(c) = self.text.pop_front() else {
                    self.on = false;
                    self.left = 0.0;
                    break;
                };
                // Each element brings the dit after it, each character two more, a space four
                match crate::cwdecode::code(c) {
                    Some(code) => {
                        for e in code.chars() {
                            self.parts.extend([(true, if e == '-' { 3.0 } else { 1.0 }), (false, 1.0)]);
                        }
                        self.parts.push_back((false, 2.0));
                    }
                    None => self.parts.push_back((false, 4.0)),
                }
            }
            self.left -= 1.0;
        }
        let on = self.carrier || (self.going && self.on);
        // 4 ms up and down: no clicks
        let step = 1.0 / (0.004 * rate);
        self.level = (self.level + if on { step } else { -step }).clamp(0.0, 1.0);
        self.phase = (self.phase + self.pitch / rate).fract();
        0.25 * self.level * self.level * (3.0 - 2.0 * self.level) * (self.phase * std::f32::consts::TAU).sin()
    }
}

/// Between the sound arriving from one sound card and the one that plays it. The two never
/// run at exactly the same speed: the sound is stretched or squeezed by a hair (at most
/// 0.3%) to keep the same amount waiting, instead of clicking now and then.
pub struct Player {
    buf: VecDeque<f32>,
    rate: u32,
    /// Where the next sample is, past the second in `buf`
    pos: f64,
    wait: f64,
    /// The least it keeps waiting (more over a network than from this PC)
    least: f64,
    /// What this network has shown to need
    needs: f64,
    /// It ran dry: a fault only if more of the same sound comes. The end of a transmission is
    /// none, or each one would be played later than the one before.
    ran_dry: bool,
    /// Seconds waiting, averaged
    fill: f64,
    filling: bool,
    steady: f64,
    last: f32,
    gain: f32,
    pub volume: f32,
    /// The loudest just played, falling slowly (for a level bar)
    pub peak: f32,
    /// Mixed in at the same volume (the speaker only)
    pub side: Sidetone,
    /// Times it ran dry in the middle of a sound (for the link's statistics)
    pub underruns: u64,
}

impl Default for Player {
    fn default() -> Self {
        Player {
            buf: VecDeque::new(),
            rate: 48_000,
            pos: 0.0,
            wait: WAIT_MIN,
            least: WAIT_MIN,
            needs: WAIT_MIN,
            ran_dry: false,
            fill: WAIT_MIN,
            filling: true,
            steady: 0.0,
            last: 0.0,
            gain: 0.0,
            volume: 1.0,
            peak: 0.0,
            side: Sidetone { pitch: 600.0, wpm: 20.0, ..Default::default() },
            underruns: 0,
        }
    }
}

impl Player {
    fn waiting(&self) -> f64 {
        self.buf.len() as f64 / self.rate as f64
    }

    /// What it keeps waiting now, ms
    pub fn wait_ms(&self) -> u32 {
        (self.wait * 1000.0) as u32
    }

    /// Keep at least `secs` waiting; what was learned with another least is forgotten
    pub fn least(&mut self, secs: f64) {
        if self.least != secs {
            (self.least, self.needs, self.wait) = (secs, secs, secs);
        }
    }

    /// Nothing left to play
    pub fn is_dry(&self) -> bool {
        self.filling || self.buf.len() < 4
    }

    /// Drop what is waiting, for a fresh start
    pub fn clear(&mut self) {
        self.buf.clear();
        self.pos = 0.0;
        self.filling = true;
        self.ran_dry = false;
        self.gain = 0.0;
    }

    pub fn push(&mut self, samples: impl Iterator<Item = f32>, rate: u32) {
        if rate != self.rate {
            self.buf.clear();
            self.rate = rate.max(1000);
            self.filling = true;
        }
        self.buf.extend(samples);
        if std::mem::take(&mut self.ran_dry) {
            self.underruns += 1;
            // Keep more waiting for a while (it comes back down: see `pull`)
            self.needs = self.needs.max(self.wait * 1.15).min(WAIT_MAX);
            self.wait = (self.wait * 1.25).min(WAIT_MAX);
            self.steady = 0.0;
        }
        // Nobody is playing, or a stall's worth came at once: keep the newest
        if self.waiting() > self.wait + 0.3 {
            let keep = (self.wait * self.rate as f64) as usize;
            self.buf.drain(..self.buf.len() - keep);
            self.fill = self.wait;
        }
    }

    /// Fill `out` (mono) for a sound card running at `rate`.
    pub fn pull(&mut self, out: &mut [f32], rate: u32) {
        let secs = out.len() as f64 / rate as f64;
        if self.filling && self.waiting() >= self.wait {
            self.filling = false;
            self.fill = self.waiting();
        }
        self.fill += (self.waiting() - self.fill) * (secs / 2.0).min(1.0);
        let stretch = ((self.fill - self.wait) * 0.03).clamp(-0.003, 0.003);
        let step = self.rate as f64 / rate as f64 * (1.0 + stretch);
        let ramp = 1.0 / (0.005 * rate as f32);
        for o in out.iter_mut() {
            while self.pos >= 1.0 && !self.buf.is_empty() {
                self.buf.pop_front();
                self.pos -= 1.0;
            }
            if !self.filling && self.buf.len() >= 4 {
                // A smooth curve through four samples
                let [a, b, c, d] = [0, 1, 2, 3].map(|i| self.buf[i]);
                let x = self.pos as f32;
                self.last = b
                    + 0.5 * x * (c - a + x * (2.0 * a - 5.0 * b + 4.0 * c - d + x * (3.0 * (b - c) + d - a)));
                self.pos += step;
                self.gain = (self.gain + ramp).min(1.0);
            } else {
                if !self.filling {
                    self.filling = true;
                    self.ran_dry = true;
                }
                self.gain = (self.gain - ramp).max(0.0);
            }
            *o = (self.last * self.gain + self.side.next(rate as f32)) * self.volume;
        }
        let loudest = out.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        self.peak = loudest.max(self.peak * (-secs as f32 / 0.3).exp());
        // Every 20 s without running dry: a little less waiting will do. What the network
        // once needed counts less and less, so a bad patch does not cost delay for good (from
        // the most, 400 ms, back to 45 ms in about 4.5 minutes)
        self.steady += secs;
        if self.steady > STEADY {
            self.steady = 0.0;
            self.needs = (self.needs * 0.85).max(self.least);
            self.wait = (self.wait * 0.85).max(self.needs);
        }
    }
}

/// Names of the sound outputs, for Setup.
pub fn output_devices() -> Vec<String> {
    cpal::default_host()
        .output_devices()
        .map(|it| it.filter_map(|d| d.name().ok()).collect())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------
// Fewer samples for a slow network
// ---------------------------------------------------------------------

/// A windowed-sinc low-pass filter: `cut` in cycles per sample, `n` taps (odd), summing to `gain`
fn low_pass(n: usize, cut: f64, gain: f64) -> Vec<f32> {
    let mid = (n / 2) as f64;
    let raw: Vec<f64> = (0..n)
        .map(|i| {
            let x = i as f64 - mid;
            let sinc = if x == 0.0 { 2.0 * cut } else { (2.0 * std::f64::consts::PI * cut * x).sin() / (std::f64::consts::PI * x) };
            // Blackman
            let w = 0.42 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / (n - 1) as f64).cos()
                + 0.08 * (4.0 * std::f64::consts::PI * i as f64 / (n - 1) as f64).cos();
            sinc * w
        })
        .collect();
    let sum: f64 = raw.iter().sum();
    raw.iter().map(|v| (v * gain / sum) as f32).collect()
}

/// Takes the sound down to about `target` samples a second (0: as it is) before it is sent.
/// Only what is below 45% of the new rate is kept, so nothing folds back into the band.
#[derive(Default)]
pub struct Decimator {
    key: (u32, usize),
    taps: Vec<f32>,
    hist: VecDeque<f32>,
    count: usize,
}

impl Decimator {
    /// Appends to `out`; returns its rate
    pub fn run(&mut self, block: &[f32], rate: u32, target: u32, out: &mut Vec<f32>) -> u32 {
        let m = if target == 0 { 1 } else { ((rate as f64 / target as f64).round() as usize).max(1) };
        if m == 1 {
            out.extend_from_slice(block);
            return rate;
        }
        if self.key != (rate, m) {
            self.key = (rate, m);
            self.taps = low_pass(40 * m + 1, 0.45 / m as f64, 1.0);
            self.hist = std::iter::repeat_n(0.0, self.taps.len()).collect();
            self.count = 0;
        }
        for &x in block {
            self.hist.pop_front();
            self.hist.push_back(x);
            self.count += 1;
            if self.count == m {
                self.count = 0;
                out.push(self.taps.iter().zip(self.hist.iter()).map(|(t, h)| t * h).sum());
            }
        }
        rate / m as u32
    }
}

/// Brings a low rate up to 32000 or more where it arrives, cleanly, before it is played: the
/// player's own stepping between samples would leave images of the sound a few kHz up.
#[derive(Default)]
pub struct Interpolator {
    key: (u32, usize),
    taps: Vec<f32>,
    hist: VecDeque<f32>,
}

impl Interpolator {
    pub fn run(&mut self, block: &[f32], rate: u32, out: &mut Vec<f32>) -> u32 {
        let l = if rate >= 32_000 { 1 } else { (32_000_u32.div_ceil(rate.max(1))) as usize };
        if l == 1 {
            out.extend_from_slice(block);
            return rate;
        }
        if self.key != (rate, l) {
            self.key = (rate, l);
            self.taps = low_pass(40 * l + 1, 0.45 / l as f64, l as f64);
            self.hist = std::iter::repeat_n(0.0, self.taps.len().div_ceil(l)).collect();
        }
        let k = self.hist.len();
        for &x in block {
            self.hist.pop_front();
            self.hist.push_back(x);
            for p in 0..l {
                // (taps p, p + l, ... against the newest samples back)
                let mut y = 0.0;
                for j in 0..k {
                    if let Some(t) = self.taps.get(p + l * j) {
                        y += t * self.hist[k - 1 - j];
                    }
                }
                out.push(y);
            }
        }
        rate * l as u32
    }
}

/// What "" stands for as a sound output: what Windows plays on now
pub fn default_output() -> String {
    cpal::default_host().default_output_device().and_then(|d| d.name().ok()).unwrap_or_default()
}

/// Whether sound played on `out` goes into the virtual cable that programs listen to (`feed`)
/// or are heard by (`programs`, its other end: the two names share what is in brackets).
/// The received sound would be in it twice, a moment apart, or go round in it.
pub fn into_cable(out: &str, feed: &str, programs: &str) -> bool {
    let maker = |d: &str| d.rsplit_once('(').map(|p| p.1.to_lowercase()).filter(|m| m.contains("cable"));
    !out.is_empty() && (out == feed || maker(out).is_some_and(|m| maker(programs) == Some(m)))
}

/// Plays a `Player` on a sound output of one's choice, or on none.
#[derive(Default)]
pub struct Output {
    pub player: Arc<Mutex<Player>>,
    device: Option<String>,
    problem: Arc<Mutex<String>>,
    running: Arc<AtomicBool>,
}

impl Output {
    /// Play on `device` ("" = the PC's default output); None stops.
    pub fn set(&mut self, device: Option<&str>) {
        if device == self.device.as_deref() {
            return;
        }
        self.running.store(false, Ordering::SeqCst);
        self.device = device.map(str::to_string);
        self.problem = Arc::default();
        let Some(device) = self.device.clone() else { return };
        self.running = Arc::new(AtomicBool::new(true));
        let (running, problem, player) =
            (Arc::clone(&self.running), Arc::clone(&self.problem), Arc::clone(&self.player));
        std::thread::spawn(move || {
            while running.load(Ordering::SeqCst) {
                if let Err(e) = play(&device, &player, &running, &problem) {
                    *problem.lock().unwrap() = e;
                }
                let since = Instant::now();
                while running.load(Ordering::SeqCst) && since.elapsed() < RETRY {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        });
    }

    /// What is wrong with it ("" = nothing)
    pub fn problem(&self) -> String {
        self.problem.lock().unwrap().clone()
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
    }
}

fn play(
    name: &str,
    player: &Arc<Mutex<Player>>,
    running: &AtomicBool,
    problem: &Mutex<String>,
) -> Result<(), String> {
    let host = cpal::default_host();
    let device = if name.is_empty() {
        host.default_output_device().ok_or("this PC has no sound output")?
    } else {
        host.output_devices()
            .map_err(|e| e.to_string())?
            .find(|d| d.name().is_ok_and(|n| n == name))
            .ok_or_else(|| format!("sound output \"{}\" not found", name))?
    };
    let config = device.default_output_config().map_err(|e| e.to_string())?;
    let (rate, ch) = (config.sample_rate().0, config.channels() as usize);
    let failed = Arc::new(Mutex::new(None::<String>));
    let mut mono = Vec::new();
    macro_rules! stream {
        ($t:ty, $conv:expr) => {{
            let (player, failed) = (Arc::clone(player), Arc::clone(&failed));
            device.build_output_stream(
                &config.config(),
                move |out: &mut [$t], _: &cpal::OutputCallbackInfo| {
                    mono.resize(out.len() / ch, 0.0);
                    player.lock().unwrap().pull(&mut mono, rate);
                    for (frame, &v) in out.chunks_mut(ch).zip(&mono) {
                        // Left and right; other speakers stay quiet
                        for (i, s) in frame.iter_mut().enumerate() {
                            *s = $conv(if i < 2 { v.clamp(-1.0, 1.0) } else { 0.0 });
                        }
                    }
                },
                move |e| *failed.lock().unwrap() = Some(e.to_string()),
                None,
            )
        }};
    }
    let stream = match config.sample_format() {
        cpal::SampleFormat::F32 => stream!(f32, |v: f32| v),
        cpal::SampleFormat::I16 => stream!(i16, |v: f32| (v * 32767.0) as i16),
        cpal::SampleFormat::I32 => stream!(i32, |v: f32| (v as f64 * 2147483647.0) as i32),
        cpal::SampleFormat::U16 => stream!(u16, |v: f32| ((v + 1.0) * 32767.5) as u16),
        f => return Err(format!("sound format {} not supported", f)),
    }
    .map_err(|e| e.to_string())?;
    stream.play().map_err(|e| e.to_string())?;
    problem.lock().unwrap().clear();
    while running.load(Ordering::SeqCst) {
        if let Some(e) = failed.lock().unwrap().take() {
            return Err(e);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Down to 16 or 8 kHz and back: what is in the band stays, what is above it is gone
    #[test]
    fn fewer_samples_keep_the_band() {
        let level = |v: &[f32]| (v[v.len() / 2..].iter().map(|x| x * x).sum::<f32>() / (v.len() / 2) as f32).sqrt();
        for (target, keep, gone) in [(16_000, [300.0, 2700.0, 6000.0], [9000.0, 12_000.0]), (8_000, [300.0, 1500.0, 3000.0], [5000.0, 7000.0])] {
            for (freq, kept) in keep.iter().map(|f| (*f, true)).chain(gone.iter().map(|f| (*f, false))) {
                let tone: Vec<f32> = (0..48_000).map(|i| (2.0 * std::f32::consts::PI * freq * i as f32 / 48_000.0).sin() * 0.5).collect();
                let (mut d, mut u) = (Decimator::default(), Interpolator::default());
                let (mut low, mut back) = (Vec::new(), Vec::new());
                let mut low_rate = 0;
                let mut back_rate = 0;
                for block in tone.chunks(480) {
                    let n = low.len();
                    low_rate = d.run(block, 48_000, target, &mut low);
                    back_rate = u.run(&low[n..].to_vec(), low_rate, &mut back);
                }
                assert_eq!((low_rate, back_rate), (target, 32_000));
                let ratio = level(&back) / level(&tone);
                if kept {
                    assert!((0.97..1.03).contains(&ratio), "{} Hz at {}: {}", freq, target, ratio);
                } else {
                    assert!(ratio < 0.01, "{} Hz at {}: {}", freq, target, ratio);
                }
            }
        }
        // Full: nothing is done
        let (mut d, mut out) = (Decimator::default(), Vec::new());
        assert_eq!(d.run(&[0.25; 10], 48_000, 0, &mut out), 48_000);
        assert_eq!(out, [0.25; 10]);
    }

    #[test]
    fn the_speaker_is_not_the_cable() {
        let (input, output) = ("CABLE Input (VB-Audio Virtual Cable)", "CABLE Output (VB-Audio Virtual Cable)");
        assert!(into_cable(input, input, ""));
        assert!(into_cable(input, "", output));
        assert!(!into_cable("Speakers (Realtek(R) Audio)", input, output));
        assert!(!into_cable("CABLE-B Input (VB-Audio Cable B)", input, output));
        assert!(!into_cable("Speakers (4- USB Audio Device)", input, "Microphone (4- USB Audio Device)"));
        assert!(!into_cable("", "", ""));
    }

    /// Ten minutes between two sound cards that differ by `ppm`, with packets up to `jitter`
    /// seconds late. Returns (seconds of silence after the start, error of a 700 Hz tone in dB,
    /// the most seconds waiting).
    fn run(ppm: f64, jitter: f64, out_rate: u32) -> (f64, f64, f64) {
        let mut p = Player::default();
        let in_rate = 48_000.0 * (1.0 + ppm * 1e-6);
        let (mut sent, mut n, mut seed) = (0u64, 0u64, 1u64);
        let (mut silent, mut most) = (0.0, 0.0f64);
        let mut out = [0.0f32; 441];
        let mut tail = Vec::new();
        let total = 600.0;
        loop {
            let now = n as f64 / out_rate as f64;
            if now > total {
                break;
            }
            // Packets of 10 ms that should have arrived by now
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let late = jitter * (seed >> 33) as f64 / (1u64 << 31) as f64;
            while (sent + 480) as f64 / in_rate + late <= now {
                p.push((sent..sent + 480).map(|i| ((i as f64 * 700.0 / 48_000.0).fract() * std::f64::consts::TAU).sin() as f32 * 0.5), 48_000);
                sent += 480;
            }
            p.pull(&mut out, out_rate);
            most = most.max(p.waiting());
            if now > 20.0 {
                silent += out.iter().filter(|v| v.abs() < 1e-9).count() as f64 / out_rate as f64;
            }
            if now > total - 0.5 {
                tail.extend(out);
            }
            n += out.len() as u64;
        }
        // What is left after taking the best-fitting sine out
        let fit = |f: f64| {
            let (mut s, mut c, mut e, mut n) = (0.0, 0.0, 0.0, 0.0);
            for (i, &v) in tail.iter().enumerate() {
                // (faded in and out, so part cycles at the ends do not count)
                let w = (i as f64 / tail.len() as f64 * std::f64::consts::PI).sin().powi(4);
                let v = v as f64 * w;
                n += w;
                let (a, b) = (i as f64 * f / out_rate as f64 * std::f64::consts::TAU).sin_cos();
                s += v * a;
                c += v * b;
                e += v * v / w.max(1e-12);
            }
            1.0 - 2.0 * (s * s + c * c) / n / e
        };
        let left = (-300..300).map(|k| fit(700.0 + k as f64 * 0.01)).fold(1.0, f64::min);
        (silent, 10.0 * left.max(1e-12).log10(), most)
    }

    #[test]
    fn two_sound_cards_stay_together() {
        for (ppm, jitter, rate) in [(0.0, 0.0, 48_000), (200.0, 0.03, 44_100), (-200.0, 0.03, 48_000)] {
            let (silent, err, most) = run(ppm, jitter, rate);
            assert!(silent < 0.01, "{} ppm: {} s silent", ppm, silent);
            assert!(err < -30.0, "{} ppm: tone error {} dB", ppm, err);
            assert!(most < 0.2, "{} ppm: {} s waiting", ppm, most);
        }
    }

    /// Our own decoder reads the sidetone
    #[test]
    fn sidetone_sends_the_text() {
        let mut p = Player::default();
        (p.side.wpm, p.side.pitch) = (25.0, 650.0);
        p.side.add("CQ DE WR9R ");
        p.side.add("WR9R K ");
        let mut out = vec![0.0f32; 48_000];
        // Not before the radio sends
        p.pull(&mut out, 48_000);
        assert!(out.iter().all(|v| *v == 0.0));
        let mut d = crate::cwdecode::CwDecoder::new(48_000);
        let (mut text, mut seed) = (String::new(), 1u64);
        for i in 0..15 {
            p.side.going = i > 0;
            p.pull(&mut out, 48_000);
            // (the decoder measures the signal against noise, so it gets some)
            for v in out.iter_mut() {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                *v += ((seed >> 40) as f32 / (1u64 << 24) as f32 - 0.5) * 0.02;
            }
            text += &d.push(&out, 600.0);
        }
        assert_eq!(text.trim(), "CQ DE WR9R WR9R K");
        assert!((d.heard().tone_hz - 650.0).abs() < 3.0);
        // TUNE: a steady tone, then quiet
        p.side.carrier = true;
        p.pull(&mut out, 48_000);
        assert!(out[40_000..].iter().fold(0.0f32, |m, v| m.max(*v)) > 0.24);
        p.side.carrier = false;
        p.pull(&mut out, 48_000);
        assert!(out[1_000..].iter().all(|v| *v == 0.0));
        // Esc: the rest is dropped
        p.side.add("PARIS PARIS");
        p.pull(&mut out, 48_000);
        p.side.clear();
        p.pull(&mut out, 48_000);
        assert!(out[1_000..].iter().all(|v| *v == 0.0));
    }

    /// One transmission of a program after another: each is played as soon as the first one
    #[test]
    fn many_transmissions_do_not_add_delay() {
        let mut p = Player::default();
        let mut out = [0.0f32; 480];
        let mut delays = Vec::new();
        for _ in 0..12 {
            p.clear(); // (as at keying)
            let mut first = None;
            for i in 0..100 {
                p.push(std::iter::repeat_n(0.5, 480), 48_000);
                p.pull(&mut out, 48_000);
                if first.is_none() && out.iter().any(|v| *v > 0.1) {
                    first = Some(i * 10);
                }
            }
            delays.push(first.unwrap());
            for _ in 0..60 {
                p.pull(&mut out, 48_000); // (it ends)
            }
        }
        println!("delays in ms: {:?}", delays);
        assert!(delays.iter().all(|d| *d <= delays[0] && *d < 70), "{:?}", delays);
    }

    #[test]
    fn the_delay_comes_back_down() {
        let mut p = Player::default();
        let mut out = [0.0f32; 480];
        // A bad patch: it runs dry again and again, and waits the most
        for _ in 0..20 {
            for _ in 0..30 {
                p.push(std::iter::repeat_n(0.5, 480), 48_000);
                p.pull(&mut out, 48_000);
            }
            for _ in 0..(p.wait_ms() / 10 + 5) {
                p.pull(&mut out, 48_000);
            }
        }
        assert_eq!(p.wait_ms(), 400, "the most");
        // Then five clean minutes, 10 ms at a time
        for _ in 0..30_000 {
            p.push(std::iter::repeat_n(0.5, 480), 48_000);
            p.pull(&mut out, 48_000);
        }
        assert!(p.wait_ms() <= 50, "back to {} ms", p.wait_ms());
        assert!(p.waiting() < 0.08, "and the sound itself waits {} s", p.waiting());
    }

    #[test]
    fn a_stall_is_got_over() {
        let mut p = Player::default();
        let mut out = [0.0f32; 480];
        let mut step = |p: &mut Player, packets: usize| {
            for _ in 0..packets {
                p.push(std::iter::repeat_n(0.5, 480), 48_000);
            }
            p.pull(&mut out, 48_000);
            out[479]
        };
        for _ in 0..50 {
            step(&mut p, 1);
        }
        assert!((step(&mut p, 1) - 0.5).abs() < 0.01);
        // Nothing for half a second: silence, without a click
        for _ in 0..50 {
            step(&mut p, 0);
        }
        assert_eq!(step(&mut p, 0), 0.0);
        // All of it at once: only a little is kept, so the sound is not late from then on
        step(&mut p, 50);
        for _ in 0..20 {
            step(&mut p, 1);
        }
        assert!((step(&mut p, 1) - 0.5).abs() < 0.01 && p.waiting() < 0.25);
        p.volume = 0.0;
        assert_eq!(step(&mut p, 1), 0.0);
    }
}
