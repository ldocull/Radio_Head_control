//! How far an RTL-SDR has drifted, measured against the radio itself.
//!
//! The same signals arrive twice: through the dongle, at the frequencies its cheap crystal
//! gives them, and through the radio's sound, where the pitch tells the frequency by the
//! radio's own reference. Laid over each other they match at one shift, and that shift is
//! the dongle's error. It is the same on every band and in every mode, as the dongle always
//! listens at the radio's IF.
//!
//! The match is made on the waves themselves (the cross-ambiguity of the two, over delay and
//! shift), with each station brought to the same level first. So a station is not taken for
//! its neighbour, however strong: the keying does not fit. What does not match clearly gives
//! no measurement, and only measurements that agree with each other give a result.

use crate::audio;
use crate::comms::RigState;
use crate::cwdecode::Decimator;
use crate::skimmer::Feed;
use rustfft::{num_complex::Complex32, Fft, FftPlanner};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Seconds compared at a time (whole, so that whole Hz are whole bins), and how often
const SECS: usize = 6;
const EVERY: Duration = Duration::from_secs(3);
/// The widest slice of the sound that is compared, Hz
const SLICE: i32 = 500;
/// The two may be this far apart in time, seconds
const APART: f32 = 0.8;
/// A match stands this far above the average, and above the next best shift (in power)
const CLEAR: f32 = 30.0;
const BEST: f32 = 1.6;
/// Measurements that agree are this close, Hz; how many it takes, and for how long they count
const AGREE: f32 = 6.0;
const ENOUGH: usize = 4;
/// ... out of the last so many
const LAST: usize = 7;
const RECENT: Duration = Duration::from_secs(90);
const AFTER_TX: Duration = Duration::from_millis(300);

/// Where the radio is
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Tuned {
    vfo: i64,
    cw: bool,
    /// Frequency less VFO A of the sound's 0 Hz, and whether the pitch rises with frequency
    base: i32,
    up: bool,
    /// The filter, audio Hz
    lo: i32,
    hi: i32,
}

impl Tuned {
    /// None where it cannot be measured
    pub fn new(vfo: i64, mode: Option<u8>, pitch: Option<u32>, center: Option<u32>, bw: Option<u32>) -> Option<Self> {
        let known = |v: Option<u32>| v.map(|v| v as i32).filter(|&v| v > 0);
        let (base, up, cw) = match mode? {
            // (the pitch must be known, not guessed: it goes into the result)
            3 => (-known(pitch)?, true, true),
            7 => (known(pitch)?, false, true),
            2 => (0, true, false),
            1 => (0, false, false),
            _ => return None,
        };
        let mid = known(center).unwrap_or(if cw { known(pitch)? } else { 1500 });
        // A shifted passband may move the radio's IF as well
        if cw && (mid - known(pitch)?).abs() > 30 {
            return None;
        }
        let bw = known(bw).unwrap_or(if cw { 400 } else { 2400 });
        Some(Tuned { vfo, cw, base, up, lo: (mid - bw / 2).max(100), hi: (mid + bw / 2).min(3500) })
    }
}

/// Bring each part of a spectrum to the same level: every value over the average around it.
fn level(v: &mut [Complex32], reach: usize) {
    let mut sums = Vec::with_capacity(v.len() + 1);
    let mut s = 0.0f64;
    sums.push(0.0);
    for c in v.iter() {
        s += c.norm_sqr() as f64;
        sums.push(s);
    }
    let n = v.len();
    let floor = s / n as f64 * 1e-6 + 1e-30;
    for (i, c) in v.iter_mut().enumerate() {
        let (a, b) = (i.saturating_sub(reach), (i + reach + 1).min(n));
        *c *= ((sums[b] - sums[a]) / (b - a) as f64 + floor).sqrt().recip() as f32;
    }
}

/// Compares them. (Apart from the thread, for the tests.)
pub struct Matcher {
    plans: FftPlanner<f32>,
    /// Where in time they matched last, in steps of the comparison
    delay: Option<i32>,
    missed: u32,
}

