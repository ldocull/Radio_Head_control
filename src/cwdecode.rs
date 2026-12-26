//! CW decoder: text from the radio's received audio, for radios that do not decode CW
//! themselves (the Yaesus) or as a second opinion on an Elecraft.
//!
//! The audio is brought down to 4 kHz, the strongest tone near the CW pitch is found, and its
//! strength is followed 250 times a second. From there it is not cut into marks and spaces
//! with a threshold: every way to read the signal as Morse characters is scored (how well
//! the tone's strength fits, how well the lengths fit the speed, how common the character is)
//! and the best one so far is kept, at about twenty speeds side by side. The speed whose
//! reading scores best is shown. Text comes out once it is a few dits old, when later marks
//! can hardly change it. Noise alone scores best as "nothing sent", which is the squelch.

use rustfft::{num_complex::Complex32, Fft, FftPlanner};
use std::collections::VecDeque;
use std::f32::consts::PI;
use std::sync::Arc;

/// Characters, their code and how often they come up on the air (per thousand, roughly).
/// Prosigns are written as the K3 does: = BT, + AR, ( KN, * SK, % AS.
const CODES: [(char, &str, f32); 47] = [
    ('A', ".-", 65.0), ('B', "-...", 16.0), ('C', "-.-.", 35.0), ('D', "-..", 40.0), ('E', ".", 100.0),
    ('F', "..-.", 20.0), ('G', "--.", 18.0), ('H', "....", 35.0), ('I', "..", 50.0), ('J', ".---", 8.0),
    ('K', "-.-", 28.0), ('L', ".-..", 30.0), ('M', "--", 25.0), ('N', "-.", 65.0), ('O', "---", 55.0),
    ('P', ".--.", 18.0), ('Q', "--.-", 15.0), ('R', ".-.", 58.0), ('S', "...", 50.0), ('T', "-", 80.0),
    ('U', "..-", 28.0), ('V', "...-", 10.0), ('W', ".--", 22.0), ('X', "-..-", 8.0), ('Y', "-.--", 16.0),
    ('Z', "--..", 6.0), ('0', "-----", 8.0), ('1', ".----", 8.0), ('2', "..---", 8.0), ('3', "...--", 8.0),
    ('4', "....-", 8.0), ('5', ".....", 14.0), ('6', "-....", 6.0), ('7', "--...", 6.0), ('8', "---..", 6.0),
    ('9', "----.", 14.0), ('?', "..--..", 6.0), ('/', "-..-.", 5.0), ('=', "-...-", 6.0), ('.', ".-.-.-", 3.0),
    (',', "--..--", 3.0), ('+', ".-.-.", 2.0), ('*', "...-.-", 2.0), ('(', "-.--.", 1.5), ('%', ".-...", 0.5),
    ('-', "-....-", 0.5), ('\'', ".----.", 0.3),
];

/// A character's dits and dahs, as the keyer sends it
pub fn code(c: char) -> Option<&'static str> {
    if c == '!' {
        return Some("...-.");
    }
    CODES.iter().find(|x| x.0 == c).map(|x| x.1)
}

/// The Morse tree: node 0 is "nothing yet"; each other node is a run of dits and dahs that
/// begins at least one character.
struct Tree {
    /// (parent, is a dah) for node i + 1
    from: Vec<(usize, bool)>,
    /// Character at each node, with its prior's logarithm
    ch: Vec<Option<(char, f64)>>,
    /// Length of each node's marks and the gaps between them, and of its marks, in dits
    dits: Vec<(u32, u32)>,
}

impl Tree {
    fn new() -> Self {
        let mut t = Tree { from: vec![(0, false)], ch: vec![None], dits: vec![(0, 0)] };
        let total: f32 = CODES.iter().map(|c| c.2).sum();
        for (c, code, freq) in CODES {
            let mut at = 0;
            for e in code.chars() {
                let key = (at, e == '-');
                at = match (1..t.from.len()).find(|&i| t.from[i] == key) {
                    Some(i) => i,
                    None => {
                        t.from.push(key);
                        t.ch.push(None);
                        let (all, on) = t.dits[at];
                        let mark = if e == '-' { 3 } else { 1 };
                        t.dits.push((all + (at > 0) as u32 + mark, on + mark));
                        t.from.len() - 1
                    }
                };
            }
            t.ch[at] = Some((c, ((freq / total) as f64).ln()));
        }
        t
    }
}

/// Steps per second at which the tone's strength is weighed, nominally.
const STEP_RATE: f32 = 250.0;
const SPEED_MIN: f32 = 8.0;
const SPEED_MAX: f32 = 50.0;
const SPEED_STEP: f32 = 1.09;
/// Spread of the lengths people and keyers send (as a natural logarithm).
const SPREAD_DIT: f32 = 0.22;
const SPREAD_DAH: f32 = 0.20;
const SPREAD_GAP: f32 = 0.30;
const SPREAD_LETTER: f32 = 0.27;
const SPREAD_WORD: f32 = 0.30;
/// A character that comes out of silence must be this much better than silence.
const ONSET: f64 = -7.0;
const NONE: f64 = -1e30;
const NO_LINK: u64 = u64::MAX;

/// Lengths from `first` (in a reader's own steps) with the log of their probability.
struct Lengths {
    first: usize,
    ln_p: Vec<f64>,
}

