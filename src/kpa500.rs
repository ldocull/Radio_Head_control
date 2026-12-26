//! Elecraft KPA500 amplifier on a COM port (its RS232 PC jack).
//!
//! The radio keys it and sets its band as always (the K3 over the AUX cable); this reads it,
//! and switches it between operate and standby. Going to operate needs a radio that receives
//! and answers, and an amplifier without a fault. Standby is always allowed, and comes by
//! itself when a remote that used the amplifier is gone (see `Guard` in remote.rs).
//!
//! Commands are those of Elecraft's "KPA500 Programmer's Reference": a set is not answered, so
//! the state shown is what the amplifier says when asked.
//!
//! Turned off, it is in its boot loader, where a single letter is a command: 'P' turns it on,
//! 'I' is answered with "KPA500", and a stray 'D' can hang it until its rear switch is used.
//! What else it gets it sends back as it came, the ';' too (not in Elecraft's reference, found
//! by others on real amplifiers, and on Larry's): `^ON;` is answered `^ON1;` when on, `^ON;`
//! when off. A burst of questions with an I among them left Larry's saying nothing more, so
//! one question goes first and the others only after its answer, and one that is off is
//! asked `^ON;` only. So
//! nothing asked here over and over has a P or D in it, and its rate is a setting: trying out
//! rates would send it rubbish. The one P goes out for a click on ON, by itself, and only
//! after the boot loader has said who it is.

#[path = "kpa1500.rs"]
pub mod kpa1500;
#[path = "kpa1500_sim.rs"]
pub mod sim;

use crate::station::RigNow;
use eframe::egui;
use serde::{Deserialize, Serialize};
use std::io::{ErrorKind, Read, Write};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread;
use std::time::{Duration, Instant};

/// What its PC port can be set to
pub const RATES: [u32; 4] = [38400, 19200, 9600, 4800];
/// Power, SWR and operate / standby are asked for this often, the rest one by one more slowly.
const FAST: Duration = Duration::from_millis(150);
const SLOW: Duration = Duration::from_millis(500);
const SLOW_ASKS: [&str; 3] = ["^FL;", "^TM;", "^BN;"];
/// Nothing heard for this long: it is off, or the cable is out.
const SILENT: Duration = Duration::from_millis(1500);
/// After the P: nothing is sent for this long, and by then it should have come on
const QUIET: Duration = Duration::from_millis(1500);
/// It sent back what it got, or its name, this recently: it is off
const ECHOED: Duration = Duration::from_millis(3500);
/// Switched off here: it says so within this
const LEAVES: Duration = Duration::from_secs(5);
const STARTS: Duration = Duration::from_secs(12);
const CONFIRMS: Duration = Duration::from_secs(2);
/// The radio is asked afresh whether it transmits: the answer has this long to arrive.
const LOOK: Duration = Duration::from_millis(400);
/// A wish for operate that had to wait this long is dropped.
const ASK_LASTS: Duration = Duration::from_secs(20);
const NOTE_LASTS: Duration = Duration::from_secs(10);

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ask {
    Operate,
    Standby,
    ClearFault,
    /// (a remote sends these two only to a base whose view has `can_power`)
    PowerOn,
    PowerOff,
    /// The KPA1500's tuner (a remote sends these only to a base whose view has a `tuner`):
    /// antenna 1 or 2, in line or bypassed, a full search started or stopped
    Antenna(u8),
    Inline(bool),
    Tune(bool),
}

impl Ask {
    /// It leads to transmitting: from a remote only if it may transmit
    pub fn needs_tx(self) -> bool {
        matches!(self, Ask::Operate | Ask::PowerOn | Ask::Tune(true))
    }
}

/// Which amplifier (kpa500.rs and kpa1500.rs)
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Model {
    #[default]
    Kpa500,
    Kpa1500,
}

impl Model {
    pub fn name(self) -> &'static str {
        match self {
            Model::Kpa500 => "KPA500",
            Model::Kpa1500 => "KPA1500",
        }
    }
}

/// ... and how it is reached: a COM port and rate, or an address and TCP port
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Kind {
    #[default]
    Kpa500,
    Com1500,
    Net1500,
    /// The pretend one (kpa1500_sim.rs)
    Sim1500,
}

impl Kind {
    pub fn model(self) -> Model {
        if self == Kind::Kpa500 { Model::Kpa500 } else { Model::Kpa1500 }
    }
}

/// The tuner in a KPA1500 (None: not heard yet)
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
pub struct Tuner {
    pub antenna: Option<u8>,
    /// Its mode: in line, or bypassed
    pub inline: Option<bool>,
    /// It has a network in the line now (in line, a good SWR may need none)
    pub matching: Option<bool>,
    pub tuning: bool,
    pub note: String,
}

