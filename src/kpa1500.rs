//! Elecraft KPA1500: amplifier and antenna tuner, by USB (its Host PC port) or the network.
//!
//! When it goes to operate, and what puts it in standby, is kpa500.rs's: the two share that.
//! Here is how to talk to this one, from Elecraft's "KPA1500 Programming Reference" (3.02).
//! NOT YET TRIED ON A REAL AMPLIFIER.
//!
//! What differs from the KPA500:
//! - `^I;` is answered with its name, and `^ON;` with `^ON1;` or `^ON0;`, also while its main
//!   supplies are off. So it says itself that it is off, and `^ON1;` turns it on. Asleep it may
//!   miss the first characters: a few ';' go first.
//! - Its power has four digits, its amperes no tenths, and its faults are hexadecimal.
//! - There is no flow control: one question at a time, the next after its answer.
//! - Over the network it takes one TCP client (port 1500).
//! - `^FT;` starts a full search of the tuner. That does not key the radio: the operator does.

use super::{Kpa, Kind, State, Tuner, FAST, QUIET, SILENT, SLOW, STARTS};
use eframe::egui;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

pub const RATES: [u32; 7] = [230400, 115200, 57600, 38400, 19200, 9600, 4800];
pub const TCP_PORT: u16 = 1500;
/// Asked one after the other, one with each round of operate, power and volts
const SLOW_ASKS: [&str; 7] = ["^FL;", "^TM;", "^BN;", "^AN;", "^AM;", "^AI;", "^ON;"];
/// An answer that takes longer than this is not coming: on with the next question
const ANSWERS: Duration = Duration::from_millis(400);

/// What its fault numbers mean, by the Programming Reference
pub fn fault_text(code: u8) -> &'static str {
    match code {
        0x10 => "it restarted by itself (watchdog)",
        0x20 => "too much current in the final stage",
        0x40 => "too hot: it clears when it has cooled",
        0x60 => "too much drive",
        0x61 => "gain too low",
        0x70 => "frequency it does not amplify",
        0x80..=0x85 => "a supply voltage is out of range",
        0x90 => "too much reflected power",
        0x91 => "SWR very high: is the antenna connected?",
        0x92 => "the tuner found no match",
        0xB0 => "too much heat to get rid of",
        0xC0 => "too much output power",
        0xC1 => "too much power for this tuner setting",
        0xF0 => "gain too high",
        _ => "its own display says what it is",
    }
}

