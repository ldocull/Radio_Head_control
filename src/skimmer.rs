//! CW skimmer: reads the CW signals nearest the VFO, up to five at once.
//!
//! It listens to the I/Q the panadapter is drawn from (thousands of Hz around the VFO), or
//! where there is none to the radio's own sound, which reaches as far as its filter. Peaks
//! that stand out and are as narrow as CW get a decoder each (cwdecode.rs); what reads as
//! text gets a line, and keeps that line while it lasts, so nothing moves under the mouse.
//! Receive only: while the radio transmits everything waits.
//!
//! Spots help: a signal on the frequency of a fresh CW spot gets its line, with the spotted
//! call, before anything is read. They never touch the text: what is shown as read was read.

use crate::audio;
use crate::comms::RigState;
use crate::cwdecode::{CwDecoder, Decimator};
use rustfft::{num_complex::{Complex32, Complex64}, Fft, FftPlanner};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::f32::consts::PI;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Lines on the deck
pub const LINES: usize = 5;
/// Decoders at work, at most: some signals turn out not to be CW
const CHANNELS: usize = 8;
/// Characters of a line kept
const KEEP_TEXT: usize = 160;
/// A signal must stand this far out of the noise beside it, dB (in about 16 Hz)
const STAND_OUT: f32 = 8.0;
/// Two signals closer than this are one, Hz
const SAME_HZ: f64 = 45.0;
/// The tone the decoders are given
const TONE: f32 = 700.0;
/// Seconds: sound kept for a new decoder to begin with, how often signals are looked for,
/// how long a line stays after its last text and is shown as fresh, how long a signal has to
/// read as text, and how long one that does not is left alone
const BACK: f32 = 6.0;
const LOOK: f64 = 0.5;
const STAY: f64 = 25.0;
const FRESH: f64 = 6.0;
const PROVE: f64 = 16.0;
const SHUN: f64 = 60.0;
/// A spot belongs to a signal this close, Hz (they are rounded to 100, or typed by hand)
const SPOT_HZ: f64 = 200.0;
/// ... and is of use this long
pub const SPOT_AGE: Duration = Duration::from_secs(20 * 60);
/// The receiver settles this long after transmitting
const AFTER_TX: Duration = Duration::from_millis(250);

/// One signal, as shown.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct Line {
    /// Its frequency, Hz (what VFO A must be on in CW to hear it at the pitch)
    pub hz: i64,
    pub wpm: Option<u8>,
    pub text: String,
    /// Nothing new for a while
    #[serde(default)]
    pub quiet: bool,
    /// Who it is, and whether that was read (otherwise a spot says so)
    #[serde(default)]
    pub who: Option<String>,
    #[serde(default)]
    pub read: bool,
}

/// A CW spot
#[derive(Clone, Debug, PartialEq)]
pub struct Known {
    pub call: String,
    pub hz: i64,
    pub age: Duration,
}

/// How the samples relate to the band: rf = base + sign * x, with x their own frequency.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Place {
    pub vfo: f64,
    base: f64,
    sign: f64,
    /// Where to look, in x
    lo: f64,
    hi: f64,
    /// Where the I/Q's middle is, in x: images are mirrored about it
    zero: Option<f64>,
    /// What of that is the correction of a drift: that moves what was shown before
    drift: f64,
}

impl Place {
    /// I/Q with its middle `offset` above VFO A. (The samples are first moved so that x is
    /// the distance from the VFO.)
    pub fn iq(vfo: i64, offset: i32, drift: i32, rate: u32) -> Self {
        let half = (rate as f64 / 2.0 * 0.9).min(10_000.0);
        Place { vfo: vfo as f64, base: vfo as f64, sign: 1.0, lo: -half, hi: half, zero: Some(offset as f64), drift: drift as f64 }
    }

    /// The radio's sound. None in modes where a tone's pitch does not tell its frequency.
    pub fn sound(vfo: i64, mode: Option<u8>, pitch: Option<u32>, center: Option<u32>, bw: Option<u32>) -> Option<Self> {
        let pitch = pitch.unwrap_or(600) as f64;
        let vfo = vfo as f64;
        let (base, sign, cw) = match mode? {
            3 => (vfo - pitch, 1.0, true),
            7 => (vfo + pitch, -1.0, true),
            2 | 6 => (vfo, 1.0, false),
            1 | 9 => (vfo, -1.0, false),
            _ => return None,
        };
        let known = |v: Option<u32>| v.map(f64::from).filter(|&v| v > 0.0);
        let (lo, hi) = match known(bw) {
            Some(bw) => {
                let mid = known(center).unwrap_or(if cw { pitch } else { 1500.0 });
                (mid - bw / 2.0 - 40.0, mid + bw / 2.0 + 40.0)
            }
            None => (200.0, 3000.0),
        };
        Some(Place { vfo, base, sign, lo: lo.max(150.0), hi: hi.min(4000.0), zero: None, drift: 0.0 })
    }

    fn rf(&self, x: f64) -> f64 {
        self.base + self.sign * x
    }

    fn x(&self, rf: f64) -> f64 {
        self.sign * (rf - self.base)
    }
}

/// Moves a signal in frequency, `hz` up, sample by sample.
struct Mixer {
    rate: f64,
    hz: f64,
    /// Where it is on the circle, and how far it turns per sample
    at: Complex64,
    turn: Complex64,
}

impl Mixer {
    fn new(rate: f64) -> Self {
        let one = Complex64::new(1.0, 0.0);
        Mixer { rate, hz: 0.0, at: one, turn: one }
    }

    fn next(&mut self, hz: f64) -> Complex32 {
        if hz != self.hz {
            self.hz = hz;
            self.turn = Complex64::from_polar(1.0, hz / self.rate * std::f64::consts::TAU);
            // (it creeps off the circle by rounding only, far too little to matter in a day;
            // still, a new start each time)
            self.at /= self.at.norm();
        }
        self.at *= self.turn;
        Complex32::new(self.at.re as f32, self.at.im as f32)
    }
}

/// One signal being read.
struct Channel {
    id: u32,
    rf: f64,
    mixer: Mixer,
    first: Decimator<Complex32>,
    second: Decimator<Complex32>,
    tone: Mixer,
    gain: f32,
    decoder: CwDecoder,
    text: String,
    born: f64,
    /// When it last gave text, and was last seen as a peak
    spoke: f64,
    seen: f64,
    proven: bool,
    shown_hz: f64,
    /// The call a spot gives for it, one that was wrong, and the one read
    spot: Option<String>,
    wrong: Option<String>,
    who: Option<String>,
}