/// The amplifier as it is shown, here or at a remote
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
pub struct AmpView {
    /// It answers
    pub on: bool,
    pub operate: bool,
    pub band: Option<u8>,
    pub watts: u16,
    /// 0 while it does not transmit
    pub swr: f32,
    pub temp_c: Option<u16>,
    pub volts: f32,
    pub amps: f32,
    /// The amplifier's number for its fault (0 = none)
    pub fault: u8,
    pub status: String,
    pub note: String,
    /// The most drive it gets in operate, watts (set in the shack)
    #[serde(default)]
    pub most: f32,
    /// It is switched off, and its boot loader answers: it can be turned on from here
    #[serde(default)]
    pub off: bool,
    /// It is off, or silent since it last answered: ON may be tried. (Silent is not off: with
    /// the cable out it may still be in operate.)
    #[serde(default)]
    pub may_on: bool,
    /// The program at the amplifier knows how to turn it on and off
    #[serde(default)]
    pub can_power: bool,
    #[serde(default)]
    pub kind: Model,
    #[serde(default)]
    pub tuner: Option<Tuner>,
    /// It is only pretended
    #[serde(default)]
    pub simulated: bool,
}

#[derive(Default)]
struct State {
    kind: Kind,
    port: Option<(String, u32)>,
    view: AmpView,
    queue: Vec<&'static str>,
    /// Operate is wished for: since when, and whether by the remote
    held: Option<(Instant, bool)>,
    /// What was sent, and not yet seen in the amplifier's answers
    sent: Option<(bool, Instant)>,
    note: Option<(String, Instant)>,
    /// The remote put it in operate, or transmitted with it
    by_remote: bool,
    /// Off is wished for: goes out once nothing is transmitted
    off_at: Option<Instant>,
    /// ON was clicked: the P has to go out
    power_on: bool,
    /// The P went out: it starts up
    starting: Option<Instant>,
    /// Something for the KPA1500's tuner, waiting for the radio to receive
    relays: Option<(Ask, Instant)>,
    tuner_note: Option<(String, Instant)>,
    /// For the pretend one
    sim: sim::Feed,
}

impl State {
    fn say(&mut self, text: &str) {
        self.note = Some((text.to_string(), Instant::now()));
    }

    /// One answer, without its ';'
    fn line(&mut self, s: &str) {
        let Some(s) = s.trim().strip_prefix('^') else { return };
        let num = |t: &str| t.trim().parse::<u16>().ok();
        let Some((what, v)) = s.split_at_checked(2) else { return };
        let two = || v.split_once(' ').and_then(|(a, b)| Some((num(a)?, num(b)?)));
        let w = &mut self.view;
        match what {
            "OS" => {
                if let Some(n) = num(v) {
                    w.operate = n == 1;
                    if !w.operate {
                        self.by_remote = false;
                    }
                    if self.sent.is_some_and(|s| s.0 == w.operate) {
                        self.sent = None;
                    }
                }
            }
            "BN" => w.band = num(v).filter(|b| *b <= 10).map(|b| b as u8),
            "WS" => {
                if let Some((p, s)) = two() {
                    (w.watts, w.swr) = (p, s as f32 / 10.0);
                }
            }
            "TM" => w.temp_c = num(v),
            "VI" => {
                if let Some((u, i)) = two() {
                    (w.volts, w.amps) = (u as f32 / 10.0, i as f32 / 10.0);
                }
            }
            "FL" => {
                if let Some(n) = num(v) {
                    w.fault = n.min(99) as u8;
                }
            }
            _ => {}
        }
    }

    fn gone(&mut self, status: String) {
        let kind = self.kind.model();
        self.view = AmpView { status, can_power: true, kind, ..Default::default() };
        self.view.tuner = (kind == Model::Kpa1500).then(Tuner::default);
        self.view.simulated = self.kind == Kind::Sim1500;
        self.relays = None;
        self.queue.clear();
        self.sent = None;
        self.off_at = None;
        self.power_on = false;
        if self.held.take().is_some() {
            self.say("OPER not done: the amplifier does not answer");
        }
    }
}

/// Cheap to copy: the window, the COM port's thread and the remote's watchdog share it.
#[derive(Clone, Default)]
pub struct Kpa(Arc<Mutex<State>>);

impl Kpa {
    pub fn start(&self, running: Arc<AtomicBool>, ctx: egui::Context) {
        let me = self.clone();
        thread::spawn(move || me.work(&running, &ctx));
    }

    /// The amplifier's COM port and rate (None: there is none)
    #[cfg(test)]
    pub fn set_port(&self, port: Option<(&str, u32)>) {
        self.set_link(Kind::Kpa500, port);
    }