impl Lengths {
    /// Around `mid` dits of `dit` steps of the reader, each `every` steps of the signal. The
    /// probability is per step of the signal, so that readers can be compared.
    fn new(mid: f32, dit: f32, every: u64, spread: f32) -> Self {
        let m = mid * dit;
        let first = ((m * (-2.6 * spread).exp()).floor() as usize).max(1);
        let last = ((m * (2.6 * spread).exp()).ceil() as usize).max(first + 1);
        let ln_p = (first..=last)
            .map(|d| {
                let x = (d as f32 / m).ln() / spread;
                (-(d as f32 * every as f32 * spread * (2.0 * PI).sqrt()).ln() - x * x / 2.0) as f64
            })
            .collect();
        Lengths { first, ln_p }
    }

    fn last(&self) -> usize {
        self.first + self.ln_p.len() - 1
    }

    fn oldest_first(mut self) -> Self {
        self.ln_p.reverse();
        self
    }
}

/// A finished character in a reading, linked to the one before.
#[derive(Clone, Copy)]
struct Link {
    prev: u64,
    ch: char,
    /// A word gap follows
    space: bool,
    /// When its last mark ended (step)
    end: u64,
    /// As in `Tree`
    dits: (u32, u32),
}

const LINKS: usize = 1 << 14;

/// The last `len` values of something, to be read as one slice: every value is kept twice.
struct Ring<T> {
    v: Vec<T>,
    len: usize,
}

impl<T: Copy> Ring<T> {
    fn new(empty: T, len: usize) -> Self {
        Ring { v: vec![empty; 2 * len], len }
    }

    /// `now` is the step modulo `len`
    fn put(&mut self, now: usize, x: T) {
        self.v[now] = x;
        self.v[now + self.len] = x;
    }

    /// That of `age` steps ago
    fn at(&self, now: usize, age: usize) -> T {
        self.v[now + self.len - age]
    }

    /// Those of `last` to `first` steps ago, the oldest first
    fn span(&self, now: usize, first: usize, last: usize) -> &[T] {
        &self.v[now + self.len - last..=now + self.len - first]
    }
}

/// The largest sum of two values side by side, and where.
fn best_sum(a: &[f64], b: &[f64]) -> (f64, usize) {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    // (four at a time, which the compiler turns into vector instructions)
    let mut top = [f64::MIN; 4];
    let mut four = a.chunks_exact(4).zip(b.chunks_exact(4));
    for (x, y) in &mut four {
        for k in 0..4 {
            let s = x[k] + y[k];
            top[k] = if s > top[k] { s } else { top[k] };
        }
    }
    let mut max = top[0].max(top[1]).max(top[2].max(top[3]));
    for k in n / 4 * 4..n {
        max = max.max(a[k] + b[k]);
    }
    // (the newest of equals, as they are read oldest first)
    let at = (0..n).rev().find(|&k| a[k] + b[k] == max).unwrap_or(0);
    (max, at)
}

/// The best readings at one speed.
struct Reader {
    /// Length of a dit, in steps of the signal
    dit: f32,
    /// It works in steps this many times longer, about seven to a dit (less work)
    every: u64,
    wpm: f32,
    /// Its step
    t: u64,
    /// Lately, per node: score and link at the start of the character, of readings whose
    /// mark just ended, and whose gap inside a character just ended
    mark: Vec<(Ring<f64>, Ring<u64>)>,
    gap: Vec<(Ring<f64>, Ring<u64>)>,
    /// Best reading that can start a character here, and nothing being sent
    start: (Ring<f64>, Ring<u64>),
    idle: (f64, u64),
    /// Best complete character just ended: score; link and node
    done: (Ring<f64>, Ring<(u64, usize)>),
    /// Readings in the middle of a mark that follows each node
    on: Vec<(f64, u64)>,
    links: Vec<Link>,
    made: u64,
    dits: Lengths,
    dahs: Lengths,
    gaps: Lengths,
    letters: Lengths,
    words: Lengths,
    idle_after: usize,
    /// For this step: what a dit and a dah of each length are worth, the longest first
    dit_worth: Vec<f64>,
    dah_worth: Vec<f64>,
    /// Readings this much worse than the best are not followed further (the skimmer's
    /// decoders), and the last step each node had one that is, as in `mark` and `gap`
    beam: f64,
    mark_good: Vec<u64>,
    gap_good: Vec<u64>,
    /// Best score now, and how much better than the rest it has been lately
    best: (f64, u64),
    merit: f64,
    recent: f64,
}

impl Reader {
    fn new(wpm: f32, rate: f32, nodes: usize, links: usize, beam: f64) -> Self {
        let dit = 1.2 / wpm * rate;
        let every = ((dit / 6.5) as u64).max(1);
        let own = dit / every as f32;
        let dits = Lengths::new(1.0, own, every, SPREAD_DIT);
        let dahs = Lengths::new(3.0, own, every, SPREAD_DAH);
        let gaps = Lengths::new(1.0, own, every, SPREAD_GAP);
        let letters = Lengths::new(3.1, own, every, SPREAD_LETTER);
        let words = Lengths::new(7.0, own, every, SPREAD_WORD);
        let idle_after = words.last();
        let near = dits.last().max(dahs.last()).max(gaps.last()) + 1;
        let both = |len| (Ring::new(NONE, len), Ring::new(NO_LINK, len));
        assert!(links.is_power_of_two());
        Reader {
            dit,
            every,
            wpm,
            t: 0,
            mark: (0..nodes).map(|_| both(near)).collect(),
            gap: (0..nodes).map(|_| both(near)).collect(),
            start: both(near),
            idle: (0.0, NO_LINK),
            done: (Ring::new(NONE, idle_after + 2), Ring::new((NO_LINK, 0), idle_after + 2)),
            on: vec![(NONE, NO_LINK); nodes],
            links: vec![Link { prev: NO_LINK, ch: ' ', space: false, end: 0, dits: (0, 0) }; links],
            made: 0,
            dit_worth: vec![0.0; dits.ln_p.len()],
            dah_worth: vec![0.0; dahs.ln_p.len()],
            dits,
            dahs,
            gaps: gaps.oldest_first(),
            letters: letters.oldest_first(),
            words: words.oldest_first(),
            idle_after,
            beam,
            mark_good: vec![0; nodes],
            gap_good: vec![0; nodes],
            best: (0.0, NO_LINK),
            merit: 0.0,
            recent: 0.0,
        }
    }

