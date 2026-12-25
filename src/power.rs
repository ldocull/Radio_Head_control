//! RF power: what the radio says it is set to, setting it, and the most drive an amplifier
//! may get.
//!
//! The K3 keeps a power for each band, the KX3 and the Yaesus one for all bands. Either way
//! the program shows only what the radio reports and asks again after a change and after a
//! band change. The one thing kept here is what the power was before it was lowered for the
//! KPA500, to put it back ([`Kept`]).
//!
//! The K3 is set and read in whole watts (`PCnnn`), the Yaesus too. The KX3's low powers
//! need tenths, so it is asked in its K22 form for a moment (`PCnnn0` = nnn tenths of a
//! watt), then put back to K20.
//!
//! With an amplifier in use the shack PC holds every power command to the amplifier's
//! limit, whoever sent it: this program, Hamlib or the laptop. [`Watch`] lowers a power
//! that is already higher, and puts the KPA500 in standby when the radio's own knob takes
//! it above.

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use crate::config::Radio;

/// No limit
const NONE: u32 = u32::MAX;
/// The most drive any command may set, tenths of a watt
static CAP: AtomicU32 = AtomicU32::new(NONE);
/// After lowering the power, the radio has this long to report it before it counts as
/// raised again
const READ_BACK: Duration = Duration::from_secs(3);
/// After a band change the radio's power for that band may still be on its way: until
/// then a power above the limit is lowered, not taken as the knob turned up
const BAND_GRACE: Duration = Duration::from_secs(4);

/// The limit the shack's CAT loop holds every power command to
pub fn set_cap(watts: Option<f32>) {
    let t = watts.map_or(NONE, |w| (w.max(0.0) * 10.0).round() as u32);
    CAP.store(t, Ordering::Relaxed);
}

pub fn cap() -> Option<f32> {
    let t = CAP.load(Ordering::Relaxed);
    (t != NONE).then_some(t as f32 / 10.0)
}

/// What the radio can be set to
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Range {
    pub min: f32,
    pub max: f32,
}

/// `vhf`: the band is 2 m or above (the KX3's 2 m module gives 3 W)
pub fn range(radio: Radio, vhf: bool) -> Range {
    match radio {
        Radio::K3 => Range { min: 0.0, max: 110.0 },
        Radio::KX3 => Range { min: 0.1, max: if vhf { 3.0 } else { 15.0 } },
        Radio::FT710 | Radio::FT891 => Range { min: 5.0, max: 100.0 },
    }
}

/// One step of the mouse wheel or the - / + buttons, at this power
pub fn step(radio: Radio, watts: f32) -> f32 {
    match radio {
        Radio::KX3 if watts < 5.0 => 0.1,
        Radio::KX3 => 0.5,
        _ => 1.0,
    }
}

/// The nearest power the radio can be set to
pub fn snap(radio: Radio, watts: f32, vhf: bool) -> f32 {
    let r = range(radio, vhf);
    let w = watts.clamp(r.min, r.max);
    match radio {
        Radio::KX3 => (w * 10.0).round() / 10.0,
        _ => w.round(),
    }
}

/// How the power is shown: tenths only where the radio has them
pub fn text(watts: f32) -> String {
    if watts < 10.0 && (watts * 10.0).round() % 10.0 != 0.0 {
        format!("{:.1} W", watts)
    } else {
        format!("{:.0} W", watts)
    }
}

/// The question (K3 commands; the Yaesu link turns it into its own). The CAT loop asks
/// every radio the KX3's way: a K3 answers in K22 form too, and a Yaesu link drops the
/// K22 / K20.
pub fn ask(radio: Radio) -> &'static str {
    match radio {
        Radio::FT710 | Radio::FT891 => "PC;",
        _ => "K22;PC;K20;",
    }
}