    /// Which amplifier, and where: its COM port and rate, or its address and TCP port
    pub fn set_link(&self, kind: Kind, port: Option<(&str, u32)>) {
        let mut st = self.0.lock().unwrap();
        if st.kind != kind || st.port.as_ref().map(|p| (p.0.as_str(), p.1)) != port {
            st.kind = kind;
            st.port = port.map(|p| (p.0.to_string(), p.1));
            st.gone(String::new());
        }
    }

    pub fn is_set_up(&self) -> bool {
        self.0.lock().unwrap().port.is_some()
    }

    pub fn view(&self) -> AmpView {
        self.0.lock().unwrap().view.clone()
    }

    /// Standby goes at once. Operate waits for `serve`.
    pub fn ask(&self, ask: Ask, remote: bool) {
        let mut st = self.0.lock().unwrap();
        st.note = None;
        if ask == Ask::PowerOn {
            if st.view.may_on && st.starting.is_none() {
                st.power_on = true;
            } else if !st.view.on {
                st.say("ON not done: the amplifier does not answer");
            }
            return;
        }
        if !st.view.on {
            return st.say("The amplifier does not answer");
        }
        match ask {
            // Out of the way of the RF at once; off when nothing is transmitted
            Ask::PowerOff => {
                drop(st);
                self.standby("");
                self.0.lock().unwrap().off_at = Some(Instant::now());
            }
            Ask::PowerOn => {}
            Ask::Antenna(_) | Ask::Inline(_) | Ask::Tune(_) => {
                let Some(t) = st.view.tuner.as_mut() else { return };
                if ask == Ask::Tune(false) {
                    t.tuning = false;
                    st.relays = None;
                    st.queue.push("^FE;");
                } else if !matches!(ask, Ask::Antenna(n) if !(1..=2).contains(&n)) {
                    st.tuner_note = None;
                    st.relays = Some((ask, Instant::now()));
                }
            }
            Ask::Standby => {
                drop(st);
                self.standby("");
            }
            Ask::ClearFault => st.queue.push("^FLC;"),
            Ask::Operate if st.view.fault != 0 => st.say("OPER not done: clear the fault first"),
            Ask::Operate => {
                st.off_at = None;
                st.held = Some((Instant::now(), remote));
            }
        }
    }

    /// To standby now, whatever else was wanted
    pub fn standby(&self, why: &str) {
        let mut st = self.0.lock().unwrap();
        st.held = None;
        st.off_at = None;
        if st.port.is_none() {
            return;
        }
        st.queue.retain(|c| *c != "^OS1;");
        st.queue.push("^OS0;");
        st.sent = Some((false, Instant::now()));
        if !why.is_empty() {
            st.say(&format!("Put in standby: {}", why));
        }
    }

    /// The remote transmits: the amplifier, if in operate, is in its hands
    pub fn remote_keys(&self) {
        let mut st = self.0.lock().unwrap();
        st.by_remote |= st.view.operate;
    }

    /// The remote is gone. What it was using goes to standby; what the shack is using stays.
    pub fn remote_gone(&self) {
        let (used, waits) = {
            let st = self.0.lock().unwrap();
            (st.by_remote, st.held.is_some_and(|h| h.1))
        };
        if used || waits {
            self.standby("the remote is gone");
        }
    }

    /// The shack's drive limit, shown with the amplifier
    pub fn set_most(&self, watts: f32) {
        self.0.lock().unwrap().view.most = watts;
    }

    /// A wish for operate waits for the radio to receive: its state must be read afresh
    pub fn is_holding(&self) -> bool {
        let st = self.0.lock().unwrap();
        st.held.is_some() || st.off_at.is_some() || st.relays.is_some()
    }

    /// On its way to operate
    pub fn wants_operate(&self) -> bool {
        self.0.lock().unwrap().held.is_some()
    }

    /// For the pretend KPA1500: the radio's state, every frame
    pub fn sim_feed(&self, tx: bool, drive: f32) {
        let mut st = self.0.lock().unwrap();
        (st.sim.tx, st.sim.drive) = (tx, drive);
    }

    pub fn sim_fault(&self, code: u8) {
        self.0.lock().unwrap().sim.fault = Some(code);
    }