impl Channel {
    /// `level`: its strength, as an amplitude
    fn new(id: u32, rf: f64, rate: f64, level: f32, now: f64) -> Self {
        let keep = ((rate / 4000.0).round() as usize).max(1);
        let slow = rate / keep as f64;
        Channel {
            id,
            rf,
            mixer: Mixer::new(rate),
            first: Decimator::new(rate as f32, 900.0, keep, keep * 8 + 1),
            second: Decimator::new(slow as f32, 120.0, 1, 97),
            tone: Mixer::new(slow),
            gain: 0.1 / level.max(1e-12),
            decoder: CwDecoder::for_one_signal(slow.round() as u32),
            text: String::new(),
            born: now,
            spoke: now,
            seen: now,
            proven: false,
            shown_hz: rf,
            spot: None,
            wrong: None,
            who: None,
        }
    }

    fn push(&mut self, samples: impl Iterator<Item = Complex32>, x: f64, now: f64) {
        let mut tone = Vec::new();
        for s in samples {
            let down = self.mixer.next(-x);
            if let Some(z) = self.first.push(s * down).and_then(|z| self.second.push(z)) {
                tone.push((z * self.tone.next(TONE as f64)).re * self.gain);
            }
        }
        let new = self.decoder.push(&tone, TONE);
        self.add(&new, now);
    }

    fn add(&mut self, new: &str, now: f64) {
        for c in new.chars() {
            if c != ' ' || !(self.text.is_empty() || self.text.ends_with(' ')) {
                self.text.push(c);
            }
        }
        if new.trim().is_empty() {
            return;
        }
        self.spoke = now;
        // Who sends: the last one to sign whose call was read twice, or as the spot has it
        let (signed, all) = calls_in(&self.text);
        if let Some(spot) = &self.spot {
            if all.contains(spot) {
                self.who = Some(spot.clone());
            } else if signed.last().is_some_and(|c| !alike(c, spot)) {
                // Somebody else is on the frequency
                self.wrong = self.spot.take();
            }
        }
        if let Some(c) = signed.iter().rev().find(|c| all.iter().filter(|a| a == c).count() >= 2) {
            self.who = Some(c.clone());
        }
        let over = self.text.chars().count().saturating_sub(KEEP_TEXT);
        if over > 0 {
            self.text = self.text.chars().skip(over).collect();
        }
        self.proven = self.proven || is_cw(&self.text);
    }

    /// Where it is, by the tone the decoder follows
    fn rf_now(&self, place: &Place) -> f64 {
        let tone = self.decoder.heard().tone_hz;
        let off = if tone > 0.0 { (tone - TONE) as f64 } else { 0.0 };
        self.rf + place.sign * off
    }
}

/// Words that show it is CW (a voice's overtones also read as letters now and then)
const USUAL: [&str; 39] = [
    "CQ", "DE", "DX", "TU", "UR", "FB", "73", "TEST", "RST", "599", "5NN", "579", "559", "589", "QTH", "NAME", "THE", "AND",
    "TNX", "TKS", "FER", "RIG", "ANT", "CPY", "AGN", "PSE", "QRZ", "QRZ?", "QSL", "QRL", "QRL?", "YOU", "FOR", "ARE",
    "SKCC", "POTA", "SOTA", "PWR", "QSO",
];

/// Whether this is somebody sending: it looks like it, and there is a usual word in it, or
/// the same call twice, or a good deal of text.
fn is_cw(text: &str) -> bool {
    if !reads_as_text(text) {
        return false;
    }
    let w = words(text);
    let calls: Vec<String> = w.iter().filter_map(|w| call_in(w.1)).collect();
    w.iter().any(|w| USUAL.contains(&w.1) || ["CQ", "5NN", "599", "POTA"].iter().any(|u| w.1.contains(u)))
        || calls.iter().enumerate().any(|(i, c)| c.len() >= 4 && calls[i + 1..].contains(c))
        || text.len() >= 60
}

/// The calls in a text: those sent as the sender's own (after DE or CQ), and all of them.
fn calls_in(text: &str) -> (Vec<String>, Vec<String>) {
    let (mut signed, mut all) = (Vec::new(), Vec::new());
    let mut own = false;
    // (not the last word: it may not be complete)
    let end = text.rfind(' ').unwrap_or(0);
    for (_, w) in words(&text[..end]) {
        match call_in(w) {
            Some(c) => {
                if own || w.starts_with("DE") && !w.ends_with(&format!("DE{}", &c[2.min(c.len())..])) || w.starts_with("CQ") {
                    signed.push(c.clone());
                }
                all.push(c);
                own = false;
            }
            // CQ TEST W1AW, CQ POTA DE W1AW
            None => own = matches!(w, "DE" | "CQ") || (own && w.len() >= 2 && w.chars().all(|c| c.is_ascii_alphabetic())),
        }
    }
    (signed, all)
}

/// Whether two calls may be the same one, with a character misread or a /P added
fn alike(a: &str, b: &str) -> bool {
    if a.contains(b) || b.contains(a) {
        return true;
    }
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let same = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let back = a[same..].iter().rev().zip(b[same..].iter().rev()).take_while(|(x, y)| x == y).count();
    a.len().max(b.len()) - same - back <= 1
}

/// Whether this looks like text. Data signals and noise that get through come out as short
/// characters, mostly E, T and I.
fn reads_as_text(text: &str) -> bool {
    let all: Vec<char> = text.chars().filter(|c| *c != ' ').collect();
    let last = &all[all.len().saturating_sub(24)..];
    let long = last.iter().filter(|c| crate::cwdecode::code(**c).is_some_and(|s| s.len() >= 3)).count();
    last.len() >= 5 && long >= 3 && long * 10 >= last.len() * 3
}

/// Finds the signals and reads them. (Apart from the thread that feeds it, for the tests.)
pub struct Engine {
    /// Rate and kind of what comes in
    from: (u32, bool),
    place: Place,
    rate: f64,
    mixer: Mixer,
    front: Decimator<Complex32>,
    back: VecDeque<Complex32>,
    fft: Arc<dyn Fft<f32>>,
    window: Vec<f32>,
    hop: usize,
    power: Vec<f32>,
    /// Spectra in `power`
    spectra: u32,
    /// Seconds received
    now: f64,
    looked: f64,
    channels: Vec<Channel>,
    made: u32,
    /// The channel on each line
    lines: [Option<u32>; LINES],
    /// Lines shown while nearer signals wait, in looks
    waiting: u32,
    /// Peaks seen at the last look
    peaks: Vec<f64>,
    shunned: Vec<(f64, f64)>,
    held: bool,
    /// The CW spots around here
    pub known: Arc<Vec<Known>>,
}

impl Engine {
    pub fn new(rate: u32, is_iq: bool, place: Place) -> Self {
        let keep = ((rate as f64 / if is_iq { 32_000.0 } else { 12_000.0 }).round() as usize).max(1);
        let slow = rate as f64 / keep as f64;
        let n = ((slow / 16.0) as usize).next_power_of_two();
        Engine {
            from: (rate, is_iq),
            place,
            rate: slow,
            mixer: Mixer::new(rate as f64),
            front: Decimator::new(rate as f32, 0.42 * slow as f32, keep, if keep == 1 { 1 } else { keep * 20 + 1 }),
            back: VecDeque::new(),
            fft: FftPlanner::new().plan_fft_forward(n),
            window: (0..n).map(|i| 0.5 - 0.5 * (2.0 * PI * i as f32 / n as f32).cos()).collect(),
            hop: 0,
            power: vec![0.0; n],
            spectra: 0,
            now: 0.0,
            looked: 0.0,
            channels: Vec::new(),
            made: 0,
            lines: [None; LINES],
            waiting: 0,
            peaks: Vec::new(),
            shunned: Vec::new(),
            held: false,
            known: Arc::default(),
        }
    }