/// A match: the shift in Hz to add to what the dongle shows, and how clear it was
#[derive(Clone, Copy, Debug)]
pub struct Match {
    pub hz: f32,
    pub clear: f32,
    pub best: f32,
}

impl Matcher {
    pub fn new() -> Self {
        Matcher { plans: FftPlanner::new(), delay: None, missed: 0 }
    }

    fn spectrum(&mut self, v: impl Iterator<Item = Complex32>, n: usize) -> Vec<Complex32> {
        let fft: Arc<dyn Fft<f32>> = self.plans.plan_fft_forward(n);
        let mut b: Vec<Complex32> = v
            .take(n)
            .enumerate()
            .map(|(i, s)| s * (0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / n as f32).cos()))
            .collect();
        b.resize(n, Complex32::default());
        fft.process(&mut b);
        b
    }

    /// `iq` and `sound`: the last SECS seconds of each, at whole Hz of rate. `offset`: the
    /// I/Q's middle less VFO A, as displayed now. `range`: how far off it can be.
    pub fn compare(&mut self, iq: &[Complex32], sound: &[f32], tuned: &Tuned, offset: i32, range: i32) -> Option<Match> {
        let s = SECS as i32;
        let a = self.spectrum(sound.iter().map(|&x| Complex32::new(x, 0.0)), sound.len());
        let b = self.spectrum(iq.iter().copied(), iq.len());
        // The slice with the most in it
        let (mut lo, mut hi) = (tuned.lo, tuned.hi);
        if hi - lo > SLICE {
            let power = |f: i32| a[(f * s) as usize..((f + SLICE) * s) as usize].iter().map(|c| c.norm_sqr() as f64).sum::<f64>();
            lo = (lo..=hi - SLICE).step_by(50).max_by(|&x, &y| power(x).total_cmp(&power(y)))?;
            hi = lo + SLICE;
        }
        if hi - lo < 40 || hi as usize * SECS >= a.len() / 2 {
            return None;
        }
        // Both as the band has it, from the VFO; the slice's middle becomes 0
        let mut a: Vec<Complex32> = a[(lo * s) as usize..(hi * s) as usize].to_vec();
        let (from, _to) = if tuned.up { (tuned.base + lo, tuned.base + hi) } else { (tuned.base - hi, tuned.base - lo) };
        if !tuned.up {
            // (one bin further, as the ends change places)
            a = (0..a.len()).map(|i| if i == 0 { Complex32::default() } else { a[a.len() - i].conj() }).collect();
        }
        let wide = hi - lo + 2 * range;
        let mut b: Vec<Complex32> = (0..wide * s)
            .map(|i| b[((from - range - offset) * s + i).rem_euclid(b.len() as i32) as usize])
            .collect();
        level(&mut a, 25 * SECS);
        level(&mut b, 25 * SECS);
        let n = ((wide + hi - lo) as usize * SECS).next_power_of_two();
        let back = self.plans.plan_fft_inverse(n);
        let time = |v: &[Complex32]| {
            let mut t = vec![Complex32::default(); n];
            let half = v.len() / 2;
            for (i, c) in v.iter().enumerate() {
                t[(i + n - half) % n] = *c;
            }
            back.process(&mut t);
            t
        };
        let (a, b) = (time(&a), time(&b));

        // Over the delay: their product turns at the shift
        let per_s = n as f32 / SECS as f32;
        let step = ((per_s * 0.5 / (hi - lo) as f32) as i32).max(1);
        let all = (APART * per_s) as i32;
        let delays = match self.delay {
            Some(d) => (d - (0.06 * per_s) as i32).max(-all)..=(d + (0.06 * per_s) as i32).min(all),
            None => -all..=all,
        };
        let fft = self.plans.plan_fft_forward(n);
        let reach = range * s;
        let mut top = vec![(0.0f32, 0i32); (2 * reach + 1) as usize];
        let (mut sum, mut count) = (0.0f64, 0usize);
        let mut work = vec![Complex32::default(); n];
        let mut scratch = vec![Complex32::default(); fft.get_inplace_scratch_len()];
        for d in delays.step_by(step as usize) {
            // (positive: the sound is later)
            let cut = d.rem_euclid(n as i32) as usize;
            for (w, (x, y)) in work.iter_mut().zip(a.iter().zip(b[n - cut..].iter().chain(&b[..n - cut]))) {
                *w = x * y.conj();
            }
            fft.process_with_scratch(&mut work, &mut scratch);
            for (i, t) in top.iter_mut().enumerate() {
                let p = work[(i as i32 - reach).rem_euclid(n as i32) as usize].norm_sqr();
                sum += p as f64;
                if p > t.0 {
                    *t = (p, d);
                }
            }
            count += top.len();
        }
        let mean = (sum / count.max(1) as f64) as f32 + 1e-30;
        let i = (0..top.len()).max_by(|&x, &y| top[x].0.total_cmp(&top[y].0))?;
        let apart = 15 * SECS;
        let next = top.iter().enumerate().filter(|(k, _)| k.abs_diff(i) > apart).fold(1e-30f32, |m, (_, t)| m.max(t.0));
        let part = if i > 0 && i + 1 < top.len() {
            let (l, m, r) = (top[i - 1].0.sqrt(), top[i].0.sqrt(), top[i + 1].0.sqrt());
            (0.5 * (l - r) / (l - 2.0 * m + r).min(-1e-20)).clamp(-0.5, 0.5)
        } else {
            0.0
        };
        let m = Match { hz: (i as f32 + part - reach as f32) / s as f32, clear: top[i].0 / mean, best: top[i].0 / next };
        let good = m.clear >= CLEAR && m.best >= BEST && m.hz.abs() < range as f32 - 3.0;
        if good {
            self.delay = Some(top[i].1);
            self.missed = 0;
            return Some(m);
        }
        self.missed += 1;
        if self.missed % 3 == 0 {
            self.delay = None;
        }
        None
    }
}