/// Set the power and read it back
pub fn set(radio: Radio, watts: f32, vhf: bool) -> String {
    let w = snap(radio, watts, vhf);
    match radio {
        Radio::KX3 => format!("K22;PC{:03}0;PC;K20;", (w * 10.0).round() as u32),
        _ => format!("PC{:03};PC;", w.round() as u32),
    }
}

/// An answer, without its ';': `PCnnn` (watts) or `PCnnnr` (r = 0: tenths, 1: watts)
pub fn parse(answer: &str) -> Option<f32> {
    let v = answer.strip_prefix("PC")?;
    if !v.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: f32 = v.get(..3)?.parse().ok()?;
    match v.len() {
        3 => Some(n),
        4 if v.ends_with('0') => Some(n / 10.0),
        4 if v.ends_with('1') => Some(n),
        _ => None,
    }
}

/// Commands on their way to the radio, with any power above `cap` lowered to it.
/// None: nothing to change.
pub fn hold(cmds: &str, cap: Option<f32>) -> Option<String> {
    let cap = cap?;
    let mut changed = false;
    let out: Vec<String> = cmds
        .split(';')
        .map(|c| {
            let Some(w) = parse(c).filter(|_| c.len() > 2) else { return c.to_string() };
            if w <= cap + 0.01 {
                return c.to_string();
            }
            changed = true;
            match c.len() - 2 {
                4 if c.ends_with('0') => format!("PC{:03}0", (cap * 10.0).floor() as u32),
                4 => format!("PC{:03}1", cap.floor() as u32),
                _ => format!("PC{:03}", cap.floor() as u32),
            }
        })
        .collect();
    changed.then(|| out.join(";"))
}

/// An amplifier that limits the drive
#[derive(Clone, PartialEq, Debug)]
pub struct Amp {
    pub name: &'static str,
    /// The most it may get
    pub most: f32,
    /// What a power above that is lowered to
    pub lower_to: f32,
    /// It can be put in standby (the KPA500); otherwise the power is lowered again
    pub standby: bool,
}

/// What [`Watch`] wants done
#[derive(Clone, PartialEq, Debug)]
pub enum Act {
    Set(f32),
    Standby,
}

/// Keeps the radio's power under an amplifier's limit
#[derive(Default)]
pub struct Watch {
    on: bool,
    band: Option<u8>,
    band_at: Option<Instant>,
    lowered: Option<Instant>,
    /// The last power under the limit, and its band: what a higher one goes back to
    good: Option<(Option<u8>, f32)>,
}

impl Watch {
    /// The amplifier is in operate now: a K3 then goes to its own power for that, which is
    /// lowered if need be, as after a band change
    pub fn in_operate(&mut self, now: Instant) {
        self.band_at = Some(now);
    }

    /// Every frame: the amplifier in use (None: none), the power the radio reports and its
    /// band
    pub fn step(&mut self, amp: Option<&Amp>, watts: Option<f32>, band: Option<u8>, now: Instant) -> Option<Act> {
        let Some(amp) = amp else {
            self.on = false;
            (self.lowered, self.good) = (None, None);
            return None;
        };
        if band != self.band {
            self.band = band;
            self.band_at = Some(now);
        }
        let fresh = !std::mem::replace(&mut self.on, true)
            || self.band_at.is_some_and(|t| now.duration_since(t) < BAND_GRACE);
        let w = watts?;
        if w <= amp.most + 0.01 {
            self.good = Some((band, w));
            self.lowered = None;
            return None;
        }
        if self.lowered.is_some_and(|t| now.duration_since(t) < READ_BACK) {
            return None; // lowered: waiting for the radio to say so
        }
        if fresh || !amp.standby {
            self.lowered = Some(now);
            let good = self.good.filter(|g| amp.standby && g.0 == band).map(|g| g.1);
            return Some(Act::Set(good.unwrap_or(amp.lower_to)));
        }
        Some(Act::Standby)
    }
}