    /// The radio transmits, or has just stopped: what came before is finished.
    pub fn hold(&mut self) {
        if !self.held {
            self.held = true;
            for c in &mut self.channels {
                let end = c.decoder.pause();
                c.add(&end, self.now);
            }
            self.forget_spectrum();
        }
    }

    fn forget_spectrum(&mut self) {
        self.back.clear();
        self.spectra = 0;
        self.hop = 0;
        self.peaks.clear();
    }

    pub fn push(&mut self, samples: &[Complex32], place: Place) {
        self.held = false;
        if place != self.place {
            // What was heard before sits elsewhere in the samples now
            if place.base != self.place.base || place.sign != self.place.sign || place.zero != self.place.zero {
                self.forget_spectrum();
            }
            // The dongle's drift was put right: the signals are the same ones, a little beside.
            // (Another mode or filter moves the I/Q's middle too, and them not at all.)
            let moved = place.drift - self.place.drift;
            if moved != 0.0 {
                for c in &mut self.channels {
                    c.rf += moved;
                    c.shown_hz += moved;
                }
                self.shunned.iter_mut().for_each(|s| s.0 += moved);
            }
            self.place = place;
            self.channels.retain(|c| (place.lo..=place.hi).contains(&place.x(c.rf)));
        }
        let shift = place.zero.filter(|z| *z != 0.0);
        let mut new = Vec::with_capacity(samples.len());
        for &s in samples {
            let s = shift.map_or(s, |z| s * self.mixer.next(z));
            new.extend(self.front.push(s));
        }
        self.now += new.len() as f64 / self.rate;
        for c in &mut self.channels {
            c.push(new.iter().copied(), place.x(c.rf), self.now);
        }
        let n = self.power.len();
        for s in new {
            if self.back.len() >= (BACK as f64 * self.rate) as usize {
                self.back.pop_front();
            }
            self.back.push_back(s);
            self.hop += 1;
            if self.hop >= n / 2 && self.back.len() >= n {
                self.hop = 0;
                self.spectrum();
            }
        }
        if self.now - self.looked >= LOOK {
            self.looked = self.now;
            self.look();
        }
    }

    fn spectrum(&mut self) {
        let from = self.back.len() - self.power.len();
        let mut buf: Vec<Complex32> = self.back.range(from..).zip(&self.window).map(|(&s, &w)| s * w).collect();
        self.fft.process(&mut buf);
        self.spectra += 1;
        // A plain average at first, then of about the last 1.5 s
        let share = (1.0 / self.spectra as f32).max(self.hop_secs() as f32 / 1.5);
        for (p, c) in self.power.iter_mut().zip(&buf) {
            *p += (c.norm_sqr() - *p) * share;
        }
    }

    fn hop_secs(&self) -> f64 {
        self.power.len() as f64 / 2.0 / self.rate
    }

    /// Narrow peaks: (x, dB)
    fn find(&self) -> Vec<(f64, f32)> {
        let n = self.power.len() as i64;
        let hz = self.rate / n as f64;
        let limit = self.rate * 0.42;
        let (lo, hi) = (self.place.lo.max(-limit), self.place.hi.min(limit));
        let (from, to) = ((lo / hz).ceil() as i64, (hi / hz).floor() as i64);
        let db = |k: i64| 10.0 * self.power[k.rem_euclid(n) as usize].max(1e-30).log10();
        let all: Vec<f32> = (from..=to).map(db).collect();
        let len = all.len() as i64;
        // The noise beside a signal: the middle value of what lies within some 600 Hz
        let around = (600.0 / hz) as i64;
        let floor: Vec<f32> = (0..len)
            .step_by(8)
            .map(|i| {
                let mut v = all[(i - around).max(0) as usize..(i + around).min(len) as usize].to_vec();
                v.sort_by(f32::total_cmp);
                v[v.len() / 2]
            })
            .collect();
        let near = (SAME_HZ / hz).round() as i64;
        let (skirt, reach) = ((50.0 / hz) as i64, (130.0 / hz) as i64);
        let mut found: Vec<(f64, f32)> = Vec::new();
        // (where one is known to be, a weaker one will do)
        let spots: Vec<f64> = self.known.iter().map(|k| self.place.x(k.hz as f64)).filter(|x| *x > lo - 200.0 && *x < hi + 200.0).collect();
        for i in 2..len - 2 {
            let v = all[i as usize];
            let over = v - floor[i as usize / 8];
            if over < STAND_OUT && (over < STAND_OUT - 2.5 || !spots.iter().any(|x| (x - (from + i) as f64 * hz).abs() < SPOT_HZ)) {
                continue;
            }
            let range = |a: i64, b: i64| all[a.clamp(0, len) as usize..b.clamp(0, len) as usize].iter().copied();
            if range(i - near, i + near + 1).any(|w| w > v) {
                continue;
            }
            // As narrow as CW: it falls off on both sides
            let falls = |r: &mut dyn Iterator<Item = f32>| r.fold(f32::MAX, f32::min) <= v - 7.0;
            if !falls(&mut range(i - reach, i - skirt)) && i > reach || !falls(&mut range(i + skirt, i + reach)) && i + reach < len {
                continue;
            }
            // Not the clicks of a much stronger one beside it
            let wide = (250.0 / hz) as i64;
            if range(i - wide, i + wide + 1).any(|w| w > v + 32.0) {
                continue;
            }
            let (a, c) = (all[i as usize - 1], all[i as usize + 1]);
            let bend = a - 2.0 * v + c;
            let part = if bend < -0.01 { (0.5 * (a - c) / bend).clamp(-0.5, 0.5) } else { 0.0 };
            let x = ((from + i) as f64 + part as f64) * hz;
            // Not the image of a strong one across the middle of the I/Q
            if let Some(zero) = self.place.zero {
                let k = ((2.0 * zero - x) / hz).round() as i64;
                if (k as f64 * hz).abs() < limit && (k - from - i).abs() > near && (k - 1..=k + 1).any(|k| db(k) > v + 22.0) {
                    continue;
                }
            }
            found.push((x, v));
        }
        found
    }