    /// Every frame: what is asked of the KPA1500's tuner, as soon as no power goes through it.
    /// `quiet` is asked last; from then on the remote cannot key for a moment.
    pub fn serve_tuner(&self, rig: RigNow, quiet: impl Fn() -> bool) {
        let mut st = self.0.lock().unwrap();
        let mut waits = String::new();
        if let Some((ask, at)) = st.relays {
            let (what, cmd) = match ask {
                Ask::Antenna(1) => ("ANT 1", "^AN1;"),
                Ask::Antenna(_) => ("ANT 2", "^AN2;"),
                Ask::Inline(true) => ("ATU in line", "^AMI;"),
                Ask::Inline(false) => ("ATU bypass", "^AMB;"),
                _ => ("TUNE", "^FT;"),
            };
            if at.elapsed() >= ASK_LASTS {
                st.relays = None;
                st.tuner_note = Some((format!("{} not done: the radio kept transmitting", what), Instant::now()));
            } else if at.elapsed() < LOOK {
                waits = format!("{}: asked for", what);
            } else if rig.tx || st.view.watts > 0 || !quiet() {
                waits = format!("{}: waits for the end of the transmission", what);
            } else {
                st.relays = None;
                st.queue.push(cmd);
                if let (Ask::Tune(_), Some(t)) = (ask, st.view.tuner.as_mut()) {
                    t.tuning = true; // (until it says otherwise)
                }
            }
        }
        st.tuner_note.take_if(|n| n.1.elapsed() >= NOTE_LASTS);
        let note = if waits.is_empty() { st.tuner_note.as_ref().map_or(String::new(), |n| n.0.clone()) } else { waits };
        if let Some(t) = st.view.tuner.as_mut() {
            t.note = note;
        }
    }

    /// Every frame: operate as soon as it may. `may_switch` is asked last; from then on the
    /// remote cannot key for a moment.
    pub fn serve(&self, rig: RigNow, may_switch: impl Fn() -> bool) {
        let mut st = self.0.lock().unwrap();
        let mut waits = "";
        if let Some((at, remote)) = st.held {
            let why = if !rig.connected {
                "the radio does not answer"
            } else if st.view.fault != 0 {
                "the amplifier has a fault"
            } else if at.elapsed() >= ASK_LASTS {
                "the radio was not ready (transmitting, or its drive above the limit)"
            } else {
                ""
            };
            if !why.is_empty() {
                st.held = None;
                st.say(&format!("OPER not done: {}", why));
            } else if at.elapsed() < LOOK {
                waits = "OPER: asked for";
            } else if rig.tx {
                waits = "OPER: waits for the end of the transmission";
            } else if !may_switch() {
                waits = "OPER: waits for the drive to come down, or the remote to stop sending";
            } else {
                st.held = None;
                st.queue.push("^OS1;");
                st.sent = Some((true, Instant::now()));
                st.by_remote = remote;
            }
        }
        if let Some(at) = st.off_at {
            if at.elapsed() >= ASK_LASTS {
                st.off_at = None;
                st.say("OFF not done: the radio kept transmitting");
            } else if at.elapsed() < LOOK || rig.tx || st.view.watts > 0 || st.view.operate {
                waits = "OFF: once nothing is transmitted";
            } else {
                st.off_at = None;
                st.queue.push("^ON0;");
            }
        }
        if let Some((on, at)) = st.sent {
            if at.elapsed() >= CONFIRMS {
                st.sent = None;
                st.say(&format!("{}: the amplifier has not confirmed it", if on { "OPER" } else { "STBY" }));
            } else if waits.is_empty() && on {
                waits = "OPER: asked for";
            }
        }
        st.note.take_if(|n| n.1.elapsed() >= NOTE_LASTS);
        let note = if waits.is_empty() { st.note.as_ref().map_or(String::new(), |n| n.0.clone()) } else { waits.into() };
        st.view.note = note;
    }

    fn work(&self, running: &AtomicBool, ctx: &egui::Context) {
        while running.load(Ordering::SeqCst) {
            let (kind, at) = {
                let st = self.0.lock().unwrap();
                (st.kind, st.port.clone())
            };
            let Some(at) = at else {
                thread::sleep(Duration::from_millis(200));
                continue;
            };
            if kind == Kind::Sim1500 {
                self.session_1500(&at, kind, &mut sim::Sim::new(self.clone()), running, ctx);
                continue;
            }
            if kind == Kind::Net1500 {
                match kpa1500::connect(&at.0, at.1 as u16) {
                    Ok(mut s) => self.session_1500(&at, kind, &mut s, &running, ctx),
                    Err(e) => self.not_open(kind, &at, format!("Cannot reach {} port {}: {}", at.0, at.1, e), ctx),
                }
                continue;
            }
            match serialport::new(&at.0, at.1).timeout(Duration::from_millis(20)).open() {
                Ok(mut p) if kind == Kind::Com1500 => self.session_1500(&at, kind, &mut *p, running, ctx),
                Ok(mut p) => self.session(&at, &mut *p, running, ctx),
                Err(e) => self.not_open(kind, &at, format!("Cannot open {}: {}", at.0, e), ctx),
            }
        }
    }

    fn not_open(&self, kind: Kind, at: &(String, u32), why: String, ctx: &egui::Context) {
        let mut st = self.0.lock().unwrap();
        if st.port.as_ref() == Some(at) && st.kind == kind {
            st.gone(why);
        }
        drop(st);
        ctx.request_repaint();
        thread::sleep(Duration::from_secs(2));
    }