/// What came out, for the screen
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Drift {
    /// The whole correction the display should have, Hz
    pub hz: f32,
    /// Measured in CW, where the radio's IF is on the VFO
    pub cw: bool,
    pub at: Instant,
    /// Each result has its own number
    pub number: u64,
}

/// What the measurements that agree say.
fn agreed(list: &VecDeque<(Instant, f32)>) -> Option<f32> {
    let mut v: Vec<f32> = list.iter().map(|m| m.1).collect();
    v.sort_by(f32::total_cmp);
    // The largest group within AGREE of each other
    let (mut best, mut j) = ((0, 0), 0);
    for i in 0..v.len() {
        j = j.max(i);
        while j < v.len() && v[j] - v[i] <= 2.0 * AGREE {
            j += 1;
        }
        if j - i > best.1 - best.0 {
            best = (i, j);
        }
    }
    let n = best.1 - best.0;
    (n >= ENOUGH && n * 10 >= v.len() * 6).then(|| v[best.0 + n / 2])
}

/// The correction for the next step of continuous compensation, from what it is now: part of
/// the way, so nothing jumps under the mouse. None: close enough.
pub fn next_step(now: i32, wanted: f32) -> Option<i32> {
    let off = wanted - now as f32;
    (off.abs() >= 2.0).then(|| now + (off * 0.5).clamp(-20.0, 20.0).round() as i32)
}

/// How long the dongle has been running, and how it drifted meanwhile.
#[derive(Default)]
pub struct WarmUp {
    on: Option<Instant>,
    /// Last seen sending
    seen: Option<Instant>,
    /// (seconds since it was turned on, whole correction), one a minute at most
    list: Vec<(u64, f32)>,
}

/// A pause shorter than this (other settings, a reconnect) does not cool it down
const PAUSE: Duration = Duration::from_secs(120);