/// The CAT loop holds TUNE back: the KPA500 is in operate and what TUNE would give is not known
static HOLD_TUNE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A TUNE was held back, and nobody has been told yet
static REFUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn tune_refused() {
    REFUSED.store(true, Ordering::Relaxed);
}

pub fn take_refused() -> bool {
    REFUSED.swap(false, Ordering::Relaxed)
}

pub fn hold_tune(on: bool) {
    HOLD_TUNE.store(on, Ordering::Relaxed);
}

pub fn tune_is_held() -> bool {
    HOLD_TUNE.load(Ordering::Relaxed)
}

/// Commands on their way to the radio, without an Elecraft's TUNE while it is held back.
/// None: nothing to change.
pub fn without_tune(cmds: &str, held: bool) -> Option<String> {
    (held && cmds.split(';').any(|c| c == "SWH16")).then(|| cmds.split_inclusive(';').filter(|c| *c != "SWH16;").collect())
}

/// The K3's (and KX3's) CONFIG:TUN PWR while the KPA500 is in operate.
///
/// A number there is what TUNE gives, whatever the power is set to (Elecraft suggests 25 W for
/// the KAT500): too much for the amplifier. So it is put to NOR (TUNE follows the power) while
/// the amplifier is in operate, and back afterwards; that way the radio's own TUNE button is
/// covered too. A number that is not above the power set is left.
///
/// The menu's value (measured on a K3): 0 = NOR, 100 = 10 W. Above 100 the scale is not known;
/// it is put back as it was read, and counts as above.
#[derive(Default)]
pub struct TunePower {
    /// What the user has there, while it is changed
    before: Option<u16>,
    /// What the radio last said
    now: Option<u16>,
    using: bool,
    asked: Option<Instant>,
    tries: u8,
}

impl TunePower {
    const ANSWERS: Duration = Duration::from_millis(1500);
    const TRIES: u8 = 4;
    const ASK: &'static str = "MN058;MP;MN255;";

    /// `before`: as it was when the program ended with the amplifier in operate
    pub fn new(before: Option<u16>) -> Self {
        Self { before, ..Default::default() }
    }

    pub fn before(&self) -> Option<u16> {
        self.before
    }

    /// TUNE cannot give more than the power that is set
    pub fn is_safe(&self, watts: Option<f32>) -> bool {
        self.now.is_some_and(|n| Self::fits(n, watts))
    }

    fn fits(n: u16, watts: Option<f32>) -> bool {
        n == 0 || (n <= 100 && watts.is_some_and(|w| n as f32 / 10.0 <= w + 0.01))
    }

    /// Every frame. `using`: the KPA500 is in operate or on its way. `bypassed`: it says that it
    /// is in standby or off. `answer`: what the radio said since the last question.
    /// Returns commands for the radio, only while it receives.
    pub fn step(&mut self, using: bool, bypassed: bool, receives: bool, watts: Option<f32>, answer: Option<u16>, now: Instant) -> Option<String> {
        if using != self.using {
            // Read it afresh: it may have been changed at the radio
            self.using = using;
            (self.now, self.asked, self.tries) = (None, None, 0);
        }
        if let Some(n) = answer.filter(|_| self.asked.is_some()) {
            self.now = Some(n);
            (self.asked, self.tries) = (None, 0);
            if self.before.is_some_and(|b| b == n || (using && n != 0)) {
                self.before = None; // (back as it was, or changed at the radio)
            }
        }
        let put = if using {
            match self.now {
                None => None,
                Some(n) if Self::fits(n, watts) => {
                    // A number of the user's that fits again: back to it
                    let b = self.before.filter(|b| Self::fits(*b, watts))?;
                    Some(b)
                }
                Some(n) => {
                    self.before = Some(n);
                    Some(0)
                }
            }
        } else {
            if !bypassed {
                return None;
            }
            Some(self.before?)
        };
        if !receives || self.tries >= Self::TRIES || self.asked.is_some_and(|t| now.duration_since(t) < Self::ANSWERS) {
            return None;
        }
        self.asked = Some(now);
        self.tries += 1;
        Some(put.map_or(Self::ASK.to_string(), |n| format!("MN058;MP{:03};MP;MN255;", n)))
    }
}

