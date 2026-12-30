//! App Audio Interface, at the shack: WSJT-X, VARA, fldigi and the like stay on one virtual
//! audio cable (and this program's Hamlib server) whatever radio is in use. Received sound is
//! played into the cable; what a program plays into it goes to the radio, but only while a
//! program has PTT on through Hamlib.
//!
//! One cable serves both ways: no received sound goes into it while a program transmits, and
//! for a moment after keying nothing is taken from it, as it still holds received sound.
//!
//! PTT is refused, with the reason, when the radio would not send the program's sound (its
//! input is on the mic) or is transmitting already for somebody else.

use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use crate::audio::Player;
use crate::comms::{RigState, SerialCmd};

/// After keying the cable still holds received sound, for as long as its own buffer is (the
/// user's setting): nothing is taken until this much silence shows that it is through, or
/// until CABLE_EMPTIES has passed
const GAP: f32 = 0.004;
const CABLE_EMPTIES: Duration = Duration::from_millis(150);
/// The program let go: its sound has ended when nothing was heard for this long
const SILENT: Duration = Duration::from_millis(25);
/// From the player to the radio's input
const CARD: Duration = Duration::from_millis(20);
/// The radio is let go at the latest this long after the program did
const TAIL_MAX: Duration = Duration::from_millis(400);
/// The radio's own MON may still be on its way in after it stopped sending
const OWN_TX_ENDS: Duration = Duration::from_millis(60);
/// An interface that keys by sound (SignaLink) may hold the radio this long after an over:
/// that is not somebody else transmitting
const OURS: Duration = Duration::from_millis(1000);
/// A radio seen in receive for this long while a program has it keyed was unkeyed by
/// something else
const LET_GO: Duration = Duration::from_millis(400);
/// Louder than this is sound
const FLOOR: f32 = 0.0005;
/// Sound kept waiting: less than over the network, since nothing comes late on one PC
pub const WAIT: f64 = 0.03;

/// How the sound of one transmission fared, for ptt.log
#[derive(Default, Clone, Debug, PartialEq)]
struct Fared {
    /// Silence in the middle of the program's sound: samples so far of the one going on, how
    /// many of 3 ms or more, the longest in ms
    silent: usize,
    holes: u32,
    longest: f32,
    /// Where the first few were: seconds after the PTT at which the sound went on, and ms
    at: Vec<(f32, f32)>,
    /// The last block from the cable, and the longest wait for one, ms
    block: Option<Instant>,
    late: f32,
    /// Our buffer's count of running dry when it began
    dry: u64,
}

struct Over {
    since: Instant,
    /// The received sound is out of the cable
    empty: bool,
    /// Silent samples in a row, until then
    quiet: usize,
    fared: Fared,
    /// The program let go; what it sent is still being played
    leaving: Option<Instant>,
    /// When sound was last taken from the cable
    loud: Option<Instant>,
    /// Since when the radio has been seen in receive
    rx: Option<Instant>,
}

struct State {
    on: bool,
    /// Why a program cannot transmit now
    refuse: String,
    over: Option<Over>,
    ended: Option<Instant>,
    level: f32,
    note: Option<(String, Instant)>,
    tx: Sender<SerialCmd>,
    rig: Arc<Mutex<RigState>>,
    /// Plays into the radio
    radio: Arc<Mutex<Player>>,
    /// Plays into the cable
    feed: Arc<Mutex<Player>>,
}

/// What the window shows
#[derive(Clone, Default)]
pub struct View {
    pub keyed: bool,
    pub level: f32,
    pub refuse: String,
    pub note: String,
}

#[derive(Clone)]
pub struct Programs(Arc<Mutex<State>>);

impl Programs {
    pub fn new(tx: Sender<SerialCmd>, rig: Arc<Mutex<RigState>>, radio: Arc<Mutex<Player>>, feed: Arc<Mutex<Player>>) -> Self {
        let p = Programs(Arc::new(Mutex::new(State {
            on: false,
            refuse: String::new(),
            over: None,
            ended: None,
            level: 0.0,
            note: None,
            tx,
            rig,
            radio,
            feed,
        })));
        let weak: Weak<Mutex<State>> = Arc::downgrade(&p.0);
        // (its own thread: the window may be minimized or busy when the radio must be let go)
        std::thread::spawn(move || {
            while let Some(s) = weak.upgrade() {
                let busy = {
                    let mut s = s.lock().unwrap();
                    s.check(Instant::now());
                    s.over.is_some() || s.ended.is_some_and(|t| t.elapsed() < OURS)
                };
                drop(s);
                std::thread::sleep(Duration::from_millis(if busy { 4 } else { 30 }));
            }
        });
        p
    }

