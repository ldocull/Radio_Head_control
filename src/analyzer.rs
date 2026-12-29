//! The antenna analyzer: sweeps a K3 or KX3 over part of a band with its TUNE carrier and
//! reads the SWR at each step. `run` works in the CAT thread with the radio to itself, so
//! nothing else can send a command meanwhile, and the window hanging cannot leave it keyed.
//!
//! Rules: every frequency is checked against the band before it is sent, the first one is
//! read back before the carrier goes on and every one after it is set, and whatever ends the
//! sweep, the radio goes to receive before anything is put back.

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Kept clear of each band edge, Hz
const MARGIN: i64 = 500;
/// Readings in a sweep, whatever its width
const STEPS: i64 = 40;
/// Steps no finer than this, Hz
const FINEST: i64 = 50;
/// The longest the carrier may be on
const MOST: Duration = Duration::from_secs(45);
pub const MOST_WATTS: f32 = 20.0;
/// TUNE on a Yaesu goes from 5 to 10 W
pub const YAESU_WATTS: (f32, f32) = (5.0, 10.0);
/// The graph's top; anything above is drawn there
pub const TOP_SWR: f32 = 10.0;

/// Where a band may be swept (its K3 number): the US edges, less a margin. Not 60 m, where
/// only channels and a narrow segment are allowed, and not 2 m.
pub fn limits(band: u8) -> Option<(i64, i64)> {
    let (lo, hi) = match band {
        0 => (1_800_000, 2_000_000),
        1 => (3_500_000, 4_000_000),
        3 => (7_000_000, 7_300_000),
        4 => (10_100_000, 10_150_000),
        5 => (14_000_000, 14_350_000),
        6 => (18_068_000, 18_168_000),
        7 => (21_000_000, 21_450_000),
        8 => (24_890_000, 24_990_000),
        9 => (28_000_000, 29_700_000),
        10 => (50_000_000, 54_000_000),
        _ => return None,
    };
    Some((lo + MARGIN, hi - MARGIN))
}

/// `from` to `to` cut to the band; None if nothing of it is left
pub fn trim(band: u8, from: i64, to: i64) -> Option<(i64, i64)> {
    let (lo, hi) = limits(band)?;
    let (a, b) = (from.min(to).max(lo), from.max(to).min(hi));
    (b - a >= FINEST).then_some((a, b))
}

/// The frequencies of a sweep, on whole 10 Hz, all within the band
pub fn points(band: u8, from: i64, to: i64) -> Vec<i64> {
    let Some((a, b)) = trim(band, from, to) else { return Vec::new() };
    let n = ((b - a) / FINEST).clamp(1, STEPS);
    let (lo, hi) = limits(band).unwrap();
    (0..=n).map(|i| (a + (b - a) * i / n) / 10 * 10).filter(|f| (lo..=hi).contains(f)).collect()
}

#[derive(Clone, Debug)]
pub struct Plan {
    pub band: u8,
    pub points: Vec<i64>,
    pub watts: f32,
    pub kx3: bool,
    /// An FT-710 or FT-891, spoken to through yaesu.rs
    pub yaesu: bool,
    /// The Yaesu's own tuner out of line for the sweep
    pub no_tuner: bool,
    /// The TUNE switch (SWHnn)
    pub tune: u8,
    /// Sent in CW at the end
    pub call: Option<String>,
    /// The K3's own fixed TUNE power, when the operator has said yes to it
    pub fixed_ok: Option<f32>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum End {
    Done,
    Cancelled,
    /// TUNE gives this many watts whatever the power is set to: nothing was sent
    FixedPower(f32),
    Failed(String),
}

#[derive(Clone, Default, Debug)]
pub struct Progress {
    pub running: bool,
    pub swr: Vec<(i64, f32)>,
    pub end: Option<End>,
    /// Something to know besides
    pub note: String,
}

/// Shared by the window and the CAT thread
#[derive(Clone, Default, Debug)]
pub struct Live {
    pub progress: Arc<Mutex<Progress>>,
    cancel: Arc<AtomicBool>,
    /// When the CAT thread last did something for it
    beat: Arc<Mutex<Option<Instant>>>,
}

/// Longer than anything in a sweep takes without a word to or from the radio
pub const STUCK: Duration = Duration::from_secs(8);

impl Live {
    pub fn get(&self) -> Progress {
        self.progress.lock().unwrap().clone()
    }
    /// Before the plan goes to the CAT thread
    pub fn begin(&self) {
        self.cancel.store(false, Ordering::SeqCst);
        *self.progress.lock().unwrap() = Progress { running: true, ..Default::default() };
        self.beat();
    }
    fn beat(&self) {
        *self.beat.lock().unwrap() = Some(Instant::now());
    }
    /// The CAT thread has not been heard of for too long: it hangs, or is gone
    pub fn is_stuck(&self) -> bool {
        self.is_running() && self.beat.lock().unwrap().is_some_and(|t| t.elapsed() > STUCK)
    }
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
    pub fn is_running(&self) -> bool {
        self.progress.lock().unwrap().running
    }
    /// It did not come to a sweep, or that has ended
    pub fn finish(&self, end: End) {
        let mut p = self.progress.lock().unwrap();
        p.running = false;
        p.end = Some(end);
    }
    fn note(&self, s: &str) {
        let mut p = self.progress.lock().unwrap();
        if !p.note.is_empty() {
            p.note.push(' ');
        }
        p.note.push_str(s);
    }
}

fn failed(s: impl Into<String>) -> End {
    End::Failed(s.into())
}

fn turned() -> End {
    failed("Stopped: the VFO was turned.")
}

/// What `IF;` tells of the radio
struct Now {
    offset_on: bool,
    split: bool,
    tx: bool,
}

struct Radio<'a, P: Read + Write + ?Sized> {
    p: &'a mut P,
    keyed: bool,
    yaesu: bool,
    buf: String,
    log: &'a mut dyn FnMut(&str, &str),
}

