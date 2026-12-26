//! A pretend KPA1500 inside the program (Setup's "Simulation"), to see and try its window without
//! one. It is spoken to with the real one's commands; nothing goes to a port or the network. It
//! "amplifies" while the radio transmits.

use super::Kpa;
use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::thread;
use std::time::{Duration, Instant};

/// What it is told from outside: the radio's state, and a fault to show
#[derive(Default, Clone, Copy)]
pub struct Feed {
    pub tx: bool,
    pub drive: f32,
    pub fault: Option<u8>,
}

const STARTS: Duration = Duration::from_secs(2);
/// A search ends after the radio has been keyed this long
const SEARCH: Duration = Duration::from_secs(4);

pub struct Sim {
    outside: Kpa,
    line: String,
    out: VecDeque<u8>,
    on: bool,
    starts: Option<Instant>,
    oper: bool,
    fault: u8,
    antenna: u8,
    inline: bool,
    tuning: bool,
    keyed: Option<Instant>,
}

impl Sim {
    pub fn new(outside: Kpa) -> Self {
        Sim {
            outside,
            line: String::new(),
            out: VecDeque::new(),
            on: false,
            starts: None,
            oper: false,
            fault: 0,
            antenna: 1,
            inline: true,
            tuning: false,
            keyed: None,
        }
    }

    /// One command, without its ';'
    fn command(&mut self, c: &str) {
        let feed = {
            let mut st = self.outside.0.lock().unwrap();
            let f = st.sim;
            st.sim.fault = None;
            f
        };
        if self.starts.is_some_and(|t| t.elapsed() >= STARTS) {
            (self.on, self.starts) = (true, None);
        }
        if let Some(f) = feed.fault.filter(|_| self.on) {
            (self.fault, self.oper, self.tuning) = (f, false, false);
        }
        let keyed = feed.tx.then(|| *self.keyed.get_or_insert_with(Instant::now));
        self.keyed = keyed;
        if self.tuning && keyed.is_some_and(|t| t.elapsed() >= SEARCH) {
            self.tuning = false;
        }
        // (about 15 dB of gain)
        let watts = if self.on && self.oper && feed.tx && !self.tuning { (feed.drive * 32.0).min(1600.0) } else { 0.0 };
        let answer = match (c, self.on) {
            ("", _) => ";".to_string(),
            ("^I", _) => "^KPA1500;".into(),
            ("^ON", _) => format!("^ON{};", self.on as u8),
            ("^ON1", false) => {
                self.starts.get_or_insert_with(Instant::now);
                return;
            }
            ("^ON0", _) => {
                (self.on, self.oper, self.tuning) = (false, false, false);
                return;
            }
            (_, false) => return,
            ("^OS0" | "^OS1", _) => {
                self.oper = c == "^OS1";
                return;
            }
            ("^FLC", _) => {
                self.fault = 0;
                return;
            }
            ("^FT", _) => {
                (self.tuning, self.keyed) = (true, None);
                return;
            }
            ("^FE", _) => {
                self.tuning = false;
                "^FT;".into()
            }
            ("^AMI" | "^AMB", _) => {
                self.inline = c == "^AMI";
                return;
            }
            ("^AN1" | "^AN2", _) => {
                self.antenna = c.as_bytes()[3] - b'0';
                return;
            }
            ("^OS", _) => format!("^OS{};", self.oper as u8),
            ("^WS", _) => format!("^WS{:04.0} {:03};", watts, if watts > 0.0 { 13 } else { 0 }),
            ("^VI", _) => if watts > 0.0 { "^VI513 061;".into() } else { "^VI530 001;".into() },
            ("^TM", _) => "^TM041;".into(),
            ("^FL", _) => format!("^FL{:02X};", self.fault),
            ("^AN", _) => format!("^AN{};", self.antenna),
            ("^AM", _) => format!("^AM{};", if self.inline { 'I' } else { 'B' }),
            ("^AI", _) => format!("^AI{};", self.inline as u8),
            ("^TP", _) => format!("^TP{};", self.tuning as u8),
            _ => return,
        };
        self.out.extend(answer.bytes());
    }
}

impl Read for Sim {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        if self.out.is_empty() {
            thread::sleep(Duration::from_millis(10));
            return Err(ErrorKind::TimedOut.into());
        }
        let n = b.len().min(self.out.len());
        b.iter_mut().zip(self.out.drain(..n)).for_each(|(x, y)| *x = y);
        Ok(n)
    }
}

impl Write for Sim {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        for &c in b {
            if c == b';' {
                let line = std::mem::take(&mut self.line);
                self.command(&line);
            } else {
                self.line.push(c as char);
            }
        }
        Ok(b.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