    fn link(&mut self, l: Link) -> u64 {
        let id = self.made;
        let n = self.links.len();
        self.links[id as usize & (n - 1)] = l;
        self.made += 1;
        id
    }

    fn get(&self, id: u64) -> Option<Link> {
        let n = self.links.len();
        (id != NO_LINK && id + n as u64 > self.made).then(|| self.links[id as usize & (n - 1)])
    }

    /// Go on to its next step. `sum` is the running total of the evidence for "tone on" (its last
    /// values), as (total before step t) = sum(t).
    fn step(&mut self, tree: &Tree, sum: &impl Fn(u64) -> f64) {
        let nodes = tree.from.len();
        let t = self.t;
        self.t += 1;
        let k = self.every;
        let sum = |t: u64| sum(t * k);
        // Scores at `t` describe what ended right before step t's end
        let now = (t % self.start.0.len as u64) as usize;
        let slow = (t % self.done.0.len as u64) as usize;
        let total = sum(t + 1);
        let gained = total - sum(t);
        for n in 0..nodes {
            let r = if n == 0 { &self.start } else { &self.gap[n] };
            let from = r.0.at(now, 1);
            let on = &mut self.on[n];
            if from > on.0 {
                *on = (from, r.1.at(now, 1));
            }
            on.0 += gained;
        }

        // A mark that ends now, by its length: the same for every character
        for (worth, len) in [(&mut self.dit_worth, &self.dits), (&mut self.dah_worth, &self.dahs)] {
            let last = len.last();
            for (i, w) in worth.iter_mut().enumerate() {
                let age = (last - i) as u64;
                *w = len.ln_p[last - i - len.first] + if age <= t + 1 { total - sum(t + 1 - age) } else { 0.0 };
            }
        }
        let bar = self.best.0 - self.beam;
        let mut done = (NONE, NO_LINK, 0);
        for n in 1..nodes {
            let (parent, dah) = tree.from[n];
            if parent != 0 && self.gap_good[parent] + self.start.0.len as u64 <= t {
                self.mark[n].0.put(now, NONE);
                continue;
            }
            let (len, worth) = if dah { (&self.dahs, &self.dah_worth) } else { (&self.dits, &self.dit_worth) };
            let from = if parent == 0 { &self.start } else { &self.gap[parent] };
            let (s, i) = best_sum(from.0.span(now, len.first, len.last()), worth);
            let best = if s > NONE { (s, from.1.at(now, len.last() - i)) } else { (NONE, NO_LINK) };
            self.mark[n].0.put(now, best.0);
            self.mark[n].1.put(now, best.1);
            if best.0 > bar {
                self.mark_good[n] = t;
            }
            if let Some((_, prior)) = tree.ch[n] {
                if best.0 + prior > done.0 {
                    done = (best.0 + prior, best.1, n);
                }
            }
        }
        self.done.0.put(slow, done.0);
        self.done.1.put(slow, (done.1, done.2));
        for n in 1..nodes {
            let (mark, gap) = (&self.mark[n], &mut self.gap[n]);
            if self.mark_good[n] + (self.gaps.last() as u64) < t {
                gap.0.put(now, NONE);
                continue;
            }
            let (s, i) = best_sum(mark.0.span(now, self.gaps.first, self.gaps.last()), &self.gaps.ln_p);
            let best = if s > NONE { (s, mark.1.at(now, self.gaps.last() - i)) } else { (NONE, NO_LINK) };
            gap.0.put(now, best.0);
            gap.1.put(now, best.1);
            if best.0 > bar {
                self.gap_good[n] = t;
            }
        }

        // Between characters: a letter gap, a word gap, or silence
        let pick = |len: &Lengths, share: f64| {
            let (s, i) = best_sum(self.done.0.span(slow, len.first, len.last()), &len.ln_p);
            if s > NONE { (s + share, len.last() - i) } else { (NONE, 0) }
        };
        let letter = pick(&self.letters, (0.78f64).ln());
        let word = pick(&self.words, (0.20f64).ln());
        let long = self.done.0.at(slow, self.idle_after) - 4.0;
        let mut start = (self.idle.0 + ONSET, self.idle.1);
        let (gap, space) = if letter.0 >= word.0 { (letter, false) } else { (word, true) };
        if gap.0 > start.0 {
            let (prev, n) = self.done.1.at(slow, gap.1);
            let ch = tree.ch[n].map_or(' ', |c| c.0);
            let id = self.link(Link { prev, ch, space, end: (t - gap.1 as u64) * self.every, dits: tree.dits[n] });
            start = (gap.0, id);
        }
        self.start.0.put(now, start.0);
        self.start.1.put(now, start.1);
        if long > self.idle.0 {
            let (prev, n) = self.done.1.at(slow, self.idle_after);
            let ch = tree.ch[n].map_or(' ', |c| c.0);
            let id = self.link(Link { prev, ch, space: true, end: (t - self.idle_after as u64) * self.every, dits: tree.dits[n] });
            self.idle = (long, id);
        }

        let mut best = if start.0 > self.idle.0 { start } else { self.idle };
        for age in 0..=self.idle_after {
            let c = self.done.0.at(slow, age);
            if c > best.0 {
                best = (c, self.done.1.at(slow, age).0);
            }
        }
        for n in 0..nodes {
            for r in [&self.mark[n], &self.gap[n]] {
                if r.0.at(now, 0) > best.0 {
                    best = (r.0.at(now, 0), r.1.at(now, 0));
                }
            }
            if self.on[n].0 > best.0 {
                best = self.on[n];
            }
        }
        self.best = best;
    }