    /// Look for signals, give them decoders, and see to the lines.
    fn look(&mut self) {
        let (now, place) = (self.now, self.place);
        let away = |rf: f64| (rf - place.vfo).abs();
        let spots = Arc::clone(&self.known);
        let spotted = |rf: f64| spots.iter().any(|k| (k.hz as f64 - rf).abs() <= SPOT_HZ);
        // A spotted one gets a decoder before others as near
        let turn = |rf: f64| if spotted(rf) { away(rf) * 0.5 } else { away(rf) };
        self.shunned.retain(|s| s.1 > now);
        if self.spectra as f64 * self.hop_secs() >= 1.0 {
            let mut found: Vec<(f64, f32)> = self.find().into_iter().map(|(x, v)| (place.rf(x), v)).collect();
            found.sort_by(|a, b| turn(a.0).total_cmp(&turn(b.0)));
            for c in &mut self.channels {
                if let Some(rf) = found.iter().map(|f| f.0).find(|rf| (c.rf - rf).abs() < SAME_HZ) {
                    c.seen = now;
                    // (steady, or the last digit would flicker)
                    if (rf - c.shown_hz).abs() > 7.0 {
                        c.shown_hz = rf;
                    }
                }
            }
            let known = |rf: f64, list: &[Channel]| list.iter().any(|c| (c.rf - rf).abs() < SAME_HZ);
            for &(rf, v) in &found {
                if known(rf, &self.channels)
                    || self.shunned.iter().any(|s| (s.0 - rf).abs() < 30.0)
                    // (twice in a row: not a click)
                    || !(spotted(rf) || self.peaks.iter().any(|p| (p - rf).abs() < 25.0))
                {
                    continue;
                }
                if self.channels.len() >= CHANNELS {
                    // The farthest that has no line makes room for a nearer one
                    let Some(far) = (0..self.channels.len())
                        .filter(|&i| !self.lines.contains(&Some(self.channels[i].id)))
                        .max_by(|&a, &b| turn(self.channels[a].rf).total_cmp(&turn(self.channels[b].rf)))
                        .filter(|&i| turn(self.channels[i].rf) > turn(rf) + 100.0)
                    else {
                        break;
                    };
                    self.channels.remove(far);
                }
                let sum: f32 = self.window.iter().sum();
                let level = 10f32.powf(v / 20.0) / sum;
                let mut c = Channel::new(self.made, rf, self.rate, level, now);
                c.push(self.back.iter().copied(), place.x(rf), now);
                self.made += 1;
                self.channels.push(c);
            }
            self.peaks = found.iter().map(|f| f.0).collect();
        }

        // Those that have nothing to say
        let shunned = &mut self.shunned;
        self.channels.retain(|c| {
            let keep = if c.proven {
                now - c.spoke < STAY
            } else {
                now - c.born < PROVE || (reads_as_text(&c.text) && now - c.spoke < FRESH)
            };
            // Still there, and not CW: a carrier, a data signal
            if !keep && !c.proven && now - c.seen < 2.0 {
                shunned.push((c.rf, now + if spotted(c.rf) { SHUN / 4.0 } else { SHUN }));
            }
            keep
        });
        // Two that turn out to follow the same signal
        let at: Vec<Option<f64>> =
            self.channels.iter().map(|c| c.decoder.heard().wpm.map(|_| c.rf_now(&place))).collect();
        let mut i = 0;
        self.channels.retain(|_| {
            i += 1;
            let me = at[i - 1];
            !at[..i - 1].iter().any(|a| a.zip(me).is_some_and(|(a, b)| (a - b).abs() < 20.0))
        });
        self.name();
        self.deal();
    }

    /// Give each signal the call of the spot on it: the newest of those it is nearest to.
    fn name(&mut self) {
        let at: Vec<f64> = self.channels.iter().map(|c| c.shown_hz).collect();
        let mut best: Vec<Option<&Known>> = vec![None; at.len()];
        for k in self.known.iter() {
            let off = |i: usize| (at[i] - k.hz as f64).abs();
            let Some(i) = (0..at.len()).min_by(|&a, &b| off(a).total_cmp(&off(b))).filter(|&i| off(i) <= SPOT_HZ) else {
                continue;
            };
            if best[i].is_none_or(|b| k.age < b.age) {
                best[i] = Some(k);
            }
        }
        for (c, k) in self.channels.iter_mut().zip(best) {
            c.spot = k.map(|k| k.call.clone()).filter(|k| c.wrong.as_ref() != Some(k));
        }
    }

    /// Lines for the nearest signals that read as text. One keeps its line until it is gone,
    /// or for some time others have been nearer.
    fn deal(&mut self) {
        let mut near: Vec<(f64, u32)> =
            self.channels.iter().filter(|c| c.proven || c.spot.is_some()).map(|c| ((c.rf - self.place.vfo).abs(), c.id)).collect();
        near.sort_by(|a, b| a.0.total_cmp(&b.0));
        let rank = |id: u32| near.iter().position(|c| c.1 == id);
        for l in &mut self.lines {
            *l = l.filter(|id| rank(*id).is_some());
        }
        let mut want: VecDeque<u32> = near.iter().take(LINES).map(|c| c.1).filter(|id| !self.lines.contains(&Some(*id))).collect();
        for l in self.lines.iter_mut().filter(|l| l.is_none()) {
            *l = want.pop_front();
        }
        // (a line that is in use is only given up for one that is CW for sure)
        want.retain(|id| self.channels.iter().any(|c| c.id == *id && c.proven));
        self.waiting = if want.is_empty() { 0 } else { self.waiting + 1 };
        if self.waiting as f64 * LOOK >= 4.0 {
            self.waiting = 0;
            for l in self.lines.iter_mut().filter(|l| l.and_then(rank).is_some_and(|r| r >= LINES)) {
                if let Some(id) = want.pop_front() {
                    *l = Some(id);
                }
            }
        }
    }

    /// The lines, None for an empty one
    pub fn lines(&self) -> Vec<Option<Line>> {
        self.lines
            .iter()
            .map(|l| {
                let c = self.channels.iter().find(|c| Some(c.id) == *l)?;
                Some(Line {
                    hz: (c.shown_hz / 10.0).round() as i64 * 10,
                    wpm: c.decoder.heard().wpm.map(|w| w.round() as u8),
                    text: c.text.clone(),
                    quiet: self.now - c.spoke > FRESH,
                    who: c.who.clone().or_else(|| c.spot.clone()),
                    read: c.who.is_some(),
                })
            })
            .collect()
    }
}

// ---------------------------------------------------------------------
// The words of a line
// ---------------------------------------------------------------------

/// The call in this word, if it can be one: letters and a digit, as calls are made.
/// Decoders run words together ("DEWR9R") and callers send "DE WR9R/P"; both are read.
pub fn call_in(word: &str) -> Option<String> {
    let w: String = word.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '/').collect::<String>().to_ascii_uppercase();
    let w = w.trim_matches('/');
    if is_call(w) {
        // ("DEWR9R" cannot be told from a call by its form alone; no country has DEW)
        if let Some(rest) = w.strip_prefix("DE").filter(|r| w.len() >= 6 && is_call(r)) {
            return Some(rest.to_string());
        }
        return Some(w.to_string());
    }
    let mut rest = w;
    while let Some(r) = ["CQ", "DE", "TEST", "QRZ"].iter().find_map(|p| rest.strip_prefix(p)) {
        if is_call(r) {
            return Some(r.to_string());
        }
        rest = r;
    }
    None
}