/// TCP: the address as typed, and its port
pub fn connect(host: &str, port: u16) -> std::io::Result<TcpStream> {
    let mut last = std::io::Error::new(ErrorKind::NotFound, "no such address");
    for a in (host.trim(), port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&a, Duration::from_secs(3)) {
            Ok(s) => {
                s.set_nodelay(true)?;
                s.set_read_timeout(Some(Duration::from_millis(20)))?;
                s.set_write_timeout(Some(Duration::from_secs(2)))?;
                return Ok(s);
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

impl State {
    /// One answer of a KPA1500, without its ';'
    pub(super) fn line_1500(&mut self, s: &str) {
        let s = s.trim();
        let Some((what, v)) = s.strip_prefix('^').and_then(|t| t.split_at_checked(2)) else { return };
        let num = |t: &str| t.trim().parse::<u16>().ok();
        let w = &mut self.view;
        let t = w.tuner.get_or_insert_with(Tuner::default);
        match what {
            "OS" | "BN" | "WS" | "TM" => self.line(s),
            "VI" => {
                if let Some((u, i)) = v.split_once(' ').and_then(|(a, b)| Some((num(a)?, num(b)?))) {
                    (w.volts, w.amps) = (u as f32 / 10.0, i as f32);
                }
            }
            "FL" => {
                if let Ok(n) = u8::from_str_radix(v.trim(), 16) {
                    w.fault = n;
                }
            }
            "AN" => t.antenna = num(v).map(|n| n.min(99) as u8).or(t.antenna),
            // (also with the band and antenna in front)
            "AM" if v.ends_with('I') => t.inline = Some(true),
            "AM" if v.ends_with('B') => t.inline = Some(false),
            "AI" => t.matching = num(v).map(|n| n == 1).or(t.matching),
            "TP" => t.tuning = num(v) == Some(1),
            // (the search is over; its start is not reported)
            "FT" => t.tuning = false,
            _ => {}
        }
    }
}

impl Kpa {
    /// Talk to a KPA1500 until the port changes or fails.
    pub(super) fn session_1500(&self, at: &(String, u32), kind: Kind, p: &mut (impl Read + Write + ?Sized), running: &AtomicBool, ctx: &egui::Context) {
        let net = kind == Kind::Net1500;
        let mut heard = Instant::now();
        let (mut fast, mut slow) = (Instant::now() - FAST, Instant::now() - SLOW);
        let mut next = 0;
        let mut text = String::new();
        let mut buf = [0u8; 256];
        // The questions of this round still to go, and the one that waits for its answer
        let mut round: Vec<&'static str> = Vec::new();
        let mut asked: Option<(&'static str, Instant)> = None;
        // It has said that it is a KPA1500
        let mut known = false;
        // Switched off from here, just now
        let mut left: Option<Instant> = None;
        while running.load(Ordering::SeqCst) {
            let mut out = String::new();
            {
                let mut st = self.0.lock().unwrap();
                if st.port.as_ref() != Some(at) || st.kind != kind {
                    return;
                }
                if heard.elapsed() >= SILENT {
                    heard = Instant::now();
                    let status = if st.starting.is_some_and(|t| t.elapsed() < STARTS) {
                        "The amplifier is starting".to_string()
                    } else if net {
                        format!("Connected to {}, but nothing answers there", at.0)
                    } else {
                        format!("No answer on {} at {}: is the amplifier plugged in, and its Host PC speed the same?", at.0, at.1)
                    };
                    text.clear();
                    (asked, known) = (None, false);
                    if st.view.status != status || st.view.on || st.view.off {
                        st.gone(status);
                        ctx.request_repaint();
                    }
                }
                if st.starting.is_some_and(|t| t.elapsed() >= STARTS) {
                    st.starting = None;
                    st.say("ON: the amplifier has not come on");
                    st.view.may_on = st.view.off;
                }
                if std::mem::take(&mut st.power_on) && st.view.may_on {
                    st.starting = Some(Instant::now());
                    (st.view.off, st.view.may_on) = (false, false);
                    st.view.status = "The amplifier is starting".into();
                    left = None;
                    out.push_str(";;;^ON1;");
                    slow = Instant::now();
                }
                if !st.view.on {
                    st.queue.clear();
                    round.clear();
                }
                // What it is told to do goes at once: it has no answers
                for o in std::mem::take(&mut st.queue) {
                    out.push_str(o);
                    if o == "^ON0;" {
                        st.gone("The amplifier is switching off".into());
                        left = Some(Instant::now());
                        slow = Instant::now() + QUIET;
                    } else {
                        // ... so it is asked at once what came of it
                        round.clear();
                        fast = Instant::now() - FAST;
                    }
                }
                if asked.is_some_and(|a| a.1.elapsed() >= ANSWERS) {
                    asked = None;
                }
                if asked.is_none() {
                    if st.view.on && round.is_empty() && fast.elapsed() >= FAST {
                        fast = Instant::now();
                        round = vec!["^VI;", "^WS;", "^OS;"]; // (from the end)
                        if st.view.tuner.as_ref().is_some_and(|t| t.tuning) {
                            round.insert(0, "^TP;");
                        }
                        if slow.elapsed() >= SLOW / 2 {
                            slow = Instant::now();
                            round.insert(0, SLOW_ASKS[next % SLOW_ASKS.len()]);
                            next += 1;
                        }
                    }
                    if !st.view.on && slow.elapsed() >= SLOW {
                        slow = Instant::now();
                        // (asleep, it may miss the first characters)
                        out.push_str(";;;");
                        round = vec![if known { "^ON;" } else { "^I;" }];
                    }
                    if let Some(q) = round.pop() {
                        out.push_str(q);
                        asked = Some((q, Instant::now()));
                    }
                }
            }
            let mut failed = !out.is_empty() && p.write_all(out.as_bytes()).and_then(|_| p.flush()).is_err();
            match p.read(&mut buf) {
                // (the other end of a network link has closed it)
                Ok(0) if net => failed = true,
                Ok(0) => thread::sleep(Duration::from_millis(10)),
                Ok(n) => text.extend(buf[..n].iter().filter(|b| b.is_ascii()).map(|&b| b as char)),
                Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                Err(_) => failed = true,
            }
            let mut st = self.0.lock().unwrap();
            if st.port.as_ref() != Some(at) || st.kind != kind {
                return; // (what came belongs to the one before)
            }
            if failed {
                st.gone(if net {
                    format!("{} closed the connection: another program may have it (KPA1500 Utility?)", at.0)
                } else {
                    format!("Lost {}", at.0)
                });
                drop(st);
                ctx.request_repaint();
                thread::sleep(Duration::from_secs(2));
                return;
            }
            let was = st.view.clone();
            while let Some(i) = text.find(';') {
                let s = text[..i].trim().to_string();
                text.drain(..=i);
                if s.is_empty() {
                    continue; // (the answer to a bare ';')
                }
                if asked.is_some_and(|a| s.get(..3) == a.0.get(..3) || (a.0 == "^I;" && s.to_uppercase().contains("KPA"))) {
                    asked = None;
                }
                match s.as_str() {
                    "^KPA1500" => {
                        known = true;
                        heard = Instant::now();
                        slow = Instant::now() - SLOW;
                    }
                    "^kpa1500" => {
                        heard = Instant::now();
                        st.gone("The KPA1500 is in its boot loader: load its firmware with KPA1500 Utility".into());
                    }
                    s if s.to_uppercase().contains("KPA500") => {
                        heard = Instant::now();
                        st.gone("That is a KPA500: tick that one in Setup".into());
                    }
                    // Nothing counts from what has not said its name: another device may be there
                    _ if !known => {}
                    "^ON0" => {
                        heard = Instant::now();
                        if st.starting.is_none() && !st.view.off {
                            st.gone(if kind == Kind::Sim1500 { "SIMULATION: the amplifier is off" } else { "The amplifier is off" }.into());
                            (st.view.off, st.view.may_on) = (true, true);
                        }
                    }
                    "^ON1" => {
                        heard = Instant::now();
                        if !st.view.on && left.is_none_or(|t| t.elapsed() >= QUIET * 2) {
                            left = None;
                            st.starting = None;
                            st.view.on = true;
                            (st.view.off, st.view.may_on) = (false, false);
                            st.view.status = match kind {
                                Kind::Net1500 => format!("Connected to {}", at.0),
                                Kind::Sim1500 => "SIMULATION: there is no real amplifier here".into(),
                                _ => format!("Connected on {} at {}", at.0, at.1),
                            };
                        }
                    }
                    s if s.starts_with('^') && st.view.on => {
                        heard = Instant::now();
                        st.line_1500(s);
                    }
                    _ => {}
                }
            }
            if text.len() > 200 {
                text.clear();
            }
            if st.view != was {
                ctx.request_repaint();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::*;
    use crate::station::RigNow;
    use std::net::TcpListener;
    use std::sync::mpsc;

    #[test]
    fn answers() {
        let k = Kpa::default();
        k.pretend_1500(&["^OS1", "^WS1204 014", "^TM054", "^VI513 061", "^BN05", "^FL00", "^AN2", "^AMI", "^AI1", "^TP1", "^WSx", "^", "rubbish"]);
        let v = k.view();
        assert!(v.on && v.operate && v.fault == 0 && v.kind == Model::Kpa1500);
        assert_eq!((v.watts, v.swr, v.temp_c, v.band), (1204, 1.4, Some(54), Some(5)));
        assert_eq!((v.volts, v.amps), (51.3, 61.0));
        assert_eq!(v.tuner, Some(Tuner { antenna: Some(2), inline: Some(true), matching: Some(true), tuning: true, note: String::new() }));
        k.pretend_1500(&["^FT", "^FLC1", "^AM0512B", "^AN12", "^AI0"]);
        let v = k.view();
        assert!(v.fault == 0xC1 && fault_text(v.fault).contains("tuner setting"));
        assert_eq!(v.tuner, Some(Tuner { antenna: Some(12), inline: Some(false), matching: Some(false), tuning: false, note: String::new() }));
        // A KPA500's own reading is as it was
        let k = Kpa::default();
        k.pretend(&["^FL12", "^VI612 103"]);
        assert!(k.view().fault == 12 && k.view().amps == 10.3 && k.view().tuner.is_none());
    }

    /// Relays only while the radio receives; to stop a search needs no waiting
    #[test]
    fn the_tuner_waits_for_receive() {
        let k = Kpa::default();
        let rx = RigNow { connected: true, tx: false, band: Some(5) };
        let tx = RigNow { tx: true, ..rx };
        let later = || k.0.lock().unwrap().relays.as_mut().unwrap().1 -= LOOK;
        k.ask(Ask::Antenna(2), false);
        assert!(!k.is_holding(), "it does not answer");
        k.pretend_1500(&["^OS1", "^FL00", "^AN1"]);
        k.ask(Ask::Antenna(2), false);
        k.serve_tuner(rx, || true);
        assert!(k.sent().is_empty() && k.is_holding(), "the radio is asked first");
        later();
        k.serve_tuner(tx, || true);
        k.serve_tuner(rx, || false);
        k.pretend_1500(&["^WS0900 011"]);
        k.serve_tuner(rx, || true);
        assert!(k.sent().is_empty() && k.view().tuner.unwrap().note.contains("waits"));
        k.pretend_1500(&["^WS0000 000"]);
        k.serve_tuner(rx, || true);
        assert_eq!(k.sent(), "^AN2;");
        assert!(!k.is_holding() && k.view().operate, "operate is not touched");
        for (ask, sent) in [(Ask::Inline(true), "^AMI;"), (Ask::Inline(false), "^AMB;"), (Ask::Tune(true), "^FT;")] {
            k.ask(ask, false);
            later();
            k.serve_tuner(rx, || true);
            assert_eq!(k.sent(), sent);
        }
        assert!(k.view().tuner.unwrap().tuning);
        k.ask(Ask::Tune(false), false);
        assert_eq!(k.sent(), "^FE;");
        // Too long a wait, and a KPA500, which has no tuner
        k.ask(Ask::Tune(true), false);
        k.0.lock().unwrap().relays.as_mut().unwrap().1 -= ASK_LASTS;
        k.serve_tuner(tx, || true);
        assert!(!k.is_holding() && k.sent().is_empty());
        let k = Kpa::default();
        k.pretend(&["^OS0", "^FL00"]);
        k.ask(Ask::Tune(true), false);
        assert!(!k.is_holding() && k.sent().is_empty());
    }

    /// Setup's Simulation goes through all of it, by the same commands
    #[test]
    fn the_simulation() {
        let k = Kpa::default();
        k.set_link(Kind::Sim1500, Some(("simulation", 0)));
        let running = Arc::new(AtomicBool::new(true));
        k.start(Arc::clone(&running), egui::Context::default());
        let rx = RigNow { connected: true, tx: false, band: Some(5) };
        let until = |rig: RigNow, what: &dyn Fn(&AmpView) -> bool| {
            let t = Instant::now();
            while !what(&k.view()) {
                assert!(t.elapsed() < Duration::from_secs(12), "{:?}", k.view());
                k.sim_feed(rig.tx, 40.0);
                k.serve_tuner(rig, || true);
                k.serve(rig, || true);
                thread::sleep(Duration::from_millis(5));
            }
        };
        until(rx, &|v| v.off && v.simulated);
        k.ask(Ask::PowerOn, false);
        until(rx, &|v| v.on && v.simulated && v.status.contains("SIMULATION"));
        k.ask(Ask::Operate, false);
        until(rx, &|v| v.operate);
        let tx = RigNow { tx: true, ..rx };
        until(tx, &|v| v.watts == 1280 && v.swr == 1.3);
        until(rx, &|v| v.watts == 0);
        k.ask(Ask::Antenna(2), false);
        until(rx, &|v| v.tuner.as_ref().unwrap().antenna == Some(2));
        k.ask(Ask::Tune(true), false);
        until(rx, &|v| v.tuner.as_ref().unwrap().tuning && v.tuner.as_ref().unwrap().note.is_empty());
        until(tx, &|v| !v.tuner.as_ref().unwrap().tuning);
        k.sim_fault(0x91);
        until(rx, &|v| v.fault == 0x91 && !v.operate);
        k.ask(Ask::ClearFault, false);
        until(rx, &|v| v.fault == 0);
        // The real one again: nothing of this is left
        k.set_link(Kind::Com1500, None);
        assert!(!k.view().simulated && !k.view().on);
        running.store(false, Ordering::SeqCst);
    }

    /// Over a real TCP link to a stand-in: found switched off, turned on, used, off again
    #[test]
    fn over_the_network() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, got) = mpsc::channel::<String>();
        thread::spawn(move || {
            let (mut on, mut os) = (false, 0);
            while let Ok((mut s, _)) = listener.accept() {
                let mut line = Vec::new();
                let mut b = [0u8; 1];
                // (one question at a time, or it says so)
                while matches!(s.read(&mut b), Ok(1)) {
                    if b[0] != b';' {
                        line.push(b[0]);
                        continue;
                    }
                    let c = String::from_utf8(std::mem::take(&mut line)).unwrap();
                    let a = match (c.as_str(), on) {
                        ("", _) => ";".into(),
                        ("^I", _) => "^KPA1500;".into(),
                        ("^ON", _) => format!("^ON{};", on as u8),
                        ("^ON1", _) => {
                            on = true;
                            String::new()
                        }
                        ("^ON0", _) => {
                            (on, os) = (false, 0);
                            String::new()
                        }
                        (_, false) => String::new(),
                        ("^OS0" | "^OS1", _) => {
                            os = c.as_bytes()[3] - b'0';
                            String::new()
                        }
                        ("^OS", _) => format!("^OS{};", os),
                        ("^WS", _) => "^WS0000 010;".into(),
                        ("^VI", _) => "^VI530 001;".into(),
                        ("^FL", _) => "^FL00;".into(),
                        ("^TM", _) => "^TM031;".into(),
                        ("^AN", _) => "^AN1;".into(),
                        ("^AM", _) => "^AMI;".into(),
                        ("^AI", _) => "^AI1;".into(),
                        ("^BN", _) => "^BN05;".into(),
                        _ => String::new(),
                    };
                    let _ = tx.send(c);
                    s.write_all(a.as_bytes()).unwrap();
                }
            }
        });
        let k = Kpa::default();
        k.set_link(Kind::Net1500, Some(("127.0.0.1", port as u32)));
        let running = Arc::new(AtomicBool::new(true));
        k.start(Arc::clone(&running), egui::Context::default());
        let until = |what: &dyn Fn(&AmpView) -> bool| {
            let t = Instant::now();
            while !what(&k.view()) {
                assert!(t.elapsed() < Duration::from_secs(10), "{:?}", k.view());
                thread::sleep(Duration::from_millis(5));
            }
        };
        let seen = || got.try_iter().collect::<Vec<_>>();
        until(&|v| v.off && v.may_on && v.status == "The amplifier is off");
        thread::sleep(Duration::from_millis(600));
        assert!(!seen().contains(&"^ON1".to_string()), "never by itself");
        k.ask(Ask::PowerOn, false);
        until(&|v| v.on && v.temp_c == Some(31) && v.tuner.as_ref().is_some_and(|t| t.antenna == Some(1) && t.inline == Some(true)));
        assert_eq!(seen().iter().filter(|c| *c == "^ON1").count(), 1);
        let rx = RigNow { connected: true, tx: false, band: Some(5) };
        k.ask(Ask::Operate, false);
        thread::sleep(LOOK + Duration::from_millis(20));
        k.serve(rx, || true);
        until(&|v| v.operate);
        k.ask(Ask::PowerOff, false);
        thread::sleep(LOOK + Duration::from_millis(20));
        until(&|v| {
            k.serve(rx, || true);
            v.off && !v.on
        });
        let s = seen();
        let find = |c: &str| s.iter().position(|x| x == c).unwrap();
        assert!(find("^OS1") < find("^OS0") && find("^OS0") < find("^ON0"), "standby first: {:?}", s);
        running.store(false, Ordering::SeqCst);
    }
}