    /// Characters of the best reading that ended after `after` and by `until`, oldest first.
    fn text(&self, after: u64, until: u64) -> Vec<Link> {
        let mut v = Vec::new();
        let mut id = self.best.1;
        while let Some(l) = self.get(id) {
            if (l.end as f32) <= after as f32 + 2.4 * self.dit {
                break;
            }
            if l.end <= until {
                v.push(l);
            }
            id = l.prev;
        }
        v.reverse();
        v
    }
}

/// Modified Bessel function I0, as a logarithm.
fn ln_i0(x: f32) -> f32 {
    if x < 3.75 {
        let y = (x / 3.75).powi(2);
        (1.0 + y * (3.515_623 + y * (3.089_942 + y * (1.206_749 + y * (0.265_973 + y * (0.036_077 + y * 0.004_581))))))
            .ln()
    } else {
        x - 0.5 * (2.0 * PI * x).ln() + 1.0 / (8.0 * x)
    }
}

/// A low-pass FIR that keeps one sample in `keep`.
pub struct Decimator<T> {
    taps: Vec<f32>,
    keep: usize,
    buf: VecDeque<T>,
    skip: usize,
}

impl<T: Copy + std::ops::Mul<f32, Output = T> + std::iter::Sum> Decimator<T> {
    pub fn new(rate: f32, cutoff: f32, keep: usize, len: usize) -> Self {
        let mid = (len - 1) as f32 / 2.0;
        let mut taps: Vec<f32> = (0..len)
            .map(|i| {
                let x = i as f32 - mid;
                let s = if x == 0.0 { 2.0 * cutoff / rate } else { (2.0 * PI * cutoff / rate * x).sin() / (PI * x) };
                s * (0.54 - 0.46 * (2.0 * PI * i as f32 / (len - 1) as f32).cos())
            })
            .collect();
        let sum: f32 = taps.iter().sum();
        taps.iter_mut().for_each(|t| *t /= sum);
        Decimator { taps, keep, buf: VecDeque::with_capacity(len), skip: 0 }
    }

    pub fn push(&mut self, v: T) -> Option<T> {
        if self.buf.len() == self.taps.len() {
            self.buf.pop_front();
        }
        self.buf.push_back(v);
        self.skip += 1;
        if self.skip < self.keep || self.buf.len() < self.taps.len() {
            return None;
        }
        self.skip = 0;
        Some(self.buf.iter().zip(&self.taps).map(|(&a, &b)| a * b).sum())
    }
}

/// Tones are looked for this far from the pitch, and within these limits.
const TONE_RANGE: f32 = 300.0;
const TONE_LIMITS: (f32, f32) = (250.0, 1500.0);
const FFT_LEN: usize = 1024;
const FFT_HOP: usize = 256;

/// What the decoder hears, for the decode line.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Heard {
    /// Speed, while somebody is being read
    pub wpm: Option<f32>,
    /// The tone followed, Hz
    pub tone_hz: f32,
    /// Input level, dBFS (RMS)
    pub level_db: f32,
}

pub struct CwDecoder {
    tree: Tree,
    readers: Vec<Reader>,
    current: usize,

    // Audio to 4 kHz
    audio: Decimator<f32>,
    rate: f32,
    /// The last two seconds of it, to read again when the tone is found
    recent: VecDeque<f32>,
    level: f32,

    // Finding the tone
    fft: Arc<dyn Fft<f32>>,
    window: Vec<f32>,
    /// How far from the pitch
    range: f32,
    hop: usize,
    power: Vec<f32>,
    tone: Option<f32>,
    rival: u32,

    // Its strength
    phase: f32,
    narrow: Decimator<Complex32>,
    step_rate: f32,
    strengths: VecDeque<f32>,
    amp: f32,
    noise: f32,
    /// Running total of the evidence, by step, for the last SUMS steps
    sums: Vec<f64>,
    t: u64,
    /// Where the text already given out ends
    given: u64,
    last_given: Option<u64>,
    /// The speed of the last characters, and whether the last one was followed by a space
    speeds: VecDeque<f32>,
    spaced: bool,
    /// Text not given out yet because it may be noise, and since when
    /// (with how clear each character was, see `clear`)
    held: Vec<(Link, f64)>,
    held_since: u64,
    /// Running total of the evidence for "tone on" alone, like `sums`; and how clear the
    /// marks of the last seconds were: totals of the evidence squared and of the evidence
    marks: Vec<f64>,
    clear: (f64, f64),
}

/// How much better than "nothing is sent" the last seconds must read before text is given
/// out. Noise reaches about half of it; a signal that can be read is far above.
const SQUELCH: f64 = 110.0;

/// Nothing at all is coming in (the radio is off or muted): says nothing about the noise.
const SILENCE: f32 = 3e-7;

const SUMS: usize = 1 << 11;

impl CwDecoder {
    pub fn new(sample_rate: u32) -> Self {
        Self::with(sample_rate, TONE_RANGE, LINKS, f64::MAX)
    }

    /// For the skimmer, which brings each signal to the pitch itself: it looks only close
    /// by, and takes less memory and time.
    pub fn for_one_signal(sample_rate: u32) -> Self {
        Self::with(sample_rate, 50.0, LINKS / 4, 25.0)
    }