impl WarmUp {
    /// `sending`: its data comes in now
    pub fn tick(&mut self, now: Instant, sending: bool, drift: Option<Drift>) {
        if sending {
            if self.seen.is_none_or(|s| now.duration_since(s) > PAUSE) {
                *self = WarmUp { on: Some(now), ..Default::default() };
            }
            self.seen = Some(now);
        } else if self.seen.is_some_and(|s| now.duration_since(s) > PAUSE) {
            *self = Default::default();
        }
        let Some(on) = self.on else { return };
        // (measured since then, and just now)
        if let Some(d) = drift.filter(|d| d.at >= on && now.duration_since(d.at) < Duration::from_secs(10)) {
            let secs = d.at.duration_since(on).as_secs();
            if self.list.last().is_none_or(|l| secs / 60 > l.0 / 60) && self.list.len() < 3000 {
                self.list.push((secs, d.hz));
            }
        }
    }

    pub fn secs(&self, now: Instant) -> Option<u64> {
        self.on.map(|t| now.duration_since(t).as_secs())
    }

    /// Some of the list, closer together at the start: (seconds, whole correction)
    pub fn story(&self) -> Vec<(u64, f32)> {
        const AT: [u64; 17] = [0, 1, 2, 3, 5, 7, 10, 15, 20, 30, 45, 60, 90, 120, 180, 240, 360];
        AT.iter()
            .enumerate()
            .filter_map(|(i, m)| {
                let next = AT.get(i + 1).copied().unwrap_or(u64::MAX / 60);
                self.list.iter().find(|l| l.0 >= m * 60 && l.0 < next * 60).copied()
            })
            .collect()
    }
}

/// Minutes and seconds, or with hours
pub fn clock(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 { format!("{}:{:02}:{:02}", h, m, s) } else { format!("{}:{:02}", m, s) }
}

#[derive(Default)]
pub struct DriftMeter {
    device: String,
    range: i32,
    running: Arc<AtomicBool>,
    /// The I/Q's middle less VFO A as displayed, and the drift correction in it
    offset: Arc<AtomicI32>,
    applied: Arc<AtomicI32>,
    out: Arc<Mutex<(Option<Drift>, String)>>,
}

impl DriftMeter {
    pub fn set_offset(&self, offset: i32, applied: i32) {
        self.offset.store(offset, Ordering::Relaxed);
        self.applied.store(applied, Ordering::Relaxed);
    }

    /// The last result, and what it is waiting for
    pub fn result(&self) -> (Option<Drift>, String) {
        self.out.lock().unwrap().clone()
    }

    /// Compare the I/Q with this sound input; None stops. `range`: how far off the dongle can
    /// be, Hz. When it changes: the feed for the I/Q, or none.
    pub fn set(&mut self, device: Option<&str>, range: i32, rig: &Arc<Mutex<RigState>>, ctx: &egui::Context) -> Option<Option<Feed>> {
        let want = device.unwrap_or("");
        if want == self.device && (range == self.range || want.is_empty()) {
            return None;
        }
        self.running.store(false, Ordering::SeqCst);
        self.device = want.to_string();
        self.range = range;
        self.out = Default::default();
        if want.is_empty() {
            return Some(None);
        }
        self.running = Arc::new(AtomicBool::new(true));
        let (tx, rx) = mpsc::sync_channel::<Block>(256);
        let (feed, iq) = Feed::pair(64);
        {
            // (one line for both, so they stay in step)
            let tx = tx.clone();
            thread::spawn(move || {
                while let Ok((s, rate)) = iq.recv() {
                    let _ = tx.try_send(Block::Iq(s, rate));
                }
            });
        }
        let (running, device) = (Arc::clone(&self.running), self.device.clone());
        thread::spawn(move || {
            let note = tx.clone();
            audio::read_input(
                &device,
                &running,
                |text, ok| {
                    let _ = note.try_send(Block::Note(if ok { String::new() } else { text }));
                },
                |sound, rate| {
                    let _ = tx.try_send(Block::Sound(sound.to_vec(), rate));
                },
            );
        });
        let work = Work {
            running: Arc::clone(&self.running),
            rig: Arc::clone(rig),
            ctx: ctx.clone(),
            offset: Arc::clone(&self.offset),
            applied: Arc::clone(&self.applied),
            out: Arc::clone(&self.out),
            range,
            iq: Half::default(),
            sound: Half::default(),
            tuned: None,
            matcher: Matcher::new(),
            found: VecDeque::new(),
            since: Instant::now(),
            tried: Instant::now(),
            number: 0,
        };
        thread::spawn(move || work.run(rx));
        Some(Some(feed))
    }
}

