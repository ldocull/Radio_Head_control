//! RF power: what the radio says it is set to, setting it, and the most drive an amplifier
//! may get.
//!
//! The K3 keeps a power for each band, the KX3 and the Yaesus one for all bands. Either way
//! the program shows only what the radio reports and asks again after a change and after a
//! band change, so nothing about power is kept on this PC.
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
}

impl Watch {
    /// Every frame: the amplifier in use (None: none), the power the radio reports and its
    /// band
    pub fn step(&mut self, amp: Option<&Amp>, watts: Option<f32>, band: Option<u8>, now: Instant) -> Option<Act> {
        let Some(amp) = amp else {
            self.on = false;
            self.lowered = None;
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
            self.lowered = None;
            return None;
        }
        if self.lowered.is_some_and(|t| now.duration_since(t) < READ_BACK) {
            return None; // lowered: waiting for the radio to say so
        }
        if fresh || !amp.standby {
            self.lowered = Some(now);
            return Some(Act::Set(amp.lower_to));
        }
        Some(Act::Standby)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