    /// Talk to it until the port changes or fails.
    fn session(&self, at: &(String, u32), p: &mut (impl Read + Write + ?Sized), running: &AtomicBool, ctx: &egui::Context) {
        let (port, rate) = (&at.0, at.1);
        let mut heard = Instant::now();
        let (mut fast, mut slow) = (Instant::now() - FAST, Instant::now());
        let mut next = 0;
        let mut text = String::new();
        let mut buf = [0u8; 256];
        // Signs of the boot loader: when last, and how many since a real answer
        let (mut echo_at, mut echoes) = (None::<Instant>, 0);
        // Switched off from here, and not come on since
        let mut left: Option<Instant> = None;
        // It has answered at this port and rate: silent now, it may be off
        let mut known = false;
        // ^OS; was answered: the other questions may follow
        let mut rest = false;
        while running.load(Ordering::SeqCst) {
            let (orders, on, wake) = {
                let mut st = self.0.lock().unwrap();
                if st.port.as_ref() != Some(at) || st.kind != Kind::Kpa500 {
                    return;
                }
                if heard.elapsed() >= SILENT {
                    heard = Instant::now();
                    let echoed = echo_at.is_some_and(|t| t.elapsed() < ECHOED);
                    let leaving = left.is_some_and(|t| t.elapsed() < LEAVES) && !echoed;
                    let off = echoed || (known && !leaving);
                    let status = if st.starting.is_some_and(|t| t.elapsed() < STARTS) {
                        "The amplifier is starting".to_string()
                    } else if echoed {
                        "The amplifier is off".to_string()
                    } else if leaving {
                        "The amplifier is switching off".to_string()
                    } else if off {
                        format!("No answer on {}: ON turns the amplifier on if it is off", port)
                    } else {
                        format!("No answer on {} at {}: is the amplifier on, and the cable in its RS232 PC jack?", port, rate)
                    };
                    text.clear();
                    if st.view.status != status || st.view.on {
                        st.gone(status);
                        ctx.request_repaint();
                    }
                    if st.starting.is_some_and(|t| t.elapsed() >= STARTS) {
                        st.starting = None;
                        st.say("ON: the amplifier has not come on");
                    }
                    st.view.off = echoed && st.starting.is_none();
                    st.view.may_on = off && st.starting.is_none();
                }
                let wake = std::mem::take(&mut st.power_on) && st.view.may_on;
                if wake {
                    st.starting = Some(Instant::now());
                    (st.view.off, st.view.may_on) = (false, false);
                    st.view.status = "The amplifier is starting".into();
                }
                if st.view.may_on {
                    st.queue.clear(); // (they would come back, and look like answers)
                }
                let orders = std::mem::take(&mut st.queue);
                if orders.contains(&"^ON0;") {
                    st.gone("The amplifier is switching off".into());
                }
                (orders, st.view.on, wake)
            };
            if orders.contains(&"^ON0;") {
                // Then nothing for a while: a stray byte may wake it again
                left = Some(Instant::now());
                heard = Instant::now();
                rest = false;
                (fast, slow) = (Instant::now() + QUIET, Instant::now() + QUIET);
            }
            if wake {
                // By itself, once, and then left alone while it checks its firmware
                let sent = p.write_all(b"P").and_then(|_| p.flush());
                text.clear();
                (echo_at, left, rest) = (None, None, false);
                heard = Instant::now();
                (fast, slow) = (heard + QUIET, heard + QUIET);
                ctx.request_repaint();
                if sent.is_err() {
                    self.0.lock().unwrap().starting = None;
                }
            }
            let mut out: String = orders.concat();
            if on && (fast.elapsed() >= FAST || (!orders.is_empty() && left.is_none())) {
                fast = Instant::now();
                out.push_str("^OS;");
            }
            if on && std::mem::take(&mut rest) {
                // Volts and amps with the watts, or they show another moment than these
                out.push_str("^WS;^VI;");
                if slow.elapsed() >= SLOW {
                    slow = Instant::now();
                    out.push_str(SLOW_ASKS[next % SLOW_ASKS.len()]);
                    next += 1;
                }
            }
            if !on && slow.elapsed() >= SLOW {
                slow = Instant::now();
                out.push_str("^ON;");
            }
            let mut failed = !out.is_empty() && p.write_all(out.as_bytes()).is_err();
            match p.read(&mut buf) {
                Ok(0) => thread::sleep(Duration::from_millis(10)),
                Ok(n) => text.extend(buf[..n].iter().filter(|b| b.is_ascii()).map(|&b| b as char)),
                Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                Err(_) => failed = true,
            }
            let mut st = self.0.lock().unwrap();
            if failed {
                st.gone(format!("Lost {}", port));
                drop(st);
                ctx.request_repaint();
                thread::sleep(Duration::from_secs(1));
                return;
            }
            let was = st.view.clone();
            while let Some(i) = text.find(';') {
                // (at a wrong rate there is only rubbish: it must look like an answer)
                let s = text[..i].trim();
                let answer = s.starts_with('^') && s.as_bytes().get(3).is_some_and(|b| b.is_ascii_digit())
                    && s != "^ON0"
                    // (from before it was told to switch off)
                    && left.is_none_or(|t| t.elapsed() >= QUIET);
                if s.contains("KPA500") || ["^ON", "^OS", "^WS", "^VI", "^FL", "^TM", "^BN"].contains(&s) {
                    echo_at = Some(Instant::now());
                    echoes += 1;
                    if st.view.on && echoes >= 2 {
                        // Off now, not only silent
                        heard = Instant::now() - SILENT;
                    }
                } else if answer && (st.view.on || ["^OS0", "^OS1", "^ON1"].contains(&s)) {
                    heard = Instant::now();
                    (echo_at, echoes) = (None, 0);
                    left = None;
                    known = true;
                    rest |= s.starts_with("^OS");
                    st.view.on = true;
                    (st.view.off, st.view.may_on) = (false, false);
                    st.starting = None;
                    st.view.status = format!("Connected on {} at {}", port, rate);
                    st.line(&text[..i]);
                }
                text.drain(..=i);
            }
            // (its name need not end with a ';')
            if text.contains("KPA500") {
                echo_at = Some(Instant::now());
                text.clear();
            }
            if text.len() > 200 {
                text.clear();
            }
            if st.view != was {
                ctx.request_repaint();
            }
        }
    }