enum Block {
    Iq(Vec<Complex32>, u32),
    Sound(Vec<f32>, u32),
    Note(String),
}

/// One of the two, at a lower rate
struct Half<T> {
    from: u32,
    rate: usize,
    low: Option<Decimator<T>>,
    buf: VecDeque<T>,
}

impl<T> Default for Half<T> {
    fn default() -> Self {
        Half { from: 0, rate: 0, low: None, buf: VecDeque::new() }
    }
}

impl<T: Copy + std::ops::Mul<f32, Output = T> + std::iter::Sum> Half<T> {
    fn push(&mut self, v: &[T], rate: u32, wanted: u32) {
        if rate != self.from {
            // (a whole number of samples a second, or whole Hz are not whole bins)
            let keep = (1..=(rate / wanted).max(1)).rev().find(|k| rate % k == 0).unwrap_or(1);
            self.from = rate;
            self.rate = (rate / keep) as usize;
            self.low = (keep > 1).then(|| Decimator::new(rate as f32, 0.42 * self.rate as f32, keep as usize, keep as usize * 12 + 1));
            self.buf.clear();
        }
        match &mut self.low {
            Some(d) => self.buf.extend(v.iter().filter_map(|&x| d.push(x))),
            None => self.buf.extend(v),
        }
        let over = self.buf.len().saturating_sub(self.rate * SECS);
        self.buf.drain(..over);
    }

    fn full(&self) -> bool {
        self.rate > 0 && self.buf.len() >= self.rate * SECS
    }
}

struct Work {
    running: Arc<AtomicBool>,
    rig: Arc<Mutex<RigState>>,
    ctx: egui::Context,
    offset: Arc<AtomicI32>,
    applied: Arc<AtomicI32>,
    out: Arc<Mutex<(Option<Drift>, String)>>,
    range: i32,
    iq: Half<Complex32>,
    sound: Half<f32>,
    tuned: Option<Tuned>,
    matcher: Matcher,
    found: VecDeque<(Instant, f32)>,
    /// Not before: it transmits, or has just been tuned
    since: Instant,
    tried: Instant,
    number: u64,
}

impl Work {
    fn run(mut self, rx: mpsc::Receiver<Block>) {
        while let Ok(b) = rx.recv() {
            if !self.running.load(Ordering::SeqCst) {
                break;
            }
            let (tuned, is_tx) = {
                let st = self.rig.lock().unwrap();
                (Tuned::new(st.frequency, st.mode_a, st.cw_pitch_hz, st.center_hz, st.bw_hz), st.is_tx || !st.connected)
            };
            let now = Instant::now();
            if tuned != self.tuned || is_tx {
                // CW and voice each for itself
                if tuned.is_some_and(|t| self.tuned.is_none_or(|o| o.cw != t.cw)) {
                    self.found.clear();
                }
                self.tuned = tuned.or(self.tuned.filter(|_| is_tx));
                self.since = now + AFTER_TX;
                self.iq.buf.clear();
                self.sound.buf.clear();
            }
            if now < self.since {
                continue;
            }
            match b {
                Block::Iq(s, rate) => self.iq.push(&s, rate, 16_000),
                Block::Sound(s, rate) => self.sound.push(&s, rate, 12_000),
                Block::Note(n) => self.say(n),
            }
            if self.iq.full() && self.sound.full() && now.duration_since(self.tried) >= EVERY {
                self.tried = now;
                self.measure();
            }
        }
    }