impl<P: Read + Write + ?Sized> Radio<'_, P> {
    fn send(&mut self, cmd: &str) -> bool {
        (self.log)("->", cmd);
        self.p.write_all(cmd.as_bytes()).is_ok()
    }

    /// The next whole answer, without its ';'
    fn next(&mut self, until: Instant) -> Option<String> {
        loop {
            if let Some(i) = self.buf.find(';') {
                let a: String = self.buf.drain(..=i).collect();
                (self.log)("<-", &a);
                return Some(a[..a.len() - 1].to_string());
            }
            if Instant::now() >= until {
                return None;
            }
            let mut b = [0u8; 256];
            match self.p.read(&mut b) {
                Ok(n) if n > 0 => self.buf.extend(b[..n].iter().map(|&c| if c.is_ascii() { c as char } else { '?' })),
                _ => std::thread::sleep(Duration::from_millis(2)),
            }
        }
    }

    /// Throw away what is still coming in
    fn quiet(&mut self, ms: u64) {
        let until = Instant::now() + Duration::from_millis(ms);
        while self.next(until).is_some() {}
        self.buf.clear();
    }

    fn ask(&mut self, cmd: &str, starts: &str, len: usize) -> Option<String> {
        if !self.send(cmd) {
            return None;
        }
        let until = Instant::now() + Duration::from_millis(300);
        while let Some(a) = self.next(until) {
            if a == "?" {
                return None;
            }
            if a.starts_with(starts) && a.len() >= len {
                return Some(a);
            }
        }
        None
    }

    fn vfo(&mut self) -> Option<i64> {
        self.ask("FA;", "FA", 13)?[2..].parse().ok()
    }

    fn tx(&mut self) -> Option<bool> {
        Some(self.ask("TQ;", "TQ", 3)?.as_bytes()[2] == b'1')
    }

    fn now(&mut self) -> Option<Now> {
        let a = self.ask("IF;", "IF", 34)?;
        let c = a.as_bytes();
        if self.yaesu {
            let tx = self.tx()?;
            // Listening on VFO B, or transmitting on the other one
            let b = self.ask("FR;", "FR", 3)?.ends_with('1') || self.ask("FT;", "FT", 3)?.ends_with('1');
            return Some(Now { offset_on: c[23] == b'1' || c[24] == b'1', tx, split: b });
        }
        // IF [f 11] [5 spaces] [offset 5] r x [space] 00 t m v s ...
        Some(Now { offset_on: c[23] == b'1' || c[24] == b'1', tx: c[28] == b'1', split: c[31] == b'1' })
    }

    /// Put VFO A on `f` and see that it is there
    fn go(&mut self, f: i64) -> Result<(), End> {
        if !self.send(&format!("FA{f:011};")) {
            return Err(failed("The connection to the radio was lost."));
        }
        let until = Instant::now() + Duration::from_millis(500);
        let mut at = None;
        while Instant::now() < until {
            let was = at;
            at = self.vfo().or(at);
            if at.is_some_and(|a| (a - f).abs() < 10) {
                return Ok(());
            }
            // Out of the band, or going elsewhere: no waiting
            let elsewhere = was.is_some() && at != was;
            if at.is_some_and(|a| crate::rigctl::band_of_hz(a) != crate::rigctl::band_of_hz(f)) || elsewhere {
                if self.keyed {
                    return Err(turned());
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Err(failed(match at {
            Some(a) => format!("The radio did not go to {:.2} kHz: it is on {:.2}.", f as f64 / 1e3, a as f64 / 1e3),
            None => "The radio does not tell its frequency.".to_string(),
        }))
    }

    /// Send `set` until the answer to `ask` is `want`
    fn until(&mut self, set: &str, ask: &str, want: &str) -> bool {
        let name = ask.trim_end_matches(';');
        for _ in 0..12 {
            if !set.is_empty() {
                self.send(set);
                std::thread::sleep(Duration::from_millis(80));
            }
            if self.ask(ask, if name.len() == 2 { name } else { &want[..2] }, want.len()).as_deref() == Some(want) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        false
    }

    /// TUNE on, and wait until it is. `settle`: for the carrier to come up
    fn key(&mut self, tune: u8, settle: u64, stop: &mut dyn FnMut() -> bool) -> Result<(), End> {
        self.keyed = true;
        self.send(&format!("SWH{tune};"));
        let start = Instant::now();
        // (a Yaesu first has the mode and power to confirm)
        let most = Duration::from_millis(if self.yaesu { 4000 } else { 1500 });
        while self.tx() != Some(true) {
            if stop() {
                return Err(End::Cancelled);
            }
            if start.elapsed() > most {
                return Err(failed("The radio did not go into TUNE."));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        // (asking meanwhile, as yaesu.rs takes its steps when it is read)
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_millis(settle) {
            if stop() {
                return Err(End::Cancelled);
            }
            let _ = self.tx();
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }

    /// Back to receive, and see that it is so
    fn unkey(&mut self) -> bool {
        // A K3 may take more than a second to leave TUNE (seen on Larry's): RX goes at once
        // and again now and then, and the answer is waited for
        let t0 = Instant::now();
        let mut sent: Option<Instant> = None;
        while t0.elapsed() < Duration::from_secs(6) {
            if sent.is_none_or(|t| t.elapsed() > Duration::from_millis(1000)) {
                self.send("RX;");
                sent = Some(Instant::now());
            }
            std::thread::sleep(Duration::from_millis(60));
            // (twice, as an answer may be a late one)
            if self.tx() == Some(false) && self.tx() == Some(false) {
                self.keyed = false;
                // (TUNE in yaesu.rs puts back what it changed: not to be crossed)
                let t0 = Instant::now();
                while self.yaesu && t0.elapsed() < Duration::from_secs(4) && self.ask("XT;", "XT", 3).as_deref() != Some("XT0") {
                    // (yaesu.rs answers XT itself; this one has the radio's answers read)
                    let _ = self.tx();
                    std::thread::sleep(Duration::from_millis(20));
                }
                return true;
            }
        }
        false
    }

    /// The SWR on `f`, once two readings after another agree. With each one the radio has to
    /// be on `f` still, or it ends at once.
    fn swr(&mut self, f: i64) -> Result<Option<f32>, End> {
        let mut last: Option<f32> = None;
        for _ in 0..8 {
            // (209 is what a K3 gives when it has no reading)
            let v = self.ask("SW;", "SW", 5).and_then(|a| a[2..5].parse::<u32>().ok()).filter(|&v| v != 209 && v >= 10);
            match self.vfo() {
                Some(a) if (a - f).abs() < 10 => {}
                Some(_) => return Err(turned()),
                None => return Err(failed("Stopped: the radio did not answer.")),
            }
            if let Some(v) = v.map(|v| v as f32 / 10.0) {
                if last.is_some_and(|l| (l - v).abs() <= 0.11_f32.max(v * 0.03)) {
                    return Ok(Some(v));
                }
                last = Some(v);
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        Ok(last)
    }
}

/// Do the sweep. `stop`: asked between the steps, true ends it. `log`: each line sent or got.
pub fn run<P: Read + Write + ?Sized>(
    port: &mut P,
    plan: &Plan,
    live: &Live,
    stop: &mut dyn FnMut() -> bool,
    log: &mut dyn FnMut(&str, &str),
) {
    let mut stop = || live.cancel.load(Ordering::SeqCst) || stop();
    let mut log = |way: &str, s: &str| {
        live.beat();
        log(way, s)
    };
    // Whatever goes wrong in here, the radio is unkeyed and the window told
    let end = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut r = Radio { p: &mut *port, keyed: false, yaesu: plan.yaesu, buf: String::new(), log: &mut log };
        whole(&mut r, plan, live, &mut stop)
    }));
    let end = end.unwrap_or_else(|_| {
        for _ in 0..3 {
            let _ = port.write_all(b"RX;");
            std::thread::sleep(Duration::from_millis(100));
        }
        failed("Stopped by a fault in the program (see crash.log). Check the radio's mode, frequency and power.")
    });
    live.finish(end);
}

/// Each sweep's talk with the radio, in analyzer.log beside the settings: the last one and the
/// one before it (analyzer-before.log). Written as it goes, so a hang leaves its last line.
pub struct Trace {
    file: Option<std::fs::File>,
    t0: Instant,
}

impl Trace {
    pub fn new(path: &std::path::Path, before: &std::path::Path, plan: &Plan) -> Trace {
        let _ = std::fs::rename(path, before);
        let mut t = Trace { file: std::fs::File::create(path).ok(), t0: Instant::now() };
        let ends = plan.points.first().zip(plan.points.last());
        t.line("", &format!("{} {:?} {} steps, {} W, yaesu {}, kx3 {}", env!("CARGO_PKG_VERSION"), ends, plan.points.len(), plan.watts, plan.yaesu, plan.kx3));
        t
    }
    pub fn line(&mut self, way: &str, s: &str) {
        if let Some(f) = &mut self.file {
            let _ = writeln!(f, "{:8.3} {} {}", self.t0.elapsed().as_secs_f32(), way, s);
        }
    }
}

fn whole<P: Read + Write + ?Sized>(r: &mut Radio<P>, plan: &Plan, live: &Live, stop: &mut dyn FnMut() -> bool) -> End {
    let Some((lo, hi)) = limits(plan.band) else { return failed("This band cannot be swept.") };
    if plan.points.is_empty() || plan.points.iter().any(|f| !(lo..=hi).contains(f)) {
        return failed("Part of this sweep is outside the band.");
    }
    if !(plan.watts > 0.0 && plan.watts <= MOST_WATTS) {
        return failed("The power is out of range.");
    }
    // What was on its way before the sweep
    r.quiet(120);
    let Some(now) = r.now() else { return failed("The radio does not answer.") };
    if now.tx {
        return failed("The radio is transmitting.");
    }
    if now.split {
        return failed(if plan.yaesu { "Turn SPLIT off, and listen on VFO A." } else { "Turn SPLIT off first." });
    }
    if now.offset_on {
        return failed(if plan.yaesu { "Turn the clarifier off first." } else { "Turn RIT and XIT off first." });
    }
    // (a Yaesu's own letter for its mode, as some have no K3 mode)
    let mode_q = if plan.yaesu { "XM;" } else { "MD;" };
    let (Some(vfo), Some(mode), Some(power)) =
        (r.vfo(), r.ask(mode_q, &mode_q[..2], 3), r.ask("K22;PC;K20;", "PC", 5))
    else {
        return failed("The radio does not answer.");
    };
    if !(lo - MARGIN..=hi + MARGIN).contains(&vfo) {
        return failed("Go to the band to sweep first.");
    }
    if !plan.kx3 && !plan.yaesu {
        // CONFIG:TUN PWR: 000 = NOR (as set), otherwise tenths of a watt. Only read.
        r.send("MN058;");
        std::thread::sleep(Duration::from_millis(40));
        let v = r.ask("MP;", "MP", 5).and_then(|a| a[2..5].parse::<u32>().ok());
        r.send("MN255;");
        match v {
            Some(0) => {}
            Some(v) => {
                let w = v as f32 / 10.0;
                if (w - plan.watts).abs() > 0.05 && plan.fixed_ok != Some(w) {
                    return End::FixedPower(w);
                }
            }
            None => live.note("The K3 did not tell its TUN PWR setting: watch the power it shows."),
        }
    }

    // From here on things are changed, and put back whatever happens
    let tuner = plan.yaesu && plan.no_tuner && r.ask("XA;", "XA", 3).as_deref() == Some("XA1");
    if tuner && !r.until("XA0;", "XA;", "XA0") {
        r.send("XA1;");
        return failed("The radio's own tuner did not go off.");
    }
    let mut end = sweep(r, plan, live, stop);
    if plan.yaesu {
        r.send("RX;XH0;");
    }
    let silent = r.unkey();
    if silent && end == End::Done {
        if let Some(call) = &plan.call {
            if !identify(r, call, stop) {
                live.note("Your call was not sent.");
            }
        }
    }
    if !silent {
        return failed(if plan.yaesu {
            "The radio does not answer and may still be transmitting! If it is, tap MOX on it, or turn it off."
        } else {
            "The radio may still be transmitting! Tap XMIT on it, or turn it off."
        });
    }
    // Just after a transmission the radio may refuse a command, or take a while: each is sent
    // again until the radio says it is so. The mode first, as it may move the VFO.
    let md = r.until(&format!("{mode};"), mode_q, &mode);
    let mut back = false;
    for _ in 0..4 {
        back = back || r.go(vfo).is_ok();
    }
    // (tenths only where they matter: a K3 keeps whole watts otherwise)
    let p = &power[2..];
    let set = match p.strip_suffix('0') {
        _ if p.len() == 3 => format!("PC{p};"),
        Some(t) if plan.kx3 || !t.ends_with('0') => format!("K22;PC{t}0;K20;"),
        Some(t) => format!("PC{:03};", t.parse::<u32>().unwrap_or(50) / 10),
        None => format!("PC{};", &p[..3]),
    };
    let same = r.until(&set, "K22;PC;K20;", &power);
    let md = md && r.until("", mode_q, &mode);
    let atu = !tuner || r.until("XA1;", "XA;", "XA1");
    if plan.yaesu {
        r.send("XW10;");
    }
    let not: Vec<&str> = [(back, "frequency"), (md, "mode"), (same, "power"), (atu, "tuner")].iter().filter(|x| !x.0).map(|x| x.1).collect();
    if !not.is_empty() {
        live.note(&format!("Not put back as it was: {}. Set it at the radio.", not.join(", ")));
    }
    if end == End::Done && live.progress.lock().unwrap().swr.is_empty() {
        end = failed("The radio gave no SWR reading.");
    }
    end
}

fn sweep<P: Read + Write + ?Sized>(r: &mut Radio<P>, plan: &Plan, live: &Live, stop: &mut dyn FnMut() -> bool) -> End {
    let inner = |r: &mut Radio<P>, stop: &mut dyn FnMut() -> bool| -> Result<(), End> {
        // CW first: a change of mode may move the VFO
        let (set, ask, cw) = if plan.yaesu { ("XM3;", "XM;", "XM3") } else { ("MD3;", "MD;", "MD3") };
        if !r.until(set, ask, cw) {
            let is = r.ask(ask, &cw[..2], 3).unwrap_or("no answer".into());
            return Err(failed(format!("The radio did not go to CW ({is}).")));
        }
        if stop() {
            return Err(End::Cancelled);
        }
        let tenths = (plan.watts * 10.0).round() as u32;
        let cmd = if plan.kx3 { format!("K22;PC{tenths:03}0;K20;") } else { format!("PC{:03};", (tenths + 5) / 10) };
        let mut set = None;
        for _ in 0..8 {
            r.send(&cmd);
            std::thread::sleep(Duration::from_millis(100));
            set = r.ask("K22;PC;K20;", "PC", 5).and_then(|a| crate::power::parse(&a));
            if set.is_some_and(|w| w <= plan.watts + 0.55) {
                break;
            }
        }
        if !set.is_some_and(|w| w <= plan.watts + 0.55) {
            return Err(failed(format!("The radio did not take the power setting (it is on {}).", set.map_or("?".into(), |w| format!("{w} W")))));
        }
        r.go(plan.points[0])?;
        if stop() {
            return Err(End::Cancelled);
        }
        if plan.yaesu {
            r.send(&format!("XW{};", tenths / 10));
        }
        let start = Instant::now();
        // (on a Yaesu TUNE may first find that CW gives no carrier, and go on in RTTY)
        r.key(plan.tune, if plan.yaesu { 1600 } else { 300 }, stop)?;
        // Set when a radio turns out to stay where it is while it transmits
        let mut stepping = false;
        let mut was = plan.points[0];
        // A KX3 tells its power: a fixed TUNE power of its own shows here
        if plan.kx3 {
            let w = r.ask("PO;", "PO", 5).and_then(|a| a[2..5].parse::<u32>().ok()).map_or(0.0, |v| v as f32 / 10.0);
            if w > plan.watts * 1.3 + 1.0 {
                return Err(failed(format!("Stopped: TUNE gives {w:.0} W, not {} W. See TUN PWR in the KX3's menu.", plan.watts)));
            }
        }
        let mut missed = 0;
        for (i, &f) in plan.points.iter().enumerate() {
            if stop() {
                return Err(End::Cancelled);
            }
            // One by one takes longer, but the carrier is off in between: every other one will do
            if stepping && i % 2 == 1 {
                continue;
            }
            if start.elapsed() > if stepping { MOST * 2 } else { MOST } {
                return Err(failed("Stopped: the carrier was on for too long."));
            }
            if i > 0 {
                if !stepping {
                    if let Err(e) = r.go(f) {
                        // Still where it was: this radio does not move in transmit
                        if !plan.yaesu || i > 1 || r.vfo() != Some(was) {
                            return Err(e);
                        }
                        stepping = true;
                        r.send("XH1;");
                    }
                }
                if stepping {
                    if !r.unkey() {
                        return Err(failed("The radio did not go to receive."));
                    }
                    r.go(f)?;
                    r.key(plan.tune, 200, stop)?;
                }
                was = f;
                // The bridge and the radio's own averaging catch up
                std::thread::sleep(Duration::from_millis(120));
            }
            let swr = r.swr(f)?;
            // (ended by a switch at the radio)
            if r.tx() != Some(true) {
                return Err(failed("Stopped at the radio."));
            }
            match swr {
                Some(v) => {
                    missed = 0;
                    live.progress.lock().unwrap().swr.push((f, v));
                }
                None => {
                    missed += 1;
                    if missed > 3 {
                        return Err(failed("The radio gives no SWR reading."));
                    }
                }
            }
        }
        Ok(())
    };
    match inner(r, stop) {
        Ok(()) => End::Done,
        Err(e) => e,
    }
}

/// The call in CW, on the last frequency. True once it has been sent.
fn identify<P: Read + Write + ?Sized>(r: &mut Radio<P>, call: &str, stop: &mut dyn FnMut() -> bool) -> bool {
    r.send(&format!("KY DE {call};"));
    let t0 = Instant::now();
    let mut seen = false;
    while t0.elapsed() < Duration::from_secs(if seen { 20 } else if r.yaesu { 6 } else { 2 }) {
        if stop() {
            break;
        }
        match r.tx() {
            Some(true) => seen = true,
            // (between two letters the radio may drop to receive for a moment)
            Some(false) if seen => {
                std::thread::sleep(Duration::from_millis(500));
                if r.tx() == Some(false) && r.ask("KY;", "KY", 3).as_deref() != Some("KY1") {
                    return true;
                }
            }
            _ => {}
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    r.unkey();
    false
}

/// The lowest SWR of a sweep, and the part around it that stays at `most` or less
pub fn best(swr: &[(i64, f32)], most: f32) -> Option<((i64, f32), Option<(i64, i64)>)> {
    let i = (0..swr.len()).min_by(|&a, &b| swr[a].1.total_cmp(&swr[b].1))?;
    let good = |j: &usize| swr[*j].1 <= most;
    let part = good(&i).then(|| {
        let a = (0..=i).rev().take_while(good).last().unwrap_or(i);
        let b = (i..swr.len()).take_while(good).last().unwrap_or(i);
        (swr[a].0, swr[b].0)
    });
    Some((swr[i], part))
}

/// A place on the graph's SWR scale, 0 (1:1) to 1 (10:1): wide at the bottom, where it matters
pub fn height(swr: f32) -> f32 {
    swr.clamp(1.0, TOP_SWR).log10()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// A K3 with an antenna that is resonant on 14100
    struct Fake {
        fa: i64,
        md: u8,
        pc: String,
        tx: bool,
        tun: u32,
        split: bool,
        /// Refuses FA in transmit
        fixed: bool,
        /// Turned by hand to there at this point
        knob: Option<(i64, i64)>,
        k22: bool,
        out: VecDeque<u8>,
        /// Every frequency the carrier was on, and all that was sent
        aired: Vec<i64>,
        got: Vec<String>,
        sending: Option<Instant>,
        /// Takes no settings for so long after a transmission
        busy_ms: u64,
        /// Is still transmitting for so long after RX
        tail_ms: u64,
        tail: Option<Instant>,
        ended: Option<Instant>,
        /// Takes a mode only this long after it was first asked for
        slow_ms: u64,
        asked: Option<Instant>,
        /// Watts it says it gives, in tenths
        po: u32,
    }

    impl Default for Fake {
        fn default() -> Self {
            Fake {
                fa: 14_250_000, md: 2, pc: "0601".into(), tx: false, tun: 0, split: false, fixed: false, knob: None,
                k22: false, out: VecDeque::new(), aired: vec![], got: vec![], sending: None, busy_ms: 0, tail_ms: 0, tail: None, ended: None, slow_ms: 0, asked: None, po: 50,
            }
        }
    }

    impl Read for Fake {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            if self.out.is_empty() {
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            let n = b.len().min(self.out.len());
            for (x, y) in b.iter_mut().zip(self.out.drain(..n)) {
                *x = y;
            }
            Ok(n)
        }
    }

    impl Write for Fake {
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            for c in String::from_utf8_lossy(b).split_terminator(';') {
                self.got.push(c.to_string());
                if self.sending.is_some_and(|t| t.elapsed() > Duration::from_millis(300)) {
                    (self.sending, self.tx, self.ended) = (None, false, Some(Instant::now()));
                }
                if self.tail.is_some_and(|t| t.elapsed() > Duration::from_millis(self.tail_ms)) {
                    (self.tail, self.tx, self.ended) = (None, false, Some(Instant::now()));
                }
                let sets = c.len() > 2 && ["MD", "FA", "PC"].iter().any(|p| c.starts_with(p));
                if sets && self.ended.is_some_and(|t| t.elapsed() < Duration::from_millis(self.busy_ms)) {
                    self.out.extend(b"?;");
                    continue;
                }
                let mut say = |s: String| self.out.extend(format!("{s};").bytes());
                match c {
                    "FA" => {
                        if let Some((at, to)) = self.knob {
                            if self.tx && self.fa >= at {
                                self.fa = to;
                            }
                        }
                        say(format!("FA{:011}", self.fa))
                    }
                    "MD" => say(format!("MD{}", self.md)),
                    "TQ" => say(format!("TQ{}", self.tx as u8)),
                    "IF" => say(format!("IF{:011}     +000000 00{}{}0{}001 ", self.fa, self.tx as u8, self.md, self.split as u8)),
                    "K22" => self.k22 = true,
                    "K20" => self.k22 = false,
                    "PC" => say(format!("PC{}", if self.k22 { &self.pc[..] } else { &self.pc[..3] })),
                    "PO" => say(format!("PO{:03}", self.po)),
                    "MD3" if self.asked.get_or_insert_with(Instant::now).elapsed() < Duration::from_millis(self.slow_ms) => say("?".into()),
                    "MP" => say(format!("MP{:03}", self.tun)),
                    "SW" => {
                        let off = (self.fa - 14_100_000).abs() as f32 / 1e5;
                        say(format!("SW{:03}", ((1.2 + off * 2.0) * 10.0) as u32))
                    }
                    "KY" => say("KY0".into()),
                    "SWH16" => self.tx = true,
                    "RX" if self.tx && self.tail_ms > 0 => self.tail = self.tail.or(Some(Instant::now())),
                    "RX" => (self.tx, self.ended) = (false, Some(Instant::now())),
                    c if c.starts_with("KY ") => (self.tx, self.sending) = (true, Some(Instant::now())),
                    c if c.starts_with("MD") => self.md = c[2..].parse().unwrap(),
                    c if c.starts_with("PC") => {
                        let whole = c.len() == 5;
                        let n: u32 = c[2..5].parse().unwrap();
                        self.pc = if whole && n < 12 { format!("{:03}0", n * 10) } else if whole { format!("{n:03}1") } else { c[2..].to_string() };
                    }
                    c if c.starts_with("FA") => {
                        if self.fixed && self.tx {
                            say("?".into());
                        } else {
                            self.fa = c[2..].parse().unwrap();
                        }
                    }
                    _ => {}
                }
                if self.tx {
                    self.aired.push(self.fa);
                }
            }
            Ok(b.len())
        }
    }

    fn plan(from: i64, to: i64) -> Plan {
        Plan { band: 5, points: points(5, from, to), watts: 5.0, kx3: false, yaesu: false, no_tuner: false, tune: 16, call: Some("WR9R".into()), fixed_ok: None }
    }

    fn go(k3: &mut Fake, plan: &Plan, live: &Live, stop: &mut dyn FnMut() -> bool) -> End {
        live.progress.lock().unwrap().running = true;
        run(k3, plan, live, stop, &mut |_, _| {});
        assert!(!k3.tx, "left transmitting");
        let p = live.get();
        assert!(!p.running);
        p.end.unwrap()
    }

    /// Frequency, mode and power as they were
    fn put_back(k3: &Fake) {
        assert_eq!((k3.fa, k3.md, &k3.pc[..]), (14_250_000, 2, "0601"));
    }

    #[test]
    fn a_sweep_stays_in_the_band() {
        for band in 0..=16 {
            let Some((lo, hi)) = limits(band) else {
                assert!(matches!(band, 2 | 11..=16));
                assert!(points(band, 0, 200_000_000).is_empty());
                continue;
            };
            for (a, b) in [(0, 200_000_000), (lo - 9_000, lo + 9_000), (hi + 9_000, hi - 9_000), (lo, hi)] {
                let p = points(band, a, b);
                assert!(p.len() > 10 && p.len() <= 41);
                for f in &p {
                    assert!((lo..=hi).contains(f) && f % 10 == 0);
                    assert_eq!(crate::rigctl::band_of_hz(*f), Some(band));
                }
                assert!(p.windows(2).all(|w| w[1] > w[0]));
            }
            assert!(points(band, lo - 20_000, lo - 1_000).is_empty());
        }
        assert_eq!(points(5, 14_022_500, 14_027_500).len(), 41);
    }

    #[test]
    fn sweeps_and_puts_everything_back() {
        let (mut k3, live) = (Fake::default(), Live::default());
        let p = plan(13_900_000, 14_400_000);
        assert_eq!(go(&mut k3, &p, &live, &mut || false), End::Done);
        put_back(&k3);
        let got = live.get();
        assert!(got.note.is_empty(), "{}", got.note);
        assert_eq!(got.swr.iter().map(|s| s.0).collect::<Vec<_>>(), p.points);
        let ((f, v), part) = best(&got.swr, 2.0).unwrap();
        assert!((f - 14_100_000).abs() < 9_000 && v < 1.4);
        let (a, b) = part.unwrap();
        assert!((14_050_000..14_075_000).contains(&a) && (14_125_000..14_150_000).contains(&b));
        // On the air only within the band, in CW, at 5 W, with the call at the end
        assert!(k3.aired.iter().all(|&f| (14_000_500..=14_349_500).contains(&f)));
        let key = k3.got.iter().position(|c| c == "SWH16").unwrap();
        assert!(k3.got[..key].contains(&"MD3".into()) && k3.got[..key].contains(&"PC005".into()));
        assert!(k3.got.contains(&"KY DE WR9R".into()));
        assert!(!k3.got.iter().any(|c| c.starts_with("MP0")), "TUN PWR must not be set");
    }

    #[test]
    fn puts_back_also_when_the_radio_is_busy_at_first() {
        let call = || Some("WR9R".to_string());
        for (tail_ms, busy_ms, call) in [(0, 900, call()), (2500, 0, None), (2500, 900, call())] {
            let (mut k3, live) = (Fake { busy_ms, tail_ms, ..Default::default() }, Live::default());
            let p = Plan { points: points(5, 14_100_000, 14_100_300), call, ..plan(0, 0) };
            assert_eq!(go(&mut k3, &p, &live, &mut || false), End::Done);
            put_back(&k3);
            assert_eq!(live.get().note, "");
        }
    }

    #[test]
    fn a_kx3_may_take_its_time() {
        let p = Plan { kx3: true, points: points(5, 14_100_000, 14_100_300), call: None, ..plan(0, 0) };
        let new = || Fake { slow_ms: 700, tail_ms: 300, busy_ms: 300, pc: "0105".into(), ..Default::default() };
        let mut k = Fake { pc: "0100".into(), ..new() };
        assert_eq!(go(&mut k, &p, &Live::default(), &mut || false), End::Done);
        assert_eq!((k.fa, k.md, &k.pc[..]), (14_250_000, 2, "0100"));
        assert!(!k.got.iter().any(|c| c.starts_with("MN")));
        // Its TUNE power is fixed at 10 W
        let mut k = Fake { pc: "0100".into(), po: 100, ..new() };
        assert!(matches!(go(&mut k, &p, &Live::default(), &mut || false), End::Failed(s) if s.contains("TUN PWR")));
        assert_eq!((k.fa, k.md, &k.pc[..]), (14_250_000, 2, "0100"));
        // It never takes CW: nothing goes out
        let mut k = Fake { slow_ms: 60_000, ..new() };
        assert!(matches!(go(&mut k, &p, &Live::default(), &mut || false), End::Failed(s) if s.contains("CW")));
        assert!(k.aired.is_empty());
    }

    #[test]
    fn cancel_and_trouble_unkey() {
        // Cancel half way
        let (mut k3, live) = (Fake::default(), Live::default());
        let seen = live.clone();
        assert_eq!(go(&mut k3, &plan(14_000_000, 14_350_000), &live, &mut || seen.get().swr.len() > 9), End::Cancelled);
        put_back(&k3);
        assert!(!k3.got.iter().any(|c| c.starts_with("KY ")));
        // Someone turns the knob out of the band
        let mut k3 = Fake { knob: Some((14_100_000, 14_360_000)), ..Default::default() };
        assert!(matches!(go(&mut k3, &plan(14_000_000, 14_350_000), &Live::default(), &mut || false), End::Failed(s) if s.contains("VFO")));
        assert!(k3.aired.iter().filter(|&&f| f > 14_350_000).count() <= 1); // the look: next is RX
        // The radio will not move in transmit
        let mut k3 = Fake { fixed: true, ..Default::default() };
        assert!(matches!(go(&mut k3, &plan(14_000_000, 14_350_000), &Live::default(), &mut || false), End::Failed(s) if s.contains("did not go")));
        put_back(&k3);
    }

    #[test]
    fn nothing_is_sent_when_it_should_not_be() {
        let quiet = |mut k3: Fake, p: &Plan| {
            let end = go(&mut k3, p, &Live::default(), &mut || false);
            assert!(k3.aired.is_empty() && !k3.got.iter().any(|c| c.starts_with("SWH") || c.starts_with("KY ")));
            end
        };
        let p = plan(14_000_000, 14_350_000);
        assert!(matches!(quiet(Fake { split: true, ..Default::default() }, &p), End::Failed(s) if s.contains("SPLIT")));
        assert!(matches!(quiet(Fake { fa: 7_030_000, ..Default::default() }, &p), End::Failed(_)));
        let out = Plan { points: vec![14_100_000, 14_351_000], ..p.clone() };
        assert!(matches!(quiet(Fake::default(), &out), End::Failed(s) if s.contains("outside")));
        assert!(matches!(quiet(Fake::default(), &Plan { watts: 60.0, ..p.clone() }), End::Failed(_)));
        assert_eq!(quiet(Fake { tun: 150, ..Default::default() }, &p), End::FixedPower(15.0));
        // Told to go on with it
        let ok = Plan { fixed_ok: Some(15.0), points: points(5, 14_100_000, 14_100_200), ..p };
        assert_eq!(go(&mut Fake { tun: 150, ..Default::default() }, &ok, &Live::default(), &mut || false), End::Done);
    }

    /// An FT-710 or FT-891 behind yaesu.rs
    struct Yaesu {
        fa: i64,
        md: char,
        pc: u32,
        tx: bool,
        tuner: bool,
        /// Changes frequency also while it transmits
        moves: bool,
        /// Makes a carrier in CW
        cw: bool,
        clar: bool,
        playing: Option<Instant>,
        memory: String,
        out: VecDeque<u8>,
        /// Frequency, mode, watts, tuner each time it was looked at on the air
        aired: Vec<(i64, char, u32, bool)>,
        keyed: usize,
        got: String,
    }

    impl Yaesu {
        fn new() -> Self {
            Yaesu {
                fa: 14_250_000, md: 'C', pc: 60, tx: false, tuner: true, moves: true, cw: true, clar: false, playing: None,
                memory: "TEST".into(), out: VecDeque::new(), aired: vec![], keyed: 0, got: String::new(),
            }
        }
    }

    impl Read for Yaesu {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            if self.out.is_empty() {
                std::thread::sleep(Duration::from_millis(1));
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            let n = b.len().min(self.out.len());
            for (x, y) in b.iter_mut().zip(self.out.drain(..n)) {
                *x = y;
            }
            Ok(n)
        }
    }

    impl Write for Yaesu {
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            for c in String::from_utf8_lossy(b).split_terminator(';') {
                self.got.push_str(c);
                self.got.push(';');
                if self.playing.is_some_and(|t| t.elapsed() > Duration::from_millis(900)) {
                    self.playing = None;
                }
                let tx = self.tx || self.playing.is_some();
                let mut say = |s: String| self.out.extend(format!("{s};").bytes());
                match c {
                    "FA" => say(format!("FA{:09}", self.fa)),
                    "MD0" => say(format!("MD0{}", self.md)),
                    "PC" => say(format!("PC{:03}", self.pc)),
                    "TX" => say(format!("TX{}", tx as u8)),
                    "ST" => say("ST0".into()),
                    "VS" => say("VS0".into()),
                    "AC" => say(format!("AC00{}", self.tuner as u8)),
                    "IF" => say(format!("IF001{:09}+0000{}0{}00000", self.fa, self.clar as u8, self.md)),
                    "RM5" => say(format!("RM5{}000", if self.tx && (self.cw || self.md == '6') { "044" } else { "000" })),
                    "RM6" => say(format!("RM6{:03}000", 20 + ((self.fa - 14_100_000).abs() / 2_500).min(200))),
                    "BI" => say("BI1".into()),
                    "KM5" => say(format!("KM5{}", self.memory)),
                    "KY05" => (self.playing, self.memory) = (Some(Instant::now()), self.memory.clone()),
                    "TX1" => (self.tx, self.keyed) = (true, self.keyed + 1),
                    "TX0" => self.tx = false,
                    "AC002" => panic!("must not start the tuner"),
                    // Settings are refused in transmit
                    c if c.starts_with("FA") && (!tx || self.moves) => self.fa = c[2..].parse().unwrap(),
                    _ if tx => {}
                    c if c.starts_with("AC00") => self.tuner = c.ends_with('1'),
                    c if c.starts_with("MD0") => self.md = c.chars().nth(3).unwrap(),
                    c if c.starts_with("PC") => self.pc = c[2..].parse().unwrap(),
                    c if c.starts_with("KM5") => self.memory = c[3..].trim_end_matches('}').to_string(),
                    _ => {}
                }
                if self.tx {
                    self.aired.push((self.fa, self.md, self.pc, self.tuner));
                }
            }
            Ok(b.len())
        }
    }

    #[test]
    fn a_yaesu_moving_in_transmit_or_not() {
        let me = || Some("WR9R".to_string());
        for (moves, cw, call) in [(true, true, me()), (false, true, me()), (true, false, me()), (false, false, None)] {
            let mut link = crate::yaesu::YaesuLink::new(Yaesu { moves, cw, ..Yaesu::new() }, crate::yaesu::Model::Ft710);
            let live = Live::default();
            let p = Plan { yaesu: true, no_tuner: true, points: points(5, 14_000_000, 14_350_000).into_iter().step_by(4).collect(), call, ..plan(0, 0) };
            let mut lines = Vec::new();
            let t0 = Instant::now();
            run(&mut link, &p, &live, &mut || false, &mut |w, s| lines.push(format!("{w}{s}")));
            let y = link.radio();
            let got = live.get();
            assert_eq!(got.end, Some(End::Done), "{moves} {cw} {:?}", &lines[lines.len().saturating_sub(12)..]);
            assert_eq!(got.note, "", "moves {moves} cw {cw} {}", &y.got[y.got.len() - 700..]);
            assert!(!y.tx && (y.fa, y.md, y.pc, y.tuner) == (14_250_000, 'C', 60, true), "{} {} {} {}", y.fa, y.md, y.pc, y.tuner);
            assert_eq!(got.swr.len(), if moves { p.points.len() } else { p.points.len().div_ceil(2) + 1 });
            assert_eq!(y.keyed, if !moves { got.swr.len() } else { 1 } + usize::from(!cw));
            assert!(t0.elapsed() < Duration::from_secs(20), "{:?}", t0.elapsed());
            assert!((best(&got.swr, 2.0).unwrap().0 .0 - 14_100_000).abs() < 40_000);
            assert!(y.aired.iter().all(|a| (14_000_500..=14_349_500).contains(&a.0) && matches!(a.1, '3' | '6') && a.2 == 5 && !a.3));
            assert_eq!(y.got.contains("DE WR9R"), p.call.is_some());
        }
        // The clarifier would put the carrier elsewhere
        let mut link = crate::yaesu::YaesuLink::new(Yaesu { clar: true, ..Yaesu::new() }, crate::yaesu::Model::Ft891);
        let (live, p) = (Live::default(), Plan { yaesu: true, ..plan(14_000_000, 14_350_000) });
        run(&mut link, &p, &live, &mut || false, &mut |_, _| {});
        assert!(matches!(live.get().end, Some(End::Failed(s)) if s.contains("clarifier")));
        assert_eq!(link.radio().keyed, 0);
    }

    #[test]
    fn a_fault_unkeys_and_is_told() {
        // (the question whether to stop fails, half way)
        let (mut k3, live) = (Fake::default(), Live::default());
        live.begin();
        let seen = live.clone();
        run(&mut k3, &plan(14_000_000, 14_350_000), &live, &mut || if seen.get().swr.len() > 5 { panic!("on purpose") } else { false }, &mut |_, _| {});
        assert!(!k3.tx && !live.is_running() && !live.is_stuck());
        assert!(matches!(live.get().end, Some(End::Failed(s)) if s.contains("fault")));
        // A CAT thread that says nothing any more
        live.begin();
        assert!(!live.is_stuck());
        *live.beat.lock().unwrap() = Instant::now().checked_sub(STUCK + Duration::from_secs(1));
        assert!(live.is_stuck());
    }

    #[test]
    fn the_scale() {
        assert!(height(1.0) == 0.0 && height(10.0) == 1.0 && height(99.9) == 1.0);
        assert!((height(2.0) - 0.30).abs() < 0.01);
        assert_eq!(best(&[], 2.0), None);
        assert_eq!(best(&[(1, 4.0), (2, 3.0)], 2.0), Some(((2, 3.0), None)));
    }
}