/// The highest reading, held for a moment and then slowly let down to the present one
pub struct PeakHold {
    peak: f32,
    held: Instant,
    last: Instant,
}

impl PeakHold {
    const HOLD: Duration = Duration::from_millis(1500);
    /// Watts per second on the way down
    const FALL: f32 = 150.0;

    pub fn new(now: Instant) -> Self {
        Self { peak: 0.0, held: now, last: now }
    }

    pub fn step(&mut self, watts: f32, now: Instant) -> f32 {
        let dt = now.saturating_duration_since(self.last).as_secs_f32();
        self.last = now;
        if watts >= self.peak {
            (self.peak, self.held) = (watts, now);
        } else if now.saturating_duration_since(self.held) > Self::HOLD {
            self.peak = (self.peak - Self::FALL * dt).max(watts);
        }
        self.peak
    }
}

/// The power for the log: what the radio is set to, or with the KPA500 in operate the most it
/// gave in the last transmission on this band (to the nearest 10 W: it is never twice the same).
#[derive(Default)]
pub struct LogPower {
    top: f32,
    /// Of the last transmission, and its band
    last: Option<(Option<u8>, f32)>,
    receives_since: Option<Instant>,
}

impl LogPower {
    /// The amplifier's reading comes a little after the radio's
    const ENDS: Duration = Duration::from_millis(600);

    /// Every frame. `amp`: the KPA500's output now, while it is in operate. None: leave the log
    /// as it is.
    pub fn step(&mut self, amp: Option<f32>, set: Option<f32>, tx: bool, band: Option<u8>, now: Instant) -> Option<String> {
        let Some(out) = amp else {
            *self = Self::default();
            let w = set.filter(|_| !tx)?;
            // (tenths matter only at a few watts)
            let t = if w < 10.0 { format!("{:.1}", w) } else { format!("{:.0}", w) };
            return Some(t.strip_suffix(".0").unwrap_or(&t).to_string());
        };
        self.top = self.top.max(out);
        if tx {
            self.receives_since = None;
            return None;
        }
        if now.saturating_duration_since(*self.receives_since.get_or_insert(now)) < Self::ENDS {
            return None;
        }
        if self.top >= 5.0 {
            self.last = Some((band, self.top));
        }
        self.top = 0.0;
        let w = self.last.filter(|l| l.0 == band)?.1;
        Some(format!("{:.0}", (w / 10.0).round() * 10.0))
    }
}

/// What [`Kept`] wants done
#[derive(Clone, PartialEq, Debug)]
pub enum Back {
    /// Read the power again
    Ask,
    Set(f32),
}

/// The power before it was lowered for the KPA500, put back when the amplifier has left
/// operate.
///
/// A K3 with PWR SET = PER-BAND and the AUX cable has two powers for each band, one for the
/// amplifier in operate and one for standby, and changes between them itself. It is lowered
/// before the amplifier goes to operate, so it is the standby one that was overwritten. Any
/// other radio has one power, that stays at the drive level. Either way it is put back only
/// if the radio does not come back to a power of its own.
#[derive(Default)]
pub struct Kept {
    /// By band: the power before
    before: Vec<(Option<u8>, f32)>,
    /// What it was lowered to
    to: f32,
    /// The last power in operate, and its band
    last: Option<(Option<u8>, f32)>,
    band: Option<u8>,
    since: Option<Instant>,
    asked: bool,
}

impl Kept {
    /// (the K3 takes up to a second to change between its two powers)
    const ASK: Duration = Duration::from_millis(1500);
    const DECIDE: Duration = Duration::from_millis(2500);