    fn with(sample_rate: u32, range: f32, links: usize, beam: f64) -> Self {
        let keep = ((sample_rate as f32 / 4000.0).round() as usize).max(1);
        let rate = sample_rate as f32 / keep as f32;
        let narrow_keep = (rate / STEP_RATE).round().max(1.0) as usize;
        let step_rate = rate / narrow_keep as f32;
        let tree = Tree::new();
        let mut readers = Vec::new();
        let mut wpm = SPEED_MIN;
        while wpm <= SPEED_MAX {
            readers.push(Reader::new(wpm, step_rate, tree.from.len(), links, beam));
            wpm *= SPEED_STEP;
        }
        let current = readers.iter().position(|r| r.wpm > 20.0).unwrap_or(0);
        CwDecoder {
            tree,
            readers,
            current,
            audio: Decimator::new(sample_rate as f32, 1650.0, keep, keep * 12 + 1),
            rate,
            recent: VecDeque::new(),
            level: 0.0,
            fft: FftPlanner::new().plan_fft_forward(FFT_LEN),
            window: (0..FFT_LEN).map(|i| 0.5 - 0.5 * (2.0 * PI * i as f32 / FFT_LEN as f32).cos()).collect(),
            range,
            hop: 0,
            power: vec![0.0; FFT_LEN / 2],
            tone: None,
            rival: 0,
            phase: 0.0,
            narrow: Decimator::new(rate, 62.0, narrow_keep, narrow_keep * 4 + 1),
            step_rate,
            strengths: VecDeque::new(),
            amp: 0.0,
            noise: 0.0,
            sums: vec![0.0; SUMS],
            t: 0,
            given: 0,
            last_given: None,
            speeds: VecDeque::new(),
            spaced: true,
            held: Vec::new(),
            held_since: 0,
            marks: vec![0.0; SUMS],
            clear: (0.0, 0.0),
        }
    }

    pub fn heard(&self) -> Heard {
        let reading = self.last_given.is_some_and(|g| (self.t - g) as f32 <= 4.0 * self.step_rate);
        let mut v: Vec<f32> = self.speeds.iter().copied().collect();
        v.sort_by(f32::total_cmp);
        let wpm = v.get(v.len() / 2).copied().unwrap_or(self.readers[self.current].wpm);
        Heard {
            wpm: reading.then_some(wpm),
            tone_hz: self.tone.unwrap_or(0.0),
            level_db: 10.0 * self.level.max(1e-12).log10(),
        }
    }

    /// Decode a block of mono audio; `pitch` is where the radio puts a tuned-in signal.
    /// Returns the text that became certain, "" for none.
    pub fn push(&mut self, block: &[f32], pitch: f32) -> String {
        let mut out = String::new();
        for &v in block {
            self.level += (v * v - self.level) * 1e-4;
            if let Some(a) = self.audio.push(v) {
                if self.recent.len() == 2 * self.rate as usize {
                    self.recent.pop_front();
                }
                self.recent.push_back(a);
                self.hop += 1;
                if self.hop >= FFT_HOP && self.recent.len() >= FFT_LEN {
                    self.hop = 0;
                    self.find_tone(pitch, &mut out);
                }
                self.follow(a, &mut out);
            }
        }
        out
    }

    /// Time in which nothing was received (the radio transmitted): ends the character.
    pub fn pause(&mut self) -> String {
        let mut out = String::new();
        for _ in 0..(1.5 * self.step_rate) as usize {
            self.advance(-1.0, &mut out);
        }
        self.recent.clear();
        out
    }

    /// Look for the strongest tone near the pitch, and change to it when it is clearly
    /// another one than now.
    fn find_tone(&mut self, pitch: f32, out: &mut String) {
        let from = self.recent.len() - FFT_LEN;
        let mut buf: Vec<Complex32> = self
            .recent
            .range(from..)
            .zip(&self.window)
            .map(|(&a, &w)| Complex32::new(a * w, 0.0))
            .collect();
        self.fft.process(&mut buf);
        for (p, c) in self.power.iter_mut().zip(&buf) {
            *p += (c.norm_sqr() - *p) * 0.12;
        }
        let hz = self.rate / FFT_LEN as f32;
        let lo = ((pitch - self.range).max(TONE_LIMITS.0) / hz) as usize;
        let hi = (((pitch + self.range).min(TONE_LIMITS.1)) / hz) as usize;
        // dB, less 6 at 200 Hz from the pitch
        let worth = |i: usize| {
            10.0 * (self.power[i - 1] + self.power[i] + self.power[i + 1]).max(1e-20).log10()
                - 6.0 * ((i as f32 * hz - pitch) / 200.0).powi(2)
        };
        let Some(best) = (lo.max(2)..hi.min(FFT_LEN / 2 - 2)).max_by(|&a, &b| worth(a).total_cmp(&worth(b))) else {
            return;
        };
        let (a, b, c) = (self.power[best - 1], self.power[best], self.power[best + 1]);
        let at = (best as f32 + (c - a) / (a + b + c).max(1e-20)) * hz;
        match self.tone {
            Some(tone) if (at - tone).abs() < 25.0 => {
                self.rival = 0;
                self.tone = Some(tone + (at - tone) * 0.1);
            }
            Some(tone) => {
                let here = ((tone / hz) as usize).clamp(2, FFT_LEN / 2 - 3);
                let now = worth(here).max(worth(here + 1));
                self.rival = if worth(best) > now + 4.0 { self.rival + 1 } else { 0 };
                if self.rival >= 5 {
                    self.retune(at, out);
                }
            }
            None => self.retune(at, out),
        }
    }