    #[cfg(test)]
    pub fn pretend(&self, lines: &[&str]) {
        let mut st = self.0.lock().unwrap();
        st.port = Some(("TEST".into(), 38400));
        st.view.on = true;
        lines.iter().for_each(|l| st.line(l));
    }

    #[cfg(test)]
    pub fn pretend_1500(&self, lines: &[&str]) {
        let mut st = self.0.lock().unwrap();
        if st.port.is_none() {
            (st.kind, st.port) = (Kind::Com1500, Some(("TEST".into(), 230400)));
            st.gone(String::new());
        }
        st.view.on = true;
        lines.iter().for_each(|l| st.line_1500(l));
    }

    #[cfg(test)]
    pub fn sent(&self) -> String {
        std::mem::take(&mut self.0.lock().unwrap().queue).concat()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers() {
        let k = Kpa::default();
        k.pretend(&["^OS1", "^WS487 012", "^TM054", "^VI612 103", "^BN05", "^FL00", "^WSx", "^", "rubbish", "^Q"]);
        let v = k.view();
        assert!(v.on && v.operate && v.fault == 0);
        assert_eq!((v.watts, v.swr, v.temp_c, v.band), (487, 1.2, Some(54), Some(5)));
        assert_eq!((v.volts, v.amps), (61.2, 10.3));
        k.pretend(&["^OS0", "^WS000 000", "^FL03"]);
        let v = k.view();
        assert!(!v.operate && v.fault == 3 && v.watts == 0 && v.swr == 0.0);
    }

    #[test]
    fn operate_only_when_it_may() {
        let k = Kpa::default();
        let rx = RigNow { connected: true, tx: false, band: Some(5) };
        let tx = RigNow { tx: true, ..rx };
        let later = || k.0.lock().unwrap().held.as_mut().unwrap().0 -= LOOK;
        k.ask(Ask::Operate, false);
        assert!(!k.is_holding(), "it does not answer");
        k.pretend(&["^OS0", "^FL00"]);
        k.ask(Ask::Operate, false);
        // The radio is asked first; not while it transmits, nor while the remote has it keyed
        k.serve(rx, || true);
        later();
        k.serve(tx, || true);
        k.serve(rx, || false);
        assert!(k.sent().is_empty() && k.view().note.contains("waits"));
        k.serve(rx, || true);
        assert_eq!(k.sent(), "^OS1;");
        assert!(!k.view().operate, "only once it says so");
        k.pretend(&["^OS1"]);
        k.serve(rx, || true);
        assert!(k.view().operate && k.view().note.is_empty());
        // Standby at once, also while transmitting, and a wish for operate is forgotten
        k.ask(Ask::Operate, false);
        k.ask(Ask::Standby, false);
        assert!(!k.is_holding());
        assert_eq!(k.sent(), "^OS0;");
        // Not with a fault, nor with no radio, nor after a long wait
        k.pretend(&["^OS0", "^FL05"]);
        k.ask(Ask::Operate, true);
        assert!(!k.is_holding());
        k.ask(Ask::ClearFault, true);
        assert_eq!(k.sent(), "^FLC;");
        k.pretend(&["^FL00"]);
        k.ask(Ask::Operate, true);
        k.serve(RigNow::default(), || true);
        assert!(!k.is_holding());
        k.ask(Ask::Operate, true);
        k.0.lock().unwrap().held.as_mut().unwrap().0 -= ASK_LASTS;
        k.serve(tx, || true);
        assert!(!k.is_holding() && k.sent().is_empty());
    }

    #[test]
    fn a_remote_that_is_gone() {
        let k = Kpa::default();
        let rx = RigNow { connected: true, tx: false, band: Some(5) };
        // The shack's own use is left alone
        k.pretend(&["^OS1", "^FL00"]);
        k.remote_gone();
        assert!(k.sent().is_empty());
        // The remote has transmitted with it
        k.remote_keys();
        k.remote_gone();
        assert_eq!(k.sent(), "^OS0;");
        k.pretend(&["^OS0"]);
        k.remote_keys();
        k.remote_gone();
        assert!(k.sent().is_empty(), "it was in standby");
        // The remote has put it in operate, or is about to
        k.ask(Ask::Operate, true);
        k.0.lock().unwrap().held.as_mut().unwrap().0 -= LOOK;
        k.serve(rx, || true);
        assert_eq!(k.sent(), "^OS1;");
        k.remote_gone();
        assert_eq!(k.sent(), "^OS0;");
        k.pretend(&["^OS0"]);
        k.ask(Ask::Operate, true);
        k.remote_gone();
        k.serve(rx, || true);
        assert_eq!(k.sent(), "^OS0;");
    }

    /// Against a stand-in on a pair of pipes: rates, answers, and silence
    #[test]
    fn talks() {
        struct Fake {
            answers: std::collections::VecDeque<u8>,
            got: String,
            off: bool,
        }
        impl Read for Fake {
            fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
                if self.answers.is_empty() {
                    thread::sleep(Duration::from_millis(5));
                    return Err(ErrorKind::TimedOut.into());
                }
                let n = b.len().min(self.answers.len()).min(5); // (in pieces)
                b.iter_mut().take(n).for_each(|x| *x = self.answers.pop_front().unwrap());
                Ok(n)
            }
        }
        impl Write for Fake {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                let s = String::from_utf8_lossy(b).to_string();
                self.got.push_str(&s);
                let off = self.off;
                for c in s.split_inclusive(';').filter(|_| !off) {
                    let a = match c {
                        "^OS;" => if self.got.contains("^OS1;") { "^OS1;" } else { "^OS0;" },
                        "^WS;" => "^WS000 000;",
                        "^ON;" => "^ON1;",
                        "^TM;" => {
                            self.off = true;
                            "^TM031;"
                        }
                        "^FL;" => "^FL00;",
                        _ => "",
                    };
                    self.answers.extend(a.bytes());
                }
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let k = Kpa::default();
        let at = ("COM9".to_string(), 38400);
        k.set_port(Some((&at.0, at.1)));
        let mut f = Fake { answers: "\u{1}x;?;".bytes().collect(), got: String::new(), off: true };
        let ctx = egui::Context::default();
        let seen = k.clone();
        // (ends when the port is taken away)
        let t = thread::spawn(move || {
            let until = |what: &dyn Fn(&AmpView) -> bool| {
                let t = Instant::now();
                while t.elapsed() < Duration::from_secs(6) && !what(&seen.view()) {
                    thread::sleep(Duration::from_millis(5));
                }
                seen.view()
            };
            let none = until(&|v| v.status.contains("No answer"));
            seen.set_port(None);
            none
        });
        k.session(&at, &mut f, &AtomicBool::new(true), &ctx);
        let v = t.join().unwrap();
        assert!(!v.on && v.status.contains("No answer"), "rubbish is no answer: {:?}", v);
        assert!(!f.got.contains(['P', 'D']), "{}", f.got);
        f.off = false;
        f.answers.clear();
        k.set_port(Some((&at.0, at.1)));
        k.0.lock().unwrap().queue.push("^OS1;");
        let seen = k.clone();
        let t = thread::spawn(move || {
            let until = |what: &dyn Fn(&AmpView) -> bool| {
                let t = Instant::now();
                while t.elapsed() < Duration::from_secs(6) && !what(&seen.view()) {
                    thread::sleep(Duration::from_millis(5));
                }
                seen.view()
            };
            let on = until(&|v| v.operate && v.temp_c == Some(31));
            let off = until(&|v| !v.on);
            seen.set_port(None);
            (on, off)
        });
        k.session(&at, &mut f, &AtomicBool::new(true), &ctx);
        let (v, off) = t.join().unwrap();
        assert!(v.on && v.operate && v.temp_c == Some(31) && v.status == "Connected on COM9 at 38400", "{:?}", v);
        // It went silent: nothing of it is shown any more
        assert!(!off.on && !off.operate && off.temp_c.is_none());
    }

    /// Off and on again: one P for a click, only to a boot loader that has said who it is
    #[test]
    fn turns_on_and_off() {
        #[derive(Default)]
        struct Amp {
            on: bool,
            deaf: bool,
            /// Off, and got an I
            mute: bool,
            out: std::collections::VecDeque<u8>,
            line: String,
            got: Arc<Mutex<String>>,
            front: Arc<AtomicBool>,
        }
        impl Read for Amp {
            fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
                let Some(c) = self.out.pop_front() else {
                    thread::sleep(Duration::from_millis(2));
                    return Err(ErrorKind::TimedOut.into());
                };
                b[0] = c;
                Ok(1)
            }
        }
        impl Write for Amp {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                for (i, &c) in b.iter().enumerate() {
                    if i == b.len() / 2 && self.front.swap(false, Ordering::SeqCst) {
                        self.on = false;
                    }
                    self.got.lock().unwrap().push(c as char);
                    if self.deaf {
                        continue;
                    }
                    if !self.on {
                        match c {
                            b'P' => (self.on, self.mute) = (true, false),
                            b'I' => self.mute = true,
                            // Sent back as it came
                            _ if !self.mute => self.out.push_back(c),
                            _ => {}
                        }
                        continue;
                    }
                    self.line.push(c as char);
                    if c == b';' {
                        match std::mem::take(&mut self.line).as_str() {
                            "^OS;" => self.out.extend(b"^OS0;"),
                            "^WS;" => self.out.extend(b"^WS000 000;"),
                            "^ON;" => self.out.extend(b"^ON1;"),
                            "^ON0;" => self.on = false,
                            _ => {}
                        }
                    }
                }
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let got = Arc::new(Mutex::new(String::new()));
        let front = Arc::new(AtomicBool::new(false));
        let run = |deaf: bool| {
            let k = Kpa::default();
            let at = ("COM9".to_string(), 38400);
            k.set_port(Some((&at.0, at.1)));
            let mut amp = Amp { deaf, got: got.clone(), front: front.clone(), ..Default::default() };
            let k2 = k.clone();
            let t = thread::spawn(move || k2.session(&at, &mut amp, &AtomicBool::new(true), &egui::Context::default()));
            (k, t)
        };
        let until = |k: &Kpa, what: &dyn Fn(&AmpView) -> bool| {
            let t = Instant::now();
            while !what(&k.view()) {
                assert!(t.elapsed() < Duration::from_secs(8), "{:?}", k.view());
                thread::sleep(Duration::from_millis(5));
            }
        };
        let ps = || got.lock().unwrap().matches('P').count();
        // Nothing answers: a click sends nothing
        let (k, t) = run(true);
        until(&k, &|v| v.status.contains("No answer"));
        k.ask(Ask::PowerOn, false);
        thread::sleep(Duration::from_millis(100));
        assert!(ps() == 0 && !k.view().off && !k.view().may_on);
        k.set_port(None);
        t.join().unwrap();

        let (k, t) = run(false);
        until(&k, &|v| v.off);
        assert_eq!(ps(), 0, "never by itself");
        // (two quick clicks are one)
        k.ask(Ask::PowerOn, false);
        k.ask(Ask::PowerOn, false);
        until(&k, &|v| v.on);
        k.ask(Ask::PowerOn, false);
        // Off: standby at once, and off only when nothing is transmitted
        let (rx, tx) = (RigNow { connected: true, tx: false, band: Some(5) }, RigNow { connected: true, tx: true, band: Some(5) });
        k.ask(Ask::PowerOff, false);
        thread::sleep(LOOK + Duration::from_millis(50));
        k.serve(tx, || true);
        thread::sleep(Duration::from_millis(100));
        assert!(got.lock().unwrap().contains("^OS0;") && !got.lock().unwrap().contains("^ON0;"));
        k.serve(rx, || true);
        until(&k, &|v| v.off && !v.on);
        for _ in 0..60 {
            thread::sleep(Duration::from_millis(50));
            assert!(k.view().off, "it stays known as off, and stays off");
        }
        assert_eq!(ps(), 1);
        // ... and on again
        k.ask(Ask::PowerOn, false);
        until(&k, &|v| v.on);
        assert_eq!(ps(), 2);
        assert!(!got.lock().unwrap().contains('D'));
        // Switched off at its own button, in the middle of the questions
        front.store(true, Ordering::SeqCst);
        until(&k, &|v| !v.on && v.may_on);
        k.ask(Ask::PowerOn, false);
        until(&k, &|v| v.on);
        k.set_port(None);
        t.join().unwrap();
    }
}