    /// As it was when the program ended (with the amplifier in operate)
    pub fn new(before: Vec<(Option<u8>, f32)>, to: f32) -> Self {
        Self { before, to, ..Default::default() }
    }

    pub fn before(&self) -> &[(Option<u8>, f32)] {
        &self.before
    }

    pub fn lowered(&mut self, band: Option<u8>, from: f32, to: f32) {
        if !self.before.iter().any(|b| b.0 == band) {
            self.before.push((band, from));
        }
        self.to = to;
    }

    /// Every frame. `using`: the amplifier is in operate or on its way there. `bypassed`: it
    /// says that it is in standby or off, and the radio receives.
    pub fn step(&mut self, using: bool, bypassed: bool, watts: Option<f32>, band: Option<u8>, now: Instant) -> Option<Back> {
        if using {
            self.last = watts.map(|w| (band, w)).or(self.last);
        }
        if using || !bypassed || band != self.band {
            self.band = band;
            (self.since, self.asked) = (None, false);
            return None;
        }
        let i = self.before.iter().position(|b| b.0 == band)?;
        let at = now.duration_since(*self.since.get_or_insert(now));
        if at < Self::ASK {
            return None;
        }
        if !std::mem::replace(&mut self.asked, true) {
            return Some(Back::Ask);
        }
        let w = watts.filter(|_| at >= Self::DECIDE)?;
        let was = self.before.swap_remove(i).1;
        let same = |x: f32| (x - w).abs() < 0.6;
        let ours = same(self.to) || self.last.is_some_and(|l| l.0 == band && same(l.1));
        (ours && was > w).then_some(Back::Set(was))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tune_follows_the_power_in_operate() {
        let t = Instant::now();
        let s = |n: u64| t + Duration::from_millis(n);
        let w8 = Some(8.0);
        // 25 W there: read, put to NOR, confirmed; in standby put back
        let mut p = TunePower::new(None);
        assert_eq!(p.step(false, true, true, w8, None, s(0)), None, "not in use: left alone");
        assert_eq!(p.step(true, false, false, w8, None, s(5)), None, "not while transmitting");
        assert_eq!(p.step(true, false, true, w8, None, s(10)).as_deref(), Some("MN058;MP;MN255;"));
        assert!(!p.is_safe(w8), "not known");
        assert_eq!(p.step(true, false, true, w8, Some(130), s(200)).as_deref(), Some("MN058;MP000;MP;MN255;"));
        assert!(!p.is_safe(w8) && p.before() == Some(130));
        assert_eq!(p.step(true, false, true, w8, Some(0), s(400)), None);
        assert!(p.is_safe(w8) && p.before() == Some(130));
        assert_eq!(p.step(false, false, true, w8, None, s(5000)), None, "not yet out of operate");
        assert_eq!(p.step(false, true, true, w8, None, s(6000)).as_deref(), Some("MN058;MP130;MP;MN255;"));
        assert_eq!(p.step(false, true, true, w8, Some(130), s(6200)), None);
        assert!(p.before().is_none());
        assert_eq!(p.step(false, true, true, w8, None, s(9000)), None);

        // NOR already: only read
        let mut p = TunePower::new(None);
        p.step(true, false, true, w8, None, s(0));
        assert_eq!(p.step(true, false, true, w8, Some(0), s(100)), None);
        assert!(p.is_safe(w8) && p.before().is_none());

        // 10 W fits a power of 20 W, and no longer one of 8 W
        let mut p = TunePower::new(None);
        p.step(true, false, true, Some(20.0), None, s(0));
        assert_eq!(p.step(true, false, true, Some(20.0), Some(100), s(100)), None);
        assert!(p.is_safe(Some(20.0)) && !p.is_safe(w8));
        assert_eq!(p.step(true, false, true, w8, None, s(200)).as_deref(), Some("MN058;MP000;MP;MN255;"));
        assert_eq!(p.step(true, false, true, w8, Some(0), s(300)), None);
        assert_eq!(p.step(true, false, true, Some(20.0), None, s(400)).as_deref(), Some("MN058;MP100;MP;MN255;"));
        assert_eq!(p.step(true, false, true, Some(20.0), Some(100), s(500)), None);

        // The radio does not answer: a few tries, and never safe
        let mut p = TunePower::new(None);
        let n = (0..200).filter(|i| p.step(true, false, true, w8, None, s(i * 100)).is_some()).count();
        assert!(n == 4 && !p.is_safe(w8));

        // Ended in operate last time: put back once it is in standby; in operate still kept
        let mut p = TunePower::new(Some(130));
        p.step(true, false, true, w8, None, s(0));
        assert_eq!(p.step(true, false, true, w8, Some(0), s(100)), None);
        assert_eq!(p.before(), Some(130));
        assert_eq!(p.step(false, true, true, w8, None, s(200)).as_deref(), Some("MN058;MP130;MP;MN255;"));
    }

    #[test]
    fn tune_is_held_back() {
        assert_eq!(without_tune("SWH16;", true).as_deref(), Some(""));
        assert_eq!(without_tune("FA;SWH16;BN;", true).as_deref(), Some("FA;BN;"));
        assert_eq!(without_tune("SWH16;", false), None);
        assert_eq!(without_tune("SWH13;RX;", true), None);
    }

    #[test]
    fn a_higher_power_goes_back_to_the_last_one() {
        let kpa = Amp { name: "KPA500", most: 24.0, lower_to: 24.0, standby: true };
        let t = Instant::now();
        let mut w = Watch::default();
        assert_eq!(w.step(Some(&kpa), Some(8.0), Some(4), t), None);
        assert_eq!(w.step(Some(&kpa), Some(50.0), Some(4), t + Duration::from_secs(1)), Some(Act::Set(8.0)));
        // Another band: nothing known there
        assert_eq!(w.step(Some(&kpa), Some(8.0), Some(4), t + Duration::from_secs(2)), None);
        assert_eq!(w.step(Some(&kpa), Some(50.0), Some(5), t + Duration::from_secs(3)), Some(Act::Set(24.0)));
    }

    #[test]
    fn a_peak_is_held_and_falls_slowly() {
        let t = Instant::now();
        let s = |n: u64| t + Duration::from_millis(n);
        let mut p = PeakHold::new(t);
        assert_eq!(p.step(450.0, s(0)), 450.0);
        assert_eq!(p.step(100.0, s(1400)), 450.0);
        assert_eq!(p.step(480.0, s(1500)), 480.0);
        p.step(0.0, s(3000));
        let a = p.step(0.0, s(4000));
        assert!((a - 330.0).abs() < 1.0, "{a}");
        assert_eq!(p.step(200.0, s(9000)), 200.0, "not under the present reading");
    }

    #[test]
    fn the_power_for_the_log() {
        let t = Instant::now();
        let s = |n: u64| t + Duration::from_millis(n);
        let mut p = LogPower::default();
        let set = |p: &mut LogPower, w: f32| p.step(None, Some(w), false, Some(5), t);
        assert_eq!(set(&mut p, 80.0).as_deref(), Some("80"));
        assert_eq!(set(&mut p, 5.0).as_deref(), Some("5"));
        assert_eq!(set(&mut p, 2.5).as_deref(), Some("2.5"));
        assert_eq!(p.step(None, Some(80.0), true, Some(5), t), None, "not while transmitting");
        // In operate: nothing before the first transmission, not the drive
        assert_eq!(p.step(Some(0.0), Some(17.0), false, Some(5), s(0)), None);
        assert_eq!(p.step(Some(0.0), Some(17.0), false, Some(5), s(900)), None);
        for (w, n) in [(300.0, 1000), (487.0, 1200), (120.0, 1400)] {
            assert_eq!(p.step(Some(w), Some(17.0), true, Some(5), s(n)), None);
        }
        assert_eq!(p.step(Some(480.0), Some(17.0), false, Some(5), s(1500)), None, "the reading lags");
        assert_eq!(p.step(Some(0.0), Some(17.0), false, Some(5), s(2200)).as_deref(), Some("490"));
        assert_eq!(p.step(Some(0.0), Some(17.0), false, Some(5), s(9000)).as_deref(), Some("490"));
        // Another band, not used yet; and out of operate
        assert_eq!(p.step(Some(0.0), Some(17.0), false, Some(9), s(9100)), None);
        assert_eq!(p.step(None, Some(80.0), false, Some(5), s(9200)).as_deref(), Some("80"));
    }

    #[test]
    fn the_power_comes_back() {
        let t = Instant::now();
        let s = |n: u64| t + Duration::from_millis(n);
        // `after`: what the radio reports once the amplifier is in standby
        let leave = |k: &mut Kept, after: f32| {
            assert_eq!(k.step(false, false, Some(22.0), Some(5), s(900)), None, "it has not said so");
            assert_eq!(k.step(false, true, Some(after), Some(5), s(1000)), None);
            assert_eq!(k.step(false, true, Some(after), Some(5), s(2600)), Some(Back::Ask));
            assert_eq!(k.step(false, true, Some(after), Some(5), s(2700)), None);
            let r = k.step(false, true, Some(after), Some(5), s(3600));
            assert_eq!(k.step(false, true, Some(after), Some(5), s(9000)), None, "once");
            r
        };
        let begin = || {
            let mut k = Kept::default();
            k.lowered(Some(5), 80.0, 24.0);
            assert_eq!(k.step(true, false, Some(24.0), Some(5), s(0)), None);
            assert_eq!(k.step(true, false, Some(22.0), Some(5), s(500)), None);
            k
        };
        // The K3's standby power is the 24 W that was written over it
        assert_eq!(leave(&mut begin(), 24.0), Some(Back::Set(80.0)));
        // One power only: still at the drive that was used last
        assert_eq!(leave(&mut begin(), 22.0), Some(Back::Set(80.0)));
        // The radio came back to a power of its own
        assert_eq!(leave(&mut begin(), 50.0), None);
        // Never lowered: nothing is done
        assert_eq!(Kept::default().step(false, true, Some(24.0), Some(5), s(9000)), None);

        // Left on another band: put back when its band comes again, not before
        let mut k = begin();
        assert_eq!(k.step(true, false, Some(20.0), Some(9), s(600)), None);
        for n in [1000, 3000, 4000] {
            assert_eq!(k.step(false, true, Some(100.0), Some(9), s(n)), None);
        }
        assert_eq!(k.step(false, true, Some(100.0), Some(5), s(4050)), None);
        assert_eq!(k.step(false, true, Some(24.0), Some(5), s(4100)), None);
        assert_eq!(k.step(false, true, Some(24.0), Some(5), s(5700)), Some(Back::Ask));
        // (in operate again before it was: still the first one)
        assert_eq!(k.step(true, false, Some(24.0), Some(5), s(5800)), None);
        k.lowered(Some(5), 30.0, 24.0);
        assert_eq!(k.step(false, true, Some(24.0), Some(5), s(5900)), None);
        assert_eq!(k.step(false, true, Some(24.0), Some(5), s(7500)), Some(Back::Ask));
        assert_eq!(k.step(false, true, Some(24.0), Some(5), s(8500)), Some(Back::Set(80.0)));
    }

    #[test]
    fn commands_and_answers() {
        assert_eq!(set(Radio::K3, 50.4, false), "PC050;PC;");
        assert_eq!(set(Radio::KX3, 2.5, false), "K22;PC0250;PC;K20;");
        assert_eq!(set(Radio::KX3, 14.97, false), "K22;PC1500;PC;K20;");
        assert_eq!(set(Radio::KX3, 9.0, true), "K22;PC0300;PC;K20;", "3 W on 2 m");
        assert_eq!(set(Radio::FT710, 2.0, false), "PC005;PC;", "5 W is the Yaesus' least");
        assert_eq!(parse("PC050"), Some(50.0));
        assert_eq!(parse("PC0250"), Some(2.5));
        assert_eq!(parse("PC0501"), Some(50.0));
        assert_eq!(parse("PC"), None);
        assert_eq!(parse("PC12"), None);
        assert_eq!(text(2.5), "2.5 W");
        assert_eq!(text(24.0), "24 W");
        assert_eq!(text(5.0), "5 W");
    }

    #[test]
    fn every_command_is_held_to_the_cap() {
        assert_eq!(hold("PC100;PC;", Some(24.0)).as_deref(), Some("PC024;PC;"));
        assert_eq!(hold("K22;PC0500;PC;K20;", Some(2.5)).as_deref(), Some("K22;PC0250;PC;K20;"));
        assert_eq!(hold("PC0501;", Some(24.0)).as_deref(), Some("PC0241;"));
        assert_eq!(hold("FA00014074000;PC050;", Some(24.0)).as_deref(), Some("FA00014074000;PC024;"));
        assert_eq!(hold("PC020;PC;", Some(24.0)), None, "under it");
        assert_eq!(hold("PC100;", None), None, "no amplifier");
        assert_eq!(hold("PC;FA;", Some(5.0)), None, "questions");
    }

    #[test]
    fn the_watch_lowers_then_stands_by() {
        let kpa = Amp { name: "KPA500", most: 24.0, lower_to: 24.0, standby: true };
        let t = Instant::now();
        let s = |n: u64| t + Duration::from_millis(n);
        let mut w = Watch::default();
        // Going into use with 100 W: lowered, and not again while the radio catches up
        assert_eq!(w.step(Some(&kpa), Some(100.0), Some(5), s(0)), Some(Act::Set(24.0)));
        assert_eq!(w.step(Some(&kpa), Some(100.0), Some(5), s(1000)), None);
        assert_eq!(w.step(Some(&kpa), Some(24.0), Some(5), s(2000)), None);
        // The knob turned up at the radio, long after: standby
        assert_eq!(w.step(Some(&kpa), Some(40.0), Some(5), s(9000)), Some(Act::Standby));
        // A band change brings that band's power: lowered, not standby
        assert_eq!(w.step(Some(&kpa), Some(24.0), Some(5), s(9500)), None);
        assert_eq!(w.step(Some(&kpa), Some(80.0), Some(6), s(10000)), Some(Act::Set(24.0)));
        // Just in operate, and the K3 comes with a higher power of its own for that
        w.in_operate(s(18000));
        assert_eq!(w.step(Some(&kpa), Some(24.0), Some(6), s(18100)), None);
        assert_eq!(w.step(Some(&kpa), Some(30.0), Some(6), s(19000)), Some(Act::Set(24.0)));
        // Not in use: nothing
        assert_eq!(w.step(None, Some(100.0), Some(6), s(20000)), None);
        // The GPA100 has no standby: it is lowered every time
        let gpa = Amp { name: "GPA100", most: 5.0, lower_to: 2.5, standby: false };
        let mut w = Watch::default();
        assert_eq!(w.step(Some(&gpa), None, Some(5), s(0)), None, "no reading yet");
        assert_eq!(w.step(Some(&gpa), Some(10.0), Some(5), s(100)), Some(Act::Set(2.5)));
        assert_eq!(w.step(Some(&gpa), Some(2.5), Some(5), s(1000)), None);
        assert_eq!(w.step(Some(&gpa), Some(8.0), Some(5), s(30000)), Some(Act::Set(2.5)));
    }
}