    /// Every frame: in use or not, and why a program must not transmit now ("" = it may)
    pub fn set(&self, on: bool, refuse: &str) {
        let mut s = self.0.lock().unwrap();
        if s.on && !on && s.over.is_some() {
            s.end();
        }
        s.on = on;
        if s.refuse != refuse {
            s.refuse = refuse.to_string();
        }
    }

    /// A program's PTT. Ok(false): not in use here, so the caller keys the radio itself.
    pub fn ptt(&self, on: bool) -> Result<bool, String> {
        self.0.lock().unwrap().ptt(on, Instant::now())
    }

    /// What a program that asks is told about PTT (None: not in use, ask the radio). Off as
    /// soon as it let go, though the end of its sound is still being sent.
    pub fn keyed(&self) -> Option<bool> {
        let s = self.0.lock().unwrap();
        s.over.as_ref().filter(|_| s.on).map(|o| o.leaving.is_none())
    }

    /// The program that keyed is gone, or the server stops: receive, at once
    pub fn gone(&self) {
        let mut s = self.0.lock().unwrap();
        if s.over.is_some() {
            s.end();
        }
    }

    /// Sound from the cable
    pub fn sound(&self, block: &[f32], rate: u32) {
        self.0.lock().unwrap().sound(block, rate, Instant::now());
    }

    pub fn view(&self) -> View {
        let s = self.0.lock().unwrap();
        View {
            keyed: s.over.is_some(),
            level: s.level,
            refuse: s.refuse.clone(),
            note: s.note.as_ref().filter(|n| n.1.elapsed() < Duration::from_secs(15)).map_or(String::new(), |n| n.0.clone()),
        }
    }
}

impl State {
    fn ptt(&mut self, on: bool, now: Instant) -> Result<bool, String> {
        if !self.on {
            return Ok(false);
        }
        if !on {
            return Ok(match &mut self.over {
                Some(o) => {
                    o.leaving.get_or_insert(now);
                    true
                }
                None => false, // (as without this: to receive, whoever keyed)
            });
        }
        if let Some(o) = &mut self.over {
            o.leaving = None;
            return Ok(true);
        }
        let ours = self.ended.is_some_and(|t| now.saturating_duration_since(t) < OURS);
        let why = if !self.refuse.is_empty() {
            self.refuse.clone()
        } else if !ours && self.rig.lock().unwrap().is_tx {
            "the radio is transmitting already".to_string()
        } else {
            String::new()
        };
        if !why.is_empty() {
            self.note = Some((format!("PTT from a program refused: {}", why), now));
            return Err(why);
        }
        let dry = {
            let mut r = self.radio.lock().unwrap();
            r.clear();
            r.least(WAIT);
            r.underruns
        };
        self.feed.lock().unwrap().volume = 0.0;
        self.note = None;
        self.over = Some(Over { since: now, empty: false, quiet: 0, fared: Fared { dry, ..Default::default() }, leaving: None, loud: None, rx: None });
        let _ = self.tx.send(SerialCmd::Ptt(true));
        Ok(true)
    }

    fn sound(&mut self, block: &[f32], rate: u32, now: Instant) {
        let peak = block.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        let secs = block.len() as f32 / rate.max(1) as f32;
        self.level = peak.max(self.level * (-secs / 0.3).exp());
        let Some(o) = self.over.as_mut().filter(|_| self.on) else { return };
        let mut block = block;
        if !o.empty && now.saturating_duration_since(o.since) < CABLE_EMPTIES {
            let n = ((GAP * rate as f32) as usize).max(1);
            let gap = block.iter().position(|v| {
                o.quiet = if v.abs() <= FLOOR { o.quiet + 1 } else { 0 };
                o.quiet >= n
            });
            let Some(gap) = gap else { return };
            block = &block[gap..];
        }
        o.empty = true;
        let ms = 1000.0 / rate.max(1) as f32;
        let f = &mut o.fared;
        if let Some(t) = f.block.replace(now) {
            f.late = f.late.max(now.saturating_duration_since(t).as_secs_f32() * 1000.0);
        }
        let mut begun = o.loud.is_some();
        for v in block {
            if v.abs() <= FLOOR {
                f.silent += 1;
                continue;
            }
            let hole = f.silent as f32 * ms;
            if begun && hole >= 3.0 {
                f.holes += 1;
                f.longest = f.longest.max(hole);
                if f.at.len() < 8 {
                    f.at.push((now.saturating_duration_since(o.since).as_secs_f32(), hole));
                }
            }
            (begun, f.silent) = (true, 0);
        }
        if block.iter().any(|v| v.abs() > FLOOR) {
            o.loud = Some(now);
        }
        self.radio.lock().unwrap().push(block.iter().copied(), rate);
    }