    /// Follow another tone, and read what it sent in the last seconds too.
    fn retune(&mut self, tone: f32, out: &mut String) {
        self.tone = Some(tone);
        self.strengths.clear();
        self.noise = 0.0;
        // First the levels, then the reading
        let back: Vec<f32> = self.recent.iter().copied().collect();
        let mut steps = Vec::new();
        for a in back {
            if let Some(r) = self.strength(a) {
                steps.push(r);
            }
        }
        self.strengths.extend(steps.iter().filter(|&&r| r > SILENCE));
        self.levels();
        for _ in 0..(1.0 * self.step_rate) as usize {
            self.advance(-1.0, out);
        }
        // What was read of it beside the tone is read again
        self.held.clear();
        self.given = self.t;
        self.rival = 0;
        for r in steps {
            let e = self.evidence(r);
            self.advance(e, out);
        }
    }

    fn strength(&mut self, a: f32) -> Option<f32> {
        let tone = self.tone?;
        self.phase = (self.phase + 2.0 * PI * tone / self.rate) % (2.0 * PI);
        self.narrow.push(Complex32::from_polar(a, -self.phase)).map(|z| z.norm())
    }

    fn follow(&mut self, a: f32, out: &mut String) {
        let Some(r) = self.strength(a) else { return };
        if r > SILENCE {
            if self.strengths.len() >= (2.5 * self.step_rate) as usize {
                self.strengths.pop_front();
            }
            self.strengths.push_back(r);
        }
        if self.t % 25 == 0 {
            self.levels();
        }
        let e = self.evidence(r);
        self.advance(e, out);
    }

    /// The strength of the tone and of the noise under it, from the last seconds: the two
    /// groups the readings fall into.
    fn levels(&mut self) {
        if self.strengths.len() < 100 {
            return;
        }
        let mut v: Vec<f32> = self.strengths.iter().copied().collect();
        v.sort_by(f32::total_cmp);
        let q = |f: f32| v[((v.len() - 1) as f32 * f) as usize];
        // (noise: standard deviation of each of the two components)
        let mut noise = (q(0.2) / 0.8).max(1e-9);
        let mut amp = q(0.93).max(noise * 2.0);
        for _ in 0..8 {
            let (mut wn, mut pn, mut ws, mut ps) = (1e-6f32, 0.0f32, 1e-6f32, 0.0f32);
            for &r in &v {
                let e = (ln_i0(amp * r / (noise * noise)) - amp * amp / (2.0 * noise * noise)).clamp(-30.0, 30.0);
                let s = 1.0 / (1.0 + (-e).exp());
                ws += s;
                ps += s * r * r;
                wn += 1.0 - s;
                pn += (1.0 - s) * r * r;
            }
            noise = (pn / wn / 2.0).sqrt().max(amp / 18.0).max(1e-9);
            amp = (ps / ws - 2.0 * noise * noise).max(0.0).sqrt().max(noise * 2.0);
        }
        // Faded marks count as noise above; the weakest quarter tells better then
        noise = noise.min(q(0.25) / 0.76 * 1.15).max(amp / 18.0).max(1e-9);
        self.amp = amp;
        self.noise = noise;
    }

    /// The logarithm of how much more likely this strength is with the tone on than off.
    fn evidence(&self, r: f32) -> f64 {
        if self.noise <= 0.0 || r <= SILENCE {
            return -1.0;
        }
        // Weaker than this nothing can be read; so noise does not pass for a weak signal
        let amp = self.amp.max(self.noise * 2.6);
        let n2 = self.noise * self.noise;
        // (0.6: neighbouring steps are not independent)
        // The signal may have faded since
        let at = |a: f32| ln_i0(a * r / n2) - a * a / (2.0 * n2);
        let (full, half, low) = (at(amp), at((amp * 0.5).max(self.noise * 2.2)), at((amp * 0.23).max(self.noise * 2.2)));
        let top = full.max(half).max(low);
        let e = top + (0.6 * (full - top).exp() + 0.25 * (half - top).exp() + 0.15 * (low - top).exp()).ln();
        (0.6 * e).clamp(-4.0, 4.0) as f64
    }