/// What the user may mean as a call when he clicks on it, though it does not read as one: a
/// letter and a digit are in it.
pub fn maybe_call(word: &str) -> Option<String> {
    let w: String = word.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '/').collect::<String>().to_ascii_uppercase();
    let has = |f: fn(&char) -> bool| w.chars().any(|c| f(&c));
    (w.len() >= 3
        && has(char::is_ascii_digit)
        && has(char::is_ascii_alphabetic)
        && !w.contains("599")
        && !w.contains("5NN"))
    .then_some(w)
}

/// A prefix of one or two characters (or three such as 3DA), a digit, and one to four
/// letters; with parts such as F/ or /P or /QRP around it.
fn is_call(w: &str) -> bool {
    let parts: Vec<&str> = w.split('/').collect();
    parts.len() <= 3
        && parts.iter().all(|p| !p.is_empty() && p.len() <= 8)
        && parts.iter().filter(|p| plain_call(p)).count() == 1
}

fn plain_call(w: &str) -> bool {
    let b = w.as_bytes();
    if !(3..=8).contains(&b.len()) {
        return false;
    }
    let letters = b.iter().rev().take_while(|c| c.is_ascii_alphabetic()).count();
    let head = &b[..b.len() - letters];
    let digits = head.iter().rev().take_while(|c| c.is_ascii_digit()).count();
    let prefix = &head[..head.len() - digits];
    let digit_first = head.len() == digits; // 4X would be a prefix, but 55N is a report
    (1..=4).contains(&letters)
        && !digit_first
        && match (prefix.len(), digits) {
            // K1, W1AW ... and special ones, W100AW
            (1, 1..=3) => prefix[0].is_ascii_alphabetic(),
            // WR9, 9A1, S51, E77
            (2, 1..=3) => prefix.iter().any(|c| c.is_ascii_alphabetic()),
            // 3DA0
            (3, 1) => prefix[0].is_ascii_digit() && prefix[1].is_ascii_alphabetic(),
            _ => false,
        }
        // Reports and the like: "R599TU" is not a call, "R5NN" is not either
        && !w.contains("599")
        && !w.contains("5NN")
}

/// The words of a text with where each begins (in characters).
pub fn words(text: &str) -> Vec<(usize, &str)> {
    let mut v = Vec::new();
    let mut at = 0;
    for w in text.split(' ') {
        if !w.is_empty() {
            v.push((at, w));
        }
        at += w.chars().count() + 1;
    }
    v
}

// ---------------------------------------------------------------------
// The thread
// ---------------------------------------------------------------------

/// Takes the panadapter's I/Q to the skimmer.
#[derive(Clone)]
pub struct Feed(mpsc::SyncSender<(Vec<Complex32>, u32)>);

impl Feed {
    /// One, and where it comes out
    pub fn pair(blocks: usize) -> (Self, mpsc::Receiver<(Vec<Complex32>, u32)>) {
        let (tx, rx) = mpsc::sync_channel(blocks);
        (Feed(tx), rx)
    }

    /// (Nothing waits for the skimmer: what it cannot keep up with is lost)
    pub fn send(&self, samples: Vec<Complex32>, rate: u32) {
        let _ = self.0.try_send((samples, rate));
    }
}

/// Where the skimmer listens.
#[derive(Clone, PartialEq, Debug)]
pub enum Ear {
    Iq,
    /// This sound input
    Sound(String),
}

#[derive(Default)]
pub struct Skimmer {
    ear: Option<Ear>,
    running: Arc<AtomicBool>,
    /// The I/Q's middle against VFO A
    offset: Arc<AtomicI32>,
    /// ... and the drift correction in it
    drift: Arc<AtomicI32>,
    known: Arc<Mutex<Arc<Vec<Known>>>>,
}

impl Skimmer {
    /// The CW spots around the VFO
    pub fn set_known(&self, known: Vec<Known>) {
        *self.known.lock().unwrap() = Arc::new(known);
    }

    pub fn set_offset(&self, hz: i32, drift: i32) {
        self.offset.store(hz, Ordering::Relaxed);
        self.drift.store(drift, Ordering::Relaxed);
    }