    fn say(&self, note: String) {
        let mut o = self.out.lock().unwrap();
        if self.running.load(Ordering::SeqCst) && o.1 != note {
            o.1 = note;
            drop(o);
            self.ctx.request_repaint();
        }
    }

    fn measure(&mut self) {
        let Some(tuned) = self.tuned else { return };
        let applied = self.applied.load(Ordering::Relaxed);
        let offset = self.offset.load(Ordering::Relaxed);
        let found = self.matcher.compare(self.iq.buf.make_contiguous(), self.sound.buf.make_contiguous(), &tuned, offset, self.range);
        let now = Instant::now();
        while self.found.len() >= LAST || self.found.front().is_some_and(|f| now.duration_since(f.0) > RECENT) {
            self.found.pop_front();
        }
        let Some(m) = found else { return };
        self.found.push_back((now, applied as f32 + m.hz));
        if let Some(hz) = agreed(&self.found) {
            self.number += 1;
            if self.running.load(Ordering::SeqCst) {
                self.out.lock().unwrap().0 = Some(Drift { hz, cw: tuned.cw, at: now, number: self.number });
                self.ctx.request_repaint();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cwdecode::tests::{audio as keyed, Rng, Sent, PLAIN};

    const IQ: usize = 16_000;
    const SND: usize = 12_000;
    /// (both rates divide it)
    const AIR: u32 = 48_000;

    fn turn(at: f64, i: usize) -> Complex32 {
        Complex32::from_polar(1.0, ((at * i as f64 / AIR as f64).fract() * std::f64::consts::TAU) as f32)
    }

    /// The band around the VFO, SECS + 1 long, of CW at (Hz, strength, WPM)
    fn band(stations: &[(f64, f32, f32)], noise: f32, seed: u64) -> Vec<Complex32> {
        let n = AIR as usize * (SECS + 1);
        let mut r = Rng(seed * 77 + 5);
        let mut air: Vec<Complex32> = (0..n).map(|_| Complex32::new(r.normal(), r.normal()) * noise).collect();
        for (k, &(at, a, wpm)) in stations.iter().enumerate() {
            if wpm == 0.0 {
                air.iter_mut().enumerate().for_each(|(i, o)| *o += turn(at, i) * a);
                continue;
            }
            let text = ["TNX FER CALL OM UR 579 IN IOWA", "CQ TEST W1AW W1AW TEST CQ CQ", "QRZ DE WR9R UP 5 QSL VIA BURO", "=== 73 ES GL DE W1AW SK EE"][(k + seed as usize) % 4];
            let v = keyed(text, &Sent { wpm, snr: 90.0, tone: AIR as f32 / 4.0, rate: AIR, ..PLAIN });
            let mut lp = Decimator::new(AIR as f32, 300.0, 1, 201);
            for (i, o) in air.iter_mut().enumerate() {
                let s = v.get(i + AIR as usize * 3 / 2).copied().unwrap_or(0.0);
                *o += lp.push(turn(-(AIR as f64) / 4.0, i) * s).unwrap_or_default() * turn(at, i) * a * 20.0;
            }
        }
        air
    }

    /// As the dongle has it, `off` Hz from the truth, with its own noise
    fn dongle(air: &[Complex32], off: f64, noise: f32) -> Vec<Complex32> {
        let mut r = Rng(31);
        let mut d = Decimator::new(AIR as f32, 6_700.0, AIR as usize / IQ, 61);
        let v: Vec<Complex32> = air.iter().enumerate().filter_map(|(i, &s)| d.push(s * turn(-off, i))).map(|s| s + Complex32::new(r.normal(), r.normal()) * noise).collect();
        v[v.len() - IQ * SECS..].to_vec()
    }

    /// As the radio plays it, `late` seconds later
    fn radio(air: &[Complex32], t: &Tuned, late: f32, noise: f32) -> Vec<f32> {
        let mut r = Rng(97);
        let mid = (t.lo + t.hi) as f64 / 2.0;
        let rf = t.base as f64 + if t.up { mid } else { -mid };
        let mut f = Decimator::new(AIR as f32, (t.hi - t.lo) as f32 / 2.0, 1, 401);
        let mut agc = 1e-6f32;
        let all: Vec<f32> = air
            .iter()
            .enumerate()
            .filter_map(|(i, &s)| f.push(s * turn(-rf, i)).map(|z| (i, z)))
            .map(|(i, z)| {
                let s = if t.up { (z * turn(mid, i)).re } else { (z.conj() * turn(mid, i)).re };
                agc = (agc * 0.99998).max(s.abs());
                0.2 * s / agc
            })
            .step_by(AIR as usize / SND)
            .map(|s| s + r.normal() * noise)
            .collect();
        let end = all.len() - (late * SND as f32) as usize;
        all[end - SND * SECS..end].to_vec()
    }

    fn cw(up: bool) -> Tuned {
        Tuned::new(14_030_000, Some(if up { 3 } else { 7 }), Some(600), Some(600), Some(400)).unwrap()
    }

    #[test]
    fn finds_the_drift() {
        for (what, stations, noise, up, off) in [
            ("one station", vec![(20.0, 0.1, 22.0)], 0.02, true, 85.0),
            ("CW-R", vec![(-35.0, 0.1, 25.0)], 0.02, false, -120.0),
            ("a stronger one beside the filter", vec![(-50.0, 0.03, 20.0), (260.0, 1.0, 26.0), (-330.0, 0.6, 30.0)], 0.01, true, 100.0),
            ("two in the filter", vec![(-90.0, 0.1, 20.0), (110.0, 0.05, 27.0), (350.0, 0.2, 24.0)], 0.02, true, -210.0),
            ("WWV", vec![(0.0, 0.1, 0.0)], 0.02, true, 33.0),
            ("only the band's noise", vec![], 0.05, true, 57.0),
            ("a noisy dongle", vec![(25.0, 0.02, 21.0)], 0.01, true, 140.0),
            ("none at all", vec![(40.0, 0.1, 18.0)], 0.02, true, 0.0),
        ] {
            let t = cw(up);
            for seed in 1..4 {
                let air = band(&stations, noise, seed);
                let (i, s) = (dongle(&air, off, 0.004), radio(&air, &t, 0.17, 0.002));
                let i = if what == "a noisy dongle" { dongle(&air, off, 0.03) } else { i };
                let mut m = Matcher::new();
                // (first with a display that is 40 Hz off already, then again in step)
                for offset in [40, 0] {
                    let i: Vec<Complex32> = if offset == 0 { i.clone() } else { i.iter().enumerate().map(|(k, &x)| x * Complex32::from_polar(1.0, -((offset as f64 * k as f64 / IQ as f64).fract() * std::f64::consts::TAU) as f32)).collect() };
                    let got = m.compare(&i, &s, &t, offset, 330);
                    println!("{} {}: {:?}", what, seed, got);
                    let g = got.unwrap_or_else(|| panic!("{} {}", what, seed));
                    assert!((g.hz as f64 - off).abs() < 1.5, "{} {}: {:?} for {}", what, seed, g, off);
                }
            }
        }
    }

    #[test]
    fn what_does_not_match_gives_nothing() {
        let t = cw(true);
        for seed in 1..6 {
            // The sound of another band than the dongle's
            let a = band(&[(20.0, 0.1, 22.0)], 0.02, seed);
            let b = band(&[(-60.0, 0.1, 25.0), (200.0, 0.3, 19.0)], 0.02, seed + 1);
            let got = Matcher::new().compare(&dongle(&a, 50.0, 0.004), &radio(&b, &t, 0.1, 0.002), &t, 0, 330);
            assert!(got.is_none(), "{:?}", got);
            // A carrier in each, and two of them on the band: which is it?
            let c = band(&[(0.0, 0.1, 0.0), (240.0, 0.1, 0.0)], 0.002, seed);
            let got = Matcher::new().compare(&dongle(&c, 50.0, 0.02), &radio(&c, &t, 0.1, 0.02), &t, 0, 330);
            println!("carriers: {:?}", got);
            assert!(got.is_none_or(|g| (g.hz - 50.0).abs() < 1.5), "{:?}", got);
        }
        // Nothing on either
        let got = Matcher::new().compare(&vec![Complex32::default(); IQ * SECS], &vec![0.0; SND * SECS], &t, 0, 330);
        assert!(got.is_none());
    }

    /// WWV with nothing else in common: the dongle's noise is its own
    #[test]
    fn a_carrier_alone_will_do() {
        let t = cw(true);
        for seed in 1..6 {
            let c = band(&[(0.0, 0.1, 0.0)], 0.0, seed);
            let got = Matcher::new().compare(&dongle(&c, 11.6, 0.01), &radio(&c, &t, 0.1, 0.02), &t, 0, 330);
            assert!(got.is_some_and(|g| (g.hz - 11.6).abs() < 0.5), "{:?}", got);
        }
    }

    #[test]
    fn where_it_can_be_measured() {
        let t = |mode, pitch, center| Tuned::new(7_030_000, Some(mode), pitch, center, Some(400));
        assert!(t(3, Some(600), Some(600)).is_some() && t(7, Some(500), Some(500)).is_some());
        assert!(t(3, None, Some(600)).is_none() && t(3, Some(600), Some(800)).is_none());
        assert!(t(6, Some(600), None).is_none() && t(4, Some(600), None).is_none());
        assert!(t(2, None, Some(1500)).is_some_and(|t| !t.cw && t.base == 0));
    }

    #[test]
    fn the_warm_up_is_kept() {
        let t0 = Instant::now();
        let s = Duration::from_secs;
        let mut w = WarmUp::default();
        w.tick(t0, false, None);
        assert!(w.secs(t0).is_none());
        // On after 5 s; a measurement every 3 s from 25 s on, for 70 minutes, with a gap
        for i in 5..4200u64 {
            let now = t0 + s(i);
            let d = (i >= 30 && !(600..840).contains(&i)).then(|| Drift { hz: 100.0 - i as f32 / 60.0, cw: true, at: now, number: i });
            // (a short pause in between, as for new settings)
            w.tick(now, !(2000..2060).contains(&i), d);
        }
        let now = t0 + s(4200);
        assert_eq!(w.secs(now), Some(4195));
        let v = w.story();
        assert_eq!(v[0].0, 25);
        let mins: Vec<u64> = v.iter().map(|x| x.0 / 60).collect();
        assert_eq!(mins, [0, 1, 2, 3, 5, 7, 13, 15, 20, 30, 45, 60]);
        assert!((v[11].1 - 40.0).abs() < 1.5, "{:?}", v);
        // Off for a while: it starts anew
        w.tick(now + s(200), false, None);
        assert!(w.secs(now + s(200)).is_none() && w.story().is_empty());
        w.tick(now + s(300), true, None);
        assert_eq!(w.secs(now + s(310)), Some(10));
        assert_eq!((clock(65), clock(3725)), ("1:05".to_string(), "1:02:05".to_string()));
    }

    #[test]
    fn only_what_agrees_counts() {
        let now = Instant::now();
        let list = |v: &[f32]| v.iter().map(|&x| (now, x)).collect::<VecDeque<_>>();
        assert_eq!(agreed(&list(&[80.0, 82.0, 81.0])), None);
        assert_eq!(agreed(&list(&[80.0, 82.0, 81.0, -200.0, 83.0])), Some(82.0));
        assert_eq!(agreed(&list(&[80.0, 10.0, 81.0, -200.0, 83.0, 44.0, 82.0, 130.0])), None);
        // Step by step to where it should be, and then it rests
        let (mut at, mut n) = (0, 0);
        while let Some(x) = next_step(at, 85.3) {
            assert!((x - at).abs() <= 20 && x != at);
            (at, n) = (x, n + 1);
            assert!(n < 20);
        }
        assert!((at as f32 - 85.3).abs() < 2.0, "{}", at);
    }
}