    fn advance(&mut self, evidence: f64, out: &mut String) {
        let i = self.t;
        self.sums[(i + 1) as usize % SUMS] = self.sums[i as usize % SUMS] + evidence;
        let on = evidence.max(0.0);
        self.marks[(i + 1) as usize % SUMS] = self.marks[i as usize % SUMS] + on;
        let sums = &self.sums;
        let sum = |k: u64| sums[k as usize % SUMS];
        let keep = 1.0 - 1.0 / (5.0 * self.step_rate as f64);
        let keep_recent = 1.0 - 1.0 / (2.0 * self.step_rate as f64);
        self.clear = (self.clear.0 * keep_recent + on * on, self.clear.1 * keep_recent + on);
        for r in &mut self.readers {
            // (its step t is complete with the signal's step (t + 1) * every - 1)
            if i + 1 < (r.t + 1) * r.every {
                continue;
            }
            let before = r.best.0;
            r.step(&self.tree, &sum);
            let gain = r.best.0 - before;
            r.merit = r.merit * keep.powi(r.every as i32) + gain;
            r.recent = r.recent * keep_recent.powi(r.every as i32) + gain;
        }
        self.t += 1;

        // The speed that reads best, with a liking for the usual ones
        let worth = |r: &Reader| r.merit - 2.0 * ((r.wpm / 22.0).ln() as f64).powi(2);
        let best = (0..self.readers.len())
            .max_by(|&a, &b| worth(&self.readers[a]).total_cmp(&worth(&self.readers[b])))
            .unwrap_or(0);
        if worth(&self.readers[best]) > worth(&self.readers[self.current]) + 2.0 {
            self.current = best;
        }

        // The sender has stopped: what comes next must open the squelch by itself, or noise would
        // still slip through for a few seconds after a strong signal
        let pause = (1.5 * self.step_rate).max(30.0 * self.readers[self.current].dit) as u64;
        if self.last_given.is_some_and(|g| self.t - g == pause) {
            self.readers.iter_mut().for_each(|r| r.recent = 0.0);
        }
        let r = &self.readers[self.current];
        let until = self.t.saturating_sub((7.5 * r.dit) as u64);
        for l in r.text(self.given, until) {
            if self.held.is_empty() {
                self.held_since = self.t;
            }
            let begun = l.end.saturating_sub((l.dits.0 as f32 * r.dit) as u64);
            let on = self.marks[l.end as usize % SUMS] - self.marks[begun as usize % SUMS];
            self.held.push((l, on / (l.dits.1 as f32 * r.dit) as f64));
            if !self.spaced {
                // From the end of one character to the end of the next: a letter gap more
                let dit = (l.end - self.given) as f32 / self.step_rate / (l.dits.0 + 3) as f32;
                if self.speeds.len() == 15 {
                    self.speeds.pop_front();
                }
                self.speeds.push_back(1.2 / dit.max(0.01));
            }
            self.spaced = l.space;
            self.given = l.end;
        }
        if !self.held.is_empty() {
            // (not while another tone is getting the upper hand: it will be read again then)
            if r.recent >= SQUELCH && self.rival == 0 {
                // Noise just before or after a signal is not let through with it
                let usual = self.clear.0 / self.clear.1.max(1e-9);
                let least = usual * if usual > 3.2 { 0.45 } else { 0.2 };
                for (l, _) in self.held.drain(..).filter(|h| h.1 > least) {
                    out.push(l.ch);
                    if l.space {
                        out.push(' ');
                    }
                    self.last_given = Some(self.t);
                }
            } else if (self.t - self.held_since) as f32 > 1.5 * self.step_rate {
                self.held.clear();
                self.speeds.clear();
            }
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A small random generator, so the tests always hear the same noise.
    pub struct Rng(pub u64);
    impl Rng {
        fn next(&mut self) -> f32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 40) as f32 / (1u64 << 24) as f32
        }
        pub fn normal(&mut self) -> f32 {
            (-2.0 * self.next().max(1e-9).ln()).sqrt() * (2.0 * PI * self.next()).cos()
        }
    }

    pub struct Sent {
        pub wpm: f32,
        pub tone: f32,
        /// Signal to noise in 2.5 kHz, dB
        pub snr: f32,
        /// Random error of every length, as a share of a dit
        pub jitter: f32,
        /// Depth of slow fading, 0 to 1
        pub fade: f32,
        pub rate: u32,
        pub seed: u64,
    }
    pub const PLAIN: Sent = Sent { wpm: 22.0, tone: 600.0, snr: 20.0, jitter: 0.0, fade: 0.0, rate: 48_000, seed: 7 };

    pub fn audio(text: &str, s: &Sent) -> Vec<f32> {
        let mut rng = Rng(s.seed * 7919 + 12345);
        let dit = 1.2 / s.wpm;
        let mut keys: Vec<(bool, f32)> = vec![(false, 1.0)];
        let mut len = |n: f32| ((n + s.jitter * rng.normal()) * dit).max(0.3 * dit);
        for c in text.chars() {
            if c == ' ' {
                keys.push((false, len(4.0)));
                continue;
            }
            let code = CODES.iter().find(|x| x.0 == c).unwrap().1;
            for e in code.chars() {
                keys.push((true, len(if e == '-' { 3.0 } else { 1.0 })));
                keys.push((false, len(1.0)));
            }
            keys.push((false, len(2.0)));
        }
        keys.push((false, 2.5));
        let mut rng = Rng(s.seed + 99);
        // Noise power in 2.5 kHz against the tone's 0.5 * a^2
        let a = 0.1f32;
        let sigma = (0.5 * a * a / 10f32.powf(s.snr / 10.0) * (s.rate as f32 / 2.0) / 2500.0).sqrt();
        let (mut env, mut n, mut v) = (0.0f32, 0u64, Vec::new());
        for (on, secs) in keys {
            for _ in 0..(secs * s.rate as f32) as usize {
                env += ((on as u8 as f32) - env) * (1.0 / (0.002 * s.rate as f32));
                let time = n as f32 / s.rate as f32;
                let fade = 1.0 - s.fade * (0.5 + 0.5 * (2.0 * PI * 0.25 * time).sin());
                let tone = (2.0 * PI * ((s.tone as f64 * n as f64 / s.rate as f64).fract() as f32)).sin();
                v.push(a * env * fade * tone + sigma * rng.normal());
                n += 1;
            }
        }
        v
    }

    fn decode(v: &[f32], rate: u32, pitch: f32) -> (String, Heard) {
        let mut d = CwDecoder::new(rate);
        let (mut s, mut heard) = (String::new(), Heard::default());
        for b in v.chunks(480) {
            s += &d.push(b, pitch);
            if d.heard().wpm.is_some() {
                heard = d.heard();
            }
        }
        (s.trim().to_string(), heard)
    }