    fn check(&mut self, now: Instant) {
        let Some(o) = &mut self.over else {
            if self.ended.is_none_or(|t| now.saturating_duration_since(t) >= OWN_TX_ENDS) {
                self.feed.lock().unwrap().volume = 1.0;
            }
            return;
        };
        // Unkeyed by something else (the operator, the laptop's watchdog, a lost port)? The
        // sound must not go on: an interface that keys by sound would key the radio again
        if self.rig.lock().unwrap().is_tx {
            o.rx = None;
        } else {
            let since = *o.rx.get_or_insert(now);
            if o.leaving.is_none() && now.saturating_duration_since(since) >= LET_GO {
                self.note = Some(("the radio went back to receive while a program was sending".into(), now));
                return self.end();
            }
        }
        let Some(left) = o.leaving else { return };
        let queued = Duration::from_millis(self.radio.lock().unwrap().wait_ms() as u64);
        let sent = o.loud.is_none_or(|t| {
            let ago = now.saturating_duration_since(t);
            ago >= SILENT && ago >= queued + CARD
        });
        if sent || now.saturating_duration_since(left) >= TAIL_MAX {
            self.end();
        }
    }

    fn end(&mut self) {
        if let Some(o) = self.over.take() {
            let f = &o.fared;
            let (dry, wait) = {
                let r = self.radio.lock().unwrap();
                (r.underruns - f.dry, r.wait_ms())
            };
            let at: String = f.at.iter().map(|(s, ms)| format!(" [{ms:.0} ms to {s:.2} s]")).collect();
            crate::comms::ptt_log(&format!(
                "app's sound, {:.1} s: {}; {} silences in it as the app made it (longest {:.0} ms){at}, blocks up to {:.0} ms apart; our buffer ran dry {} times ({} ms waiting)",
                o.since.elapsed().as_secs_f32(),
                if o.loud.is_some() { "heard" } else { "NONE HEARD" },
                f.holes, f.longest, f.late, dry, wait
            ));
        }
        self.ended = Some(Instant::now());
        self.radio.lock().unwrap().clear();
        let _ = self.tx.send(SerialCmd::Ptt(false));
    }
}