    /// Listen there; None stops. The lines go into the radio's state (and so to a laptop).
    /// Gives what is to be done with the I/Q when that changes: a feed for it, or none.
    pub fn set(&mut self, ear: Option<Ear>, rig: &Arc<Mutex<RigState>>, ctx: &egui::Context) -> Option<Option<Feed>> {
        if ear == self.ear {
            return None;
        }
        self.running.store(false, Ordering::SeqCst);
        self.ear = ear.clone();
        {
            let mut st = rig.lock().unwrap();
            st.skim.clear();
            st.skim_note = None;
        }
        let Some(ear) = ear else { return Some(None) };
        self.running = Arc::new(AtomicBool::new(true));
        let mut work = Work {
            running: Arc::clone(&self.running),
            rig: Arc::clone(rig),
            ctx: ctx.clone(),
            offset: Arc::clone(&self.offset),
            drift: Arc::clone(&self.drift),
            known: Arc::clone(&self.known),
            engine: None,
            tx_until: None,
            shown: Instant::now(),
        };
        match ear {
            Ear::Iq => {
                let (tx, rx) = mpsc::sync_channel::<(Vec<Complex32>, u32)>(64);
                thread::spawn(move || {
                    work.say("");
                    while work.running.load(Ordering::SeqCst) {
                        match rx.recv_timeout(Duration::from_millis(300)) {
                            Ok((s, rate)) => work.take(&s, rate, true),
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                });
                Some(Some(Feed(tx)))
            }
            Ear::Sound(device) => {
                // (reading and decoding apart, so the sound card is never kept waiting)
                let (tx, rx) = mpsc::sync_channel::<Result<(Vec<Complex32>, u32), String>>(64);
                let running = Arc::clone(&self.running);
                thread::spawn(move || {
                    let note = tx.clone();
                    audio::read_input(
                        &device,
                        &running,
                        |text, ok| {
                            let _ = note.try_send(Err(if ok { String::new() } else { text }));
                        },
                        |sound, rate| {
                            let _ = tx.try_send(Ok((sound.iter().map(|&s| Complex32::new(s, 0.0)).collect(), rate)));
                        },
                    );
                });
                thread::spawn(move || {
                    work.say("");
                    while let Ok(b) = rx.recv() {
                        if !work.running.load(Ordering::SeqCst) {
                            break;
                        }
                        match b {
                            Ok((s, rate)) => work.take(&s, rate, false),
                            Err(note) => work.say(&note),
                        }
                    }
                });
                Some(None)
            }
        }
    }
}

struct Work {
    running: Arc<AtomicBool>,
    rig: Arc<Mutex<RigState>>,
    ctx: egui::Context,
    offset: Arc<AtomicI32>,
    drift: Arc<AtomicI32>,
    known: Arc<Mutex<Arc<Vec<Known>>>>,
    engine: Option<Engine>,
    tx_until: Option<Instant>,
    shown: Instant,
}

impl Work {
    /// What is wrong, "" for nothing
    fn say(&self, note: &str) {
        let mut st = self.rig.lock().unwrap();
        // (one that was told to stop must not write over the next one)
        if self.running.load(Ordering::SeqCst) && st.skim_note.as_deref() != Some(note) {
            st.skim_note = Some(note.to_string());
            drop(st);
            self.ctx.request_repaint();
        }
    }

    fn take(&mut self, samples: &[Complex32], rate: u32, is_iq: bool) {
        let (place, is_tx) = {
            let st = self.rig.lock().unwrap();
            let place = if is_iq {
                Some(Place::iq(st.frequency, self.offset.load(Ordering::Relaxed), self.drift.load(Ordering::Relaxed), rate))
            } else {
                Place::sound(st.frequency, st.mode_a, st.cw_pitch_hz, st.center_hz, st.bw_hz)
            };
            (place, st.is_tx)
        };
        if is_tx {
            self.tx_until = Some(Instant::now() + AFTER_TX);
        }
        let holding = self.tx_until.is_some_and(|t| Instant::now() < t);
        let Some(place) = place else {
            self.engine = None;
            self.show(Vec::new());
            return;
        };
        if self.engine.as_ref().is_none_or(|e| e.from != (rate, is_iq)) {
            self.engine = Some(Engine::new(rate, is_iq, place));
        }
        let engine = self.engine.as_mut().unwrap();
        engine.known = Arc::clone(&self.known.lock().unwrap());
        if holding {
            engine.hold();
        } else {
            engine.push(samples, place);
        }
        if self.shown.elapsed() >= Duration::from_millis(100) {
            self.shown = Instant::now();
            let lines = self.engine.as_ref().unwrap().lines();
            self.show(lines);
        }
    }

    fn show(&self, lines: Vec<Option<Line>>) {
        let mut st = self.rig.lock().unwrap();
        if self.running.load(Ordering::SeqCst) && st.skim != lines {
            st.skim = lines;
            drop(st);
            self.ctx.request_repaint();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cwdecode::tests::{audio, errors, Rng, Sent, PLAIN};

    const VFO: i64 = 14_030_000;

    /// CW put on the air at `at` Hz from the middle: a tone's sound, made one-sided by
    /// moving its 600 Hz tone and leaving the other side to fall far away.
    fn on_air(out: &mut Vec<Complex32>, text: &str, at: f64, gain: f32, wpm: f32, rate: u32) {
        // (keying only: the sound of a tone against itself)
        let keyed = audio(text, &Sent { wpm, snr: 90.0, tone: rate as f32 / 4.0, rate, ..PLAIN });
        let mut m = Mixer::new(rate as f64);
        let mut down = Mixer::new(rate as f64);
        let mut lp = Decimator::new(rate as f32, 400.0, 1, 201);
        if out.len() < keyed.len() {
            out.resize(keyed.len(), Complex32::new(0.0, 0.0));
        }
        for (o, k) in out.iter_mut().zip(keyed) {
            let base = lp.push(down.next(-(rate as f64) / 4.0) * k).unwrap_or_default();
            *o += base * m.next(at) * gain * 2.0;
        }
    }

    fn noise(out: &mut [Complex32], sigma: f32) {
        let mut r = Rng(4711);
        for o in out {
            *o += Complex32::new(r.normal(), r.normal()) * sigma;
        }
    }

    fn run(e: &mut Engine, air: &[Complex32], place: Place) {
        for b in air.chunks(960) {
            e.push(b, place);
        }
    }

    fn texts(e: &Engine) -> Vec<(i64, String)> {
        let mut v: Vec<_> = e.lines().into_iter().flatten().map(|l| (l.hz - VFO, l.text.trim().to_string())).collect();
        v.sort();
        v
    }

    const A: &str = "CQ CQ DE W1AW W1AW K CQ CQ DE W1AW W1AW K";
    const B: &str = "K9CT DE N0AX UR RST 599 599 IN MO MO HW CPY = K";
    const C: &str = "CQ TEST VE3NEA VE3NEA TEST CQ TEST VE3NEA TEST";

    #[test]
    fn reads_the_signals_around_the_vfo() {
        let rate = 48_000;
        let mut air = Vec::new();
        // (with the I/Q's middle 5 kHz above the VFO)
        on_air(&mut air, A, 0.0 - 5000.0, 1.0, 20.0, rate);
        on_air(&mut air, B, 1230.0 - 5000.0, 0.1, 25.0, rate);
        on_air(&mut air, C, -2470.0 - 5000.0, 0.03, 30.0, rate);
        // A carrier that says nothing
        let mut m = Mixer::new(rate as f64);
        air.iter_mut().for_each(|o| *o += m.next(600.0 - 5000.0) * 0.05);
        noise(&mut air, 0.004);
        let place = Place::iq(VFO, 5000, 0, rate);
        let mut e = Engine::new(rate, true, place);
        run(&mut e, &air, place);
        let got = texts(&e);
        assert_eq!(got.len(), 3, "{:?}", got);
        for ((at, text), (hz, want)) in got.iter().zip([(-2470, C), (0, A), (1230, B)]) {
            assert!((at - hz).abs() <= 10, "{:?}", got);
            assert!(errors(want, text) < 0.2, "{} for {}", text, want);
        }
        // Tuned away by 1 kHz the lines stay the same, on the same frequencies
        let before = e.lines();
        let place = Place::iq(VFO + 1000, 5000, 0, rate);
        let mut quiet = vec![Complex32::default(); rate as usize];
        noise(&mut quiet, 0.004);
        run(&mut e, &quiet, place);
        let hz = |l: &[Option<Line>]| l.iter().map(|l| l.as_ref().map(|l| l.hz)).collect::<Vec<_>>();
        assert_eq!(hz(&before), hz(&e.lines()));
        // Off the band they go
        run(&mut e, &quiet, Place::iq(VFO + 100_000, 5000, 0, rate));
        assert!(e.lines().iter().all(|l| l.is_none()));
    }

    /// The radio's own sound: CW, and CW-R where the pitch runs the other way
    #[test]
    fn reads_the_radios_sound() {
        let rate = 48_000;
        for (mode, side) in [(3, 1), (7, -1)] {
            let one = audio(A, &Sent { tone: 600.0, rate, snr: 25.0, ..PLAIN });
            let two = audio(B, &Sent { tone: 1050.0, wpm: 26.0, rate, snr: 25.0, seed: 8, ..PLAIN });
            let air: Vec<Complex32> = (0..one.len().max(two.len()))
                .map(|i| Complex32::new(one.get(i).unwrap_or(&0.0) + 0.2 * two.get(i).unwrap_or(&0.0), 0.0))
                .collect();
            let place = Place::sound(VFO, Some(mode), Some(600), Some(1200), Some(2400)).unwrap();
            let mut e = Engine::new(rate, false, place);
            run(&mut e, &air, place);
            let got = texts(&e);
            assert_eq!(got.len(), 2, "{:?}", got);
            for (hz, want) in [(0, A), (450 * side, B)] {
                let l = got.iter().find(|g| (g.0 - hz).abs() <= 10).unwrap_or_else(|| panic!("{:?}", got));
                assert!(errors(want, &l.1) < 0.2, "{} for {}", l.1, want);
            }
        }
        assert!(Place::sound(VFO, Some(4), None, None, None).is_none());
    }

    /// Eight signals: the nearest five, and a line does not move while others come and go
    #[test]
    fn the_nearest_five_keep_their_lines() {
        let rate = 48_000;
        let mut air = Vec::new();
        let at = [150.0, -400.0, 800.0, -1300.0, 1900.0, -2600.0, 3300.0, -4100.0];
        for (i, at) in at.iter().enumerate() {
            on_air(&mut air, &format!("CQ CQ DE K{i}ABC K{i}ABC K CQ CQ DE K{i}ABC K{i}ABC K"), *at, 0.1, 22.0 + i as f32, rate);
        }
        noise(&mut air, 0.004);
        let place = Place::iq(VFO, 0, 0, rate);
        let mut e = Engine::new(rate, true, place);
        let mut kept: Vec<i64> = Vec::new();
        for (i, b) in air.chunks(960).enumerate() {
            e.push(b, place);
            if i == 900 {
                kept = e.lines().iter().flatten().map(|l| l.hz - VFO).collect();
                assert_eq!(kept.len(), 5);
            } else if i > 900 {
                assert_eq!(kept, e.lines().iter().flatten().map(|l| l.hz - VFO).collect::<Vec<_>>());
            }
        }
        kept.sort_by_key(|v| v.abs());
        assert_eq!(kept, [150, -400, 800, -1300, 1900]);
    }

    /// On a busy band a click on a line does not take the other lines away: they go one by
    /// one, for nearer signals that are CW for sure
    #[test]
    fn tuning_keeps_the_lines_at_first() {
        let rate = 48_000;
        let mut air = Vec::new();
        for i in 0..14 {
            let call = format!("K{}AB{}", i % 10, (b'A' + i as u8) as char);
            on_air(&mut air, &format!("CQ CQ DE {call} {call} K CQ CQ DE {call} {call} K"), i as f64 * 500.0 - 1000.0, 0.1, 24.0, rate);
        }
        noise(&mut air, 0.004);
        let mut e = Engine::new(rate, true, Place::iq(VFO, 0, 0, rate));
        run(&mut e, &air[..rate as usize * 18], Place::iq(VFO, 0, 0, rate));
        let first: Vec<i64> = e.lines().into_iter().flatten().map(|l| l.hz - VFO).collect();
        assert_eq!(first.len(), 5, "{:?}", first);
        // 4 kHz up; the I/Q's middle stays where it is here
        let up = Place::iq(VFO + 4000, -4000, 0, rate);
        run(&mut e, &air[rate as usize * 18..rate as usize * 21], up);
        let soon: Vec<i64> = e.lines().into_iter().flatten().map(|l| l.hz - VFO).collect();
        assert_eq!(first, soon);
        run(&mut e, &air[rate as usize * 3..rate as usize * 27], up);
        let later: Vec<i64> = e.lines().into_iter().flatten().map(|l| l.hz - VFO).collect();
        assert_eq!(later.len(), 5);
        assert!(later.iter().all(|v| (v - 4000).abs() <= 1010), "{:?}", later);
    }

    /// Voice, data signals, carriers and plain noise give no lines
    #[test]
    fn what_is_not_cw_gives_no_line() {
        let rate = 48_000u32;
        let n = rate as usize * 60;
        let mut air = vec![Complex32::default(); n];
        let mut r = Rng(99);
        // FT8 the way it is sent: 8 tones 6.25 Hz apart, 0.16 s each, 12.6 s of every 15
        for (k, at) in [300.0, 700.0, 1500.0, 2050.0, -900.0, -1700.0].into_iter().enumerate() {
            let mut m = Mixer::new(rate as f64);
            let mut tone = 0.0;
            for (i, o) in air.iter_mut().enumerate() {
                if i % 7680 == 0 {
                    tone = ((r.normal().abs() * 1000.0) as i64 % 8) as f64 * 6.25;
                }
                let s = m.next(at + tone);
                if i as f32 / rate as f32 % 15.0 < 12.6 {
                    *o += s * [0.1, 0.03, 0.01, 0.05, 0.1, 0.02][k];
                }
            }
        }
        // Voice: pitch harmonics that wander, in syllables
        let mut ms: Vec<Mixer> = (0..18).map(|_| Mixer::new(rate as f64)).collect();
        let (mut f0, mut loud, mut to) = (120.0, 0.0f32, 0.0f32);
        for (i, o) in air.iter_mut().enumerate() {
            if i % 7000 == 0 {
                to = if r.normal() > -0.3 { 0.1 } else { 0.0 };
            }
            if i % 480 == 0 {
                f0 = (f0 + r.normal() as f64 * 1.5).clamp(95.0, 170.0);
            }
            loud += (to - loud) * 0.001;
            for (h, m) in ms.iter_mut().enumerate() {
                *o += m.next(-(3000.0 + f0 * (h + 2) as f64)) * loud * 0.3;
            }
        }
        for (at, a) in [(4000.0, 0.1), (5000.0, 0.01)] {
            let mut m = Mixer::new(rate as f64);
            air.iter_mut().for_each(|o| *o += m.next(at) * a);
        }
        noise(&mut air, 0.004);
        let place = Place::iq(VFO, 0, 0, rate);
        let mut e = Engine::new(rate, true, place);
        let mut worst = 0;
        for b in air.chunks(960) {
            e.push(b, place);
            let l = texts(&e);
            if l.len() > worst {
                println!("{:.0} s: {:?}", e.now, l);
                worst = l.len();
            }
        }
        assert_eq!(worst, 0);
    }

    /// A spotted signal has its line at once, and the call turns into one that was read. A
    /// spot with another call than what is sent there is dropped; one where nothing is does
    /// nothing; and signals without a spot are read as ever.
    #[test]
    fn spots_bring_lines_sooner() {
        let rate = 48_000;
        let mut air = Vec::new();
        on_air(&mut air, "R R TU FER CALL OM = CQ CQ DE W1AW W1AW K CQ DE W1AW", 300.0, 0.1, 20.0, rate);
        on_air(&mut air, "CQ CQ DE N0AX N0AX K CQ CQ DE N0AX N0AX K", -900.0, 0.1, 22.0, rate);
        on_air(&mut air, "CQ TEST VE3NEA VE3NEA TEST CQ TEST VE3NEA TEST", 2000.0, 0.1, 25.0, rate);
        noise(&mut air, 0.004);
        let place = Place::iq(VFO, 0, 0, rate);
        let spot = |call: &str, off: i64, min: u64| Known { call: call.into(), hz: VFO + off, age: Duration::from_secs(min * 60) };
        let known = Arc::new(vec![spot("K1OLD", 350, 15), spot("W1AW", 400, 2), spot("JA1XYZ", -900, 1), spot("DL1ABC", 5000, 1)]);
        let mut first = Vec::new();
        for with in [false, true] {
            let mut e = Engine::new(rate, true, place);
            if with {
                e.known = Arc::clone(&known);
            }
            let mut seen = [0.0f64; 2];
            for b in air.chunks(960) {
                e.push(b, place);
                let l = e.lines().into_iter().flatten().find(|l| (l.hz - VFO - 300).abs() < 20);
                if let Some(l) = l {
                    if seen[0] == 0.0 {
                        seen[0] = e.now;
                        assert_eq!((l.who.as_deref(), l.read), if with { (Some("W1AW"), false) } else { (None, false) });
                    }
                    if l.read && seen[1] == 0.0 {
                        seen[1] = e.now;
                    }
                }
            }
            println!("line, call read: {:?}", seen);
            first.push(seen);
            let mut l: Vec<Line> = e.lines().into_iter().flatten().collect();
            l.sort_by_key(|l| l.hz);
            let who: Vec<_> = l.iter().map(|l| (l.who.as_deref().unwrap_or(""), l.read)).collect();
            assert_eq!(who, [("N0AX", true), ("W1AW", true), ("VE3NEA", true)]);
            assert!(errors("CQ CQ DE N0AX N0AX K CQ CQ DE N0AX N0AX K", l[0].text.trim()) < 0.2);
        }
        assert!(first[1][0] < 2.6 && first[1][0] + 2.0 < first[0][0], "{:?}", first);
        assert!(first[1][1] > 0.0 && first[1][1] <= first[0][1]);
    }

    #[test]
    fn tells_who_sends() {
        let signed = |t: &str| calls_in(t).0;
        assert_eq!(signed("CQ CQ DE W1AW W1AW K "), ["W1AW"]);
        assert_eq!(signed("CQ TEST VE3NEA VE3NEA TEST "), ["VE3NEA"]);
        assert_eq!(signed("CQ POTA DE K4SWL K "), ["K4SWL"]);
        assert_eq!(signed("CQDEW1AW K DEN0AX K "), ["W1AW", "N0AX"]);
        // The other station's call, and one that is not complete yet
        assert!(signed("K9CT 5NN K9CT TU DE W1A").is_empty());
        assert!(signed("DE1ABC 5NN ").is_empty());
        assert!(alike("K9CT", "K9CE") && alike("K9CT", "K9T") && alike("W1AW", "W1AW/4") && !alike("K9CT", "N0AX"));
    }

    /// The dongle is 90 Hz off and put right: the lines go along, and go on
    #[test]
    fn lines_follow_a_correction() {
        let rate = 48_000;
        let mut air = Vec::new();
        on_air(&mut air, "CQ CQ DE W1AW W1AW K CQ CQ DE W1AW W1AW K CQ CQ DE W1AW K", 310.0, 0.1, 22.0, rate);
        on_air(&mut air, "CQ TEST WR9R WR9R TEST CQ TEST WR9R WR9R TEST CQ TEST WR9R", -790.0, 0.1, 25.0, rate);
        noise(&mut air, 0.004);
        let mut e = Engine::new(rate, true, Place::iq(VFO, 0, 0, rate));
        let (a, b) = air.split_at(rate as usize * 15);
        run(&mut e, a, Place::iq(VFO, 0, 0, rate));
        let before = e.lines();
        assert_eq!(before.iter().flatten().count(), 2);
        for (i, off) in [20, 40, 60, 75, 85, 90].into_iter().enumerate() {
            let n = rate as usize;
            run(&mut e, &b[i * n..(i + 1) * n], Place::iq(VFO, off, off, rate));
        }
        // The K3 takes another filter: its IF goes 550 Hz away, and the I/Q with it
        let if_moved = 550;
        let mut m = Mixer::new(rate as f64);
        let b: Vec<Complex32> = b.iter().map(|&s| s * m.next(-if_moved as f64)).collect();
        run(&mut e, &b[6 * rate as usize..], Place::iq(VFO, 90 + if_moved, 90, rate));
        let after = e.lines();
        for (x, y) in before.iter().zip(&after) {
            match (x, y) {
                (Some(x), Some(y)) => {
                    assert!((y.hz - x.hz - 90).abs() <= 10, "{} to {}", x.hz, y.hz);
                    assert!(y.text.starts_with(x.text.trim_end()) && y.text.len() > x.text.len() + 8, "{:?}", y);
                }
                (None, None) => {}
                _ => panic!("{:?} {:?}", before, after),
            }
        }
    }

    #[test]
    fn transmitting_ends_a_word_and_lines_stay() {
        let rate = 48_000;
        let mut air = Vec::new();
        on_air(&mut air, A, 200.0, 0.1, 25.0, rate);
        noise(&mut air, 0.004);
        let place = Place::iq(VFO, 0, 0, rate);
        let mut e = Engine::new(rate, true, place);
        run(&mut e, &air, place);
        let before = texts(&e);
        e.hold();
        e.hold();
        assert_eq!(before, texts(&e));
        assert_eq!(before.len(), 1);
        run(&mut e, &air, place);
        assert_eq!(texts(&e).len(), 1);
        assert!(texts(&e)[0].1.len() > before[0].1.len() + 20, "{:?}", texts(&e));
    }

    #[test]
    fn finds_calls_in_words() {
        for (w, want) in [
            ("WR9R", "WR9R"), ("DEWR9R", "WR9R"), ("CQDEW1AW", "W1AW"), ("(K9CT", "K9CT"), ("VE3NEA=", "VE3NEA"),
            ("S51A", "S51A"), ("9A1A", "9A1A"), ("3DA0RU", "3DA0RU"), ("F/WR9R/P", "F/WR9R/P"), ("W1AW/4", "W1AW/4"),
            ("4X4AA", "4X4AA"), ("DL1ABC", "DL1ABC"), ("DEDL1ABC", "DL1ABC"), ("W100AW", "W100AW"), ("wr9r?", "WR9R"),
            ("DE1ABC", "DE1ABC"), ("2E0XYZ", "2E0XYZ"), ("LZ1AA", "LZ1AA"),
        ] {
            assert_eq!(call_in(w).as_deref(), Some(want), "{}", w);
        }
        for w in ["599", "5NN", "UR", "RST", "CQ", "73", "599K", "1500W", "R5NN", "UR599TU", "IC7300", "K3", "", "/", "TU5", "10W"] {
            assert_eq!(call_in(w), None, "{}", w);
        }
        assert_eq!(maybe_call("K9C?").as_deref(), Some("K9C"));
        assert!(maybe_call("5NN").is_none() && maybe_call("UR").is_none() && maybe_call("73").is_none());
        assert_eq!(words("CQ DE  WR9R "), [(0, "CQ"), (3, "DE"), (7, "WR9R")]);
    }
}