    /// Share of characters wrong, left out or added
    pub fn errors(want: &str, got: &str) -> f32 {
        let (a, b): (Vec<char>, Vec<char>) = (want.chars().collect(), got.chars().collect());
        let mut row: Vec<usize> = (0..=b.len()).collect();
        for i in 1..=a.len() {
            let mut diag = row[0];
            row[0] = i;
            for j in 1..=b.len() {
                let d = if a[i - 1] == b[j - 1] { diag } else { diag.min(row[j]).min(row[j - 1]) + 1 };
                diag = row[j];
                row[j] = d;
            }
        }
        row[b.len()] as f32 / a.len() as f32
    }

    const QSO: &str = "CQ CQ DE WR9R WR9R K W1AW DE WR9R GM UR RST 599 599 = NAME IS LARRY QTH INDIANA HW? W1AW DE WR9R K";

    #[test]
    fn clean_signals_at_all_speeds() {
        for wpm in [10.0, 13.0, 18.0, 22.0, 28.0, 35.0, 45.0] {
            let (got, heard) = decode(&audio(QSO, &Sent { wpm, ..PLAIN }), 48_000, 600.0);
            assert_eq!(got, QSO, "{} wpm", wpm);
            let w = heard.wpm.unwrap();
            assert!((w / wpm - 1.0).abs() < 0.1, "{} read as {}", wpm, w);
        }
    }

    #[test]
    fn weak_uneven_and_fading_signals() {
        for s in [
            Sent { snr: -3.0, ..PLAIN },
            Sent { jitter: 0.2, snr: 6.0, ..PLAIN },
            Sent { fade: 0.8, ..PLAIN },
            Sent { tone: 720.0, wpm: 26.0, rate: 44_100, snr: 3.0, ..PLAIN },
        ] {
            let (got, _) = decode(&audio(QSO, &s), s.rate, 600.0);
            assert!(errors(QSO, &got) < 0.06, "{}", got);
        }
    }

    #[test]
    fn two_stations_in_turn() {
        let mut v = audio("CQ CQ DE W1AW W1AW K", &Sent { wpm: 18.0, tone: 560.0, ..PLAIN });
        v.extend(audio("W1AW DE WR9R WR9R K", &Sent { wpm: 32.0, tone: 650.0, snr: 10.0, ..PLAIN }));
        let (got, heard) = decode(&v, 48_000, 600.0);
        assert_eq!(got, "CQ CQ DE W1AW W1AW K W1AW DE WR9R WR9R K");
        assert!((heard.wpm.unwrap() - 32.0).abs() < 3.0);
        assert!((heard.tone_hz - 650.0).abs() < 5.0);
    }

    #[test]
    fn sound_that_starts_late() {
        for snr in [20.0, 8.0] {
            let mut v = vec![0.0; 48_000 * 5 + 1234];
            v.extend(audio(QSO, &Sent { wpm: 24.0, tone: 620.0, snr, ..PLAIN }));
            assert_eq!(decode(&v, 48_000, 600.0).0, QSO);
        }
    }

    #[test]
    fn no_stray_letters_after_a_strong_signal() {
        for seed in 1..=8 {
            for (snr, wpm) in [(30.0, 25.0), (12.0, 18.0)] {
                let s = Sent { snr, wpm, seed, ..PLAIN };
                let mut v = audio("TU 73 DE WR9R K", &s);
                // Ten more seconds of the same noise
                let mut rng = Rng(seed + 500);
                let sigma = (0.005 / 10f32.powf(snr / 10.0) * 24_000.0 / 2500.0).sqrt();
                v.extend((0..480_000).map(|_| sigma * rng.normal()));
                // (the first letter is another matter: it comes before the levels are known)
                let got = decode(&v, 48_000, 600.0).0;
                assert!(got.ends_with("U 73 DE WR9R K"), "{} dB, seed {}: {}", snr, seed, got);
            }
        }
    }

    #[test]
    fn noise_prints_nothing() {
        let mut rng = Rng(11);
        let v: Vec<f32> = (0..48_000 * 60).map(|_| 0.02 * rng.normal()).collect();
        assert_eq!(decode(&v, 48_000, 600.0).0, "");
        assert_eq!(decode(&vec![0.0; 48_000 * 10], 48_000, 600.0).0, "");
    }

    /// cargo test --release cw_table -- --ignored --nocapture
    #[test]
    #[ignore]
    fn cw_table() {
        for (name, base) in [
            ("keyer", PLAIN),
            ("hand, 15%", Sent { jitter: 0.15, ..PLAIN }),
            ("hand, 25%", Sent { jitter: 0.25, ..PLAIN }),
            ("fading", Sent { fade: 0.8, ..PLAIN }),
            ("35 wpm", Sent { wpm: 35.0, ..PLAIN }),
            ("13 wpm", Sent { wpm: 13.0, ..PLAIN }),
        ] {
            print!("{:>10}:", name);
            for snr in [20.0, 6.0, 0.0, -3.0, -6.0, -9.0] {
                let e: f32 = (1..=4)
                    .map(|seed| errors(QSO, &decode(&audio(QSO, &Sent { snr, seed, ..base }), 48_000, 600.0).0))
                    .sum();
                print!("  {:>4} dB {:>4.1}%", snr, e * 25.0);
            }
            println!();
        }
        let mut rng = Rng(5);
        let v: Vec<f32> = (0..48_000 * 120).map(|_| 0.02 * rng.normal()).collect();
        println!("two minutes of noise: {:?}", decode(&v, 48_000, 600.0).0);
        let t = std::time::Instant::now();
        let v = audio(QSO, &PLAIN);
        decode(&v, 48_000, 600.0);
        println!("{:.2} s for {:.1} s of audio", t.elapsed().as_secs_f32(), v.len() as f32 / 48_000.0);
    }
}