/// The other end of a virtual cable, by name: what is played into `out` is heard at it
pub fn other_end(out: &str, inputs: &[String]) -> Option<String> {
    let maker = |d: &str| d.rsplit_once('(').map(|p| p.1.trim_end_matches(')').to_lowercase());
    if let Some(d) = inputs.iter().find(|d| *d == out) {
        return Some(d.clone()); // (both ends have one name with some)
    }
    let m = maker(out).filter(|m| m.contains("cable"))?;
    inputs.iter().find(|d| maker(d).as_ref() == Some(&m)).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{channel, Receiver};

    fn setup() -> (State, Receiver<SerialCmd>) {
        let (tx, rx) = channel();
        let s = State {
            on: true,
            refuse: String::new(),
            over: None,
            ended: None,
            level: 0.0,
            note: None,
            tx,
            rig: Arc::default(),
            radio: Arc::default(),
            feed: Arc::default(),
        };
        (s, rx)
    }

    fn keys(rx: &Receiver<SerialCmd>) -> Vec<bool> {
        rx.try_iter().filter_map(|c| if let SerialCmd::Ptt(on) = c { Some(on) } else { None }).collect()
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn an_over_from_a_program() {
        let (mut s, rx) = setup();
        let t = Instant::now();
        assert_eq!(s.ptt(true, t), Ok(true));
        assert_eq!(keys(&rx), [true]);
        assert_eq!(s.feed.lock().unwrap().volume, 0.0, "no received sound into the cable");
        s.rig.lock().unwrap().is_tx = true;
        // Received sound still in the cable does not go out, however long the cable holds it
        for n in 1..9 {
            s.sound(&[0.5; 480], 48_000, t + ms(n * 10));
        }
        assert!(s.over.as_ref().unwrap().loud.is_none());
        // Then silence, and right after it the program, within one block
        let mut block = [0.5; 480];
        block[96..300].fill(0.0);
        s.sound(&block, 48_000, t + ms(90));
        assert!(s.over.as_ref().unwrap().loud.is_some());
        for n in 10..100 {
            s.sound(&[0.5; 480], 48_000, t + ms(n * 10));
            s.check(t + ms(n * 10));
        }
        // It lets go while the last of its sound is still coming
        assert_eq!(s.ptt(false, t + ms(1000)), Ok(true));
        s.sound(&[0.5; 480], 48_000, t + ms(1010));
        s.check(t + ms(1020));
        assert!(keys(&rx).is_empty(), "the end of its sound is not cut off");
        for n in 102..112 {
            s.sound(&[0.0; 480], 48_000, t + ms(n * 10));
            s.check(t + ms(n * 10));
        }
        assert_eq!(keys(&rx), [false], "and it does not hang on");
        assert!(s.over.is_none());
    }

    #[test]
    fn holes_in_the_sound_are_counted() {
        let (mut s, _rx) = setup();
        let t = Instant::now();
        s.ptt(true, t).unwrap();
        s.sound(&[0.0; 480], 48_000, t + ms(10)); // before it begins
        s.sound(&[0.5; 480], 48_000, t + ms(20));
        let mut hole = [0.5; 480];
        hole[240..].fill(0.0);
        s.sound(&hole, 48_000, t + ms(30));
        s.sound(&[0.0; 480], 48_000, t + ms(40));
        s.sound(&[0.5; 480], 48_000, t + ms(85));
        hole[..].fill(0.5);
        hole[100..140].fill(0.0); // under a millisecond: nothing
        s.sound(&hole, 48_000, t + ms(95));
        s.sound(&[0.0; 480], 48_000, t + ms(105)); // its end
        let f = &s.over.as_ref().unwrap().fared;
        assert_eq!((f.holes, f.longest.round(), f.late.round()), (1, 15.0, 45.0));
        assert_eq!(f.at.iter().map(|a| (a.0 * 1000.0).round()).collect::<Vec<_>>(), [85.0]);
    }

    #[test]
    fn ptt_without_sound_lets_go_at_once() {
        let (mut s, rx) = setup();
        let t = Instant::now();
        s.ptt(true, t).unwrap();
        s.ptt(false, t + ms(300)).unwrap();
        s.check(t + ms(301));
        assert_eq!(keys(&rx), [true, false]);
        // Noise that never ends: let go all the same
        s.ptt(true, t + ms(2000)).unwrap();
        s.sound(&[0.5; 480], 48_000, t + ms(2100));
        s.ptt(false, t + ms(2200)).unwrap();
        for n in 220..262 {
            s.sound(&[0.5; 480], 48_000, t + ms(n * 10));
            s.check(t + ms(n * 10));
        }
        assert_eq!(keys(&rx), [true, false]);
    }

    #[test]
    fn refused_when_the_radio_would_send_something_else() {
        let (mut s, rx) = setup();
        let t = Instant::now();
        s.refuse = "K3 is in MIC".into();
        assert!(s.ptt(true, t).is_err());
        s.refuse.clear();
        s.rig.lock().unwrap().is_tx = true;
        assert!(s.ptt(true, t).is_err(), "somebody talks");
        assert!(keys(&rx).is_empty());
        // Just after an over of ours a SignaLink may still hold the radio: that is not somebody
        s.ended = Some(t);
        assert_eq!(s.ptt(true, t + ms(300)), Ok(true));
        assert_eq!(keys(&rx), [true]);
        // Not in use: the server keys as ever
        s.on = false;
        assert_eq!(s.ptt(true, t), Ok(false));
    }

    #[test]
    fn unkeyed_by_something_else_ends_the_sound() {
        let (mut s, rx) = setup();
        let t = Instant::now();
        s.ptt(true, t).unwrap();
        s.rig.lock().unwrap().is_tx = true;
        s.check(t + ms(500));
        s.rig.lock().unwrap().is_tx = false; // Esc, or the laptop's watchdog
        s.check(t + ms(600));
        assert!(s.over.is_some());
        s.check(t + ms(1010));
        assert!(s.over.is_none());
        assert_eq!(keys(&rx), [true, false]);
        s.sound(&[0.5; 480], 48_000, t + ms(1020));
        assert!(s.radio.lock().unwrap().is_dry());
    }

    #[test]
    fn finds_the_cables_other_end() {
        let ins: Vec<String> = ["Microphone (Realtek(R) Audio)", "Line 1 (Virtual Audio Cable)", "CABLE Output (VB-Audio Virtual Cable)"]
            .map(String::from)
            .to_vec();
        assert_eq!(other_end("CABLE Input (VB-Audio Virtual Cable)", &ins).as_deref(), Some(ins[2].as_str()));
        assert_eq!(other_end("Line 1 (Virtual Audio Cable)", &ins).as_deref(), Some(ins[1].as_str()));
        assert_eq!(other_end("Speakers (Realtek(R) Audio)", &ins), None);
    }
}
