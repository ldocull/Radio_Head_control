//! Is a country needed? N3FJP's own log answers (its API: COUNTRYLISTLOOKUP gives a call's
//! country, ATNO that country's status on a band and mode).
//!
//! The screens ask `call_status` / `entity_status` every frame and get what is known so far.
//! What is not known goes in a queue, from which the N3FJP link (n3fjp.rs) sends one question at
//! a time and waits for its answer, so that N3FJP is not kept busy. Answers are kept: one per
//! call, and one per country, band and kind of mode until a contact is logged or edited.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// Give up on a question after this
const ANSWER_WITHIN: Duration = Duration::from_secs(3);
/// and do not ask it again for this long
const ASK_AGAIN: Duration = Duration::from_secs(120);
/// Ask a known status again after this (a confirmation may have come in)
const KEEP: Duration = Duration::from_secs(3600);
/// This many questions without a single answer: this N3FJP does not know them
const GIVE_UP: u8 = 5;
const QUEUE: usize = 200;

/// N3FJP's ATNO answer
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Not in the log at all
    New,
    /// Worked, elsewhere than on this band and mode; not confirmed
    Worked,
    /// Confirmed elsewhere, not worked on this band and mode
    Confirmed,
    /// Worked on this band and mode, not confirmed anywhere
    WorkedHere,
    /// Worked on this band and mode, confirmed only elsewhere
    ConfirmedElse,
    /// Confirmed on this band and mode
    Done,
}

impl Status {
    fn parse(code: &str) -> Option<Status> {
        Some(match code.trim().to_ascii_uppercase().as_str() {
            "ATNO" => Status::New,
            "OW" => Status::Worked,
            "OC" => Status::Confirmed,
            "OWBMW" => Status::WorkedHere,
            "OCBMW" => Status::ConfirmedElse,
            "BMC" => Status::Done,
            _ => return None,
        })
    }

    /// For the hover texts
    pub fn text(self) -> &'static str {
        match self {
            Status::New => "NEW COUNTRY, not in your log",
            Status::Worked => "Country worked, not confirmed; new on this band and mode",
            Status::Confirmed => "Country confirmed; new on this band and mode",
            Status::WorkedHere => "Country worked on this band and mode, not confirmed",
            Status::ConfirmedElse => "Country confirmed; not yet on this band and mode",
            Status::Done => "Country confirmed on this band and mode",
        }
    }
}

/// How a needed country is marked
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    /// Not in the log at all: red
    New,
    /// Needed in another way, as chosen in the settings: yellow
    Needed,
}

/// Which countries count as needed (`AppConfig::needed_alert`)
pub const ALERTS: [&str; 5] = [
    "Off",
    "New country",
    "New country, or new on the band and mode",
    "New country, or not confirmed",
    "New country, or not confirmed on the band and mode",
];

pub fn mark(alert: u8, s: Status) -> Option<Mark> {
    use Status::*;
    if alert == 0 {
        return None;
    }
    if s == New {
        return Some(Mark::New);
    }
    let needed = match alert {
        2 => matches!(s, Worked | Confirmed),
        3 => matches!(s, Worked | WorkedHere),
        4 => s != Done,
        _ => false,
    };
    needed.then_some(Mark::Needed)
}

/// A country as N3FJP names it, by its ADIF number where there is one
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Entity {
    pub country: String,
    pub dxcc: String,
}

impl Entity {
    /// None without a name or number
    pub fn new(country: &str, dxcc: &str) -> Option<Entity> {
        let dxcc = dxcc.trim().trim_start_matches('0');
        let e = Entity {
            country: country.trim().to_string(),
            dxcc: if dxcc.chars().all(|c| c.is_ascii_digit()) { dxcc.to_string() } else { String::new() },
        };
        (!e.country.is_empty() || !e.dxcc.is_empty()).then_some(e)
    }

    fn key(&self) -> String {
        if self.dxcc.is_empty() { self.country.to_uppercase() } else { self.dxcc.clone() }
    }
}

/// The 48 states and DC (Alaska and Hawaii are countries of their own here)
const STATES: &str = " AL AR AZ CA CO CT DC DE FL GA IA ID IL IN KS KY LA MA MD ME MI MN MO MS MT NC ND NE NH NJ NM NV \
                      NY OH OK OR PA RI SC SD TN TX UT VA VT WA WI WV WY ";

/// The call to ask N3FJP about. A US call with a district and state after it ("W1AW/7OR") is in
/// the USA: N3FJP can take such an ending for a prefix (7O is Yemen) when it does not know the
/// call, as with a misspelled one.
fn to_look_up(call: &str) -> &str {
    let Some((base, end)) = call.split_once('/') else { return call };
    let b = base.as_bytes();
    let us = match b {
        [b'K' | b'N' | b'W', ..] => true,
        [b'A', b'A'..=b'L', ..] => true,
        _ => false,
    } && b.iter().any(u8::is_ascii_digit);
    let at_state = end.len() == 3 && end.as_bytes()[0].is_ascii_digit() && STATES.contains(&format!(" {} ", &end[1..]));
    if us && at_state { "W1AW" } else { call }
}

/// N3FJP's name for a band (meters)
fn band_name(hz: i64) -> Option<&'static str> {
    const NAMES: [&str; 11] = ["160", "80", "60", "40", "30", "20", "17", "15", "12", "10", "6"];
    match hz {
        144_000_000..=148_000_000 => Some("2"),
        _ => NAMES.get(crate::rigctl::band_of_hz(hz)? as usize).copied(),
    }
}

/// N3FJP counts modes as CW, phone or digital
fn mode_class(mode: &str) -> Option<&'static str> {
    Some(match mode.trim().to_ascii_uppercase().as_str() {
        "" => return None,
        "CW" | "CW-R" => "CW",
        "SSB" | "USB" | "LSB" | "AM" | "FM" | "PH" | "PHONE" => "PH",
        _ => "DIG",
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Ask {
    /// Which country is this call in
    Call(String),
    Status(Entity, &'static str, &'static str),
}

impl Ask {
    fn command(&self) -> String {
        match self {
            Ask::Call(c) => format!("<CMD><COUNTRYLISTLOOKUP><CALL>{c}</CALL></CMD>\r\n"),
            Ask::Status(e, band, mode) => {
                let who = if e.dxcc.is_empty() {
                    format!("<COUNTRYWORKED>{}</COUNTRYWORKED>", e.country)
                } else {
                    format!("<DXCC>{}</DXCC>", e.dxcc)
                };
                format!("<CMD><ATNO><BAND>{band}</BAND><MODE>{mode}</MODE>{who}</CMD>\r\n")
            }
        }
    }
}

type Place = (String, &'static str, &'static str);

#[derive(Default)]
struct Inner {
    calls: HashMap<String, Option<Entity>>,
    /// The time it was given, None: to be asked again (the old answer shows until then)
    status: HashMap<Place, (Status, Option<Instant>)>,
    queue: VecDeque<Ask>,
    waiting: Option<(Ask, Instant)>,
    failed: HashMap<Ask, Instant>,
    /// Questions without an answer since the link came up; None once there was one
    silent: Option<u8>,
    off: bool,
}

impl Inner {
    fn want(&mut self, a: Ask, first: bool) {
        if self.off
            || self.waiting.as_ref().is_some_and(|w| w.0 == a)
            || self.failed.get(&a).is_some_and(|t| t.elapsed() < ASK_AGAIN)
        {
            return;
        }
        match self.queue.iter().position(|q| *q == a) {
            Some(0) => return,
            Some(i) if first => drop(self.queue.remove(i)),
            Some(_) => return,
            None => {}
        }
        if first {
            self.queue.push_front(a);
        } else if self.queue.len() < QUEUE {
            self.queue.push_back(a);
        }
    }

    fn status_of(&mut self, e: &Entity, band: &'static str, mode: &'static str, first: bool) -> Option<Status> {
        let known = self.status.get(&(e.key(), band, mode)).copied();
        if known.map_or(true, |(_, t)| t.map_or(true, |t| t.elapsed() > KEEP)) {
            self.want(Ask::Status(e.clone(), band, mode), first);
        }
        known.map(|k| k.0)
    }
}

/// Shared between the screens (ask) and the N3FJP link (finds out)
#[derive(Clone, Default)]
pub struct Needed(Arc<Mutex<Inner>>);

impl Needed {
    /// A call's country and its status on the band of `hz` and in `mode`, as far as known yet
    pub fn call_status(&self, call: &str, hz: i64, mode: &str) -> (Option<Entity>, Option<Status>) {
        let call = to_look_up(&call.trim().to_ascii_uppercase()).to_string();
        if call.is_empty() || !call.chars().all(|c| c.is_ascii_alphanumeric() || c == '/') {
            return (None, None);
        }
        let mut s = self.0.lock().unwrap();
        let Some(e) = s.calls.get(&call).cloned() else {
            s.want(Ask::Call(call), false);
            return (None, None);
        };
        let st = match (&e, band_name(hz), mode_class(mode)) {
            (Some(e), Some(b), Some(m)) => s.status_of(e, b, m, false),
            _ => None,
        };
        (e, st)
    }

    /// The same for the country of the call in the log line: asked before the spots
    pub fn entity_status(&self, e: &Entity, hz: i64, mode: &str) -> Option<Status> {
        let (b, m) = (band_name(hz)?, mode_class(mode)?);
        self.0.lock().unwrap().status_of(e, b, m, true)
    }

    /// This N3FJP program does not answer such questions
    pub fn unanswered(&self) -> bool {
        self.0.lock().unwrap().off
    }

    // ---- the link's side ----

    /// A new connection: it may be another log or program
    pub fn restart(&self) {
        *self.0.lock().unwrap() = Inner { silent: Some(0), ..Default::default() };
    }

    /// The log changed: ask again about `country` (empty: about all)
    pub fn log_changed(&self, country: &str) {
        let mut s = self.0.lock().unwrap();
        let e = Entity::new(country, "");
        let dxcc: Vec<String> = s.calls.values().flatten().filter(|x| x.country.eq_ignore_ascii_case(country)).map(Entity::key).collect();
        for (k, v) in s.status.iter_mut() {
            if e.as_ref().map_or(true, |e| e.key() == k.0) || dxcc.contains(&k.0) || dxcc.is_empty() {
                v.1 = None;
            }
        }
    }

    /// The next question to send, if it is time for one
    pub fn next(&self) -> Option<String> {
        let mut s = self.0.lock().unwrap();
        if let Some((a, t)) = s.waiting.clone() {
            if t.elapsed() < ANSWER_WITHIN {
                return None;
            }
            s.waiting = None;
            s.failed.insert(a, Instant::now());
            if let Some(n) = s.silent.as_mut() {
                *n += 1;
                if *n >= GIVE_UP {
                    s.off = true;
                    s.queue.clear();
                }
            }
        }
        let a = s.queue.pop_front()?;
        let cmd = a.command();
        s.waiting = Some((a, Instant::now()));
        Some(cmd)
    }

    /// "CMD_NOT_FOUND" while one of ours is out: this program does not know it. True if so
    pub fn not_found(&self) -> bool {
        let mut s = self.0.lock().unwrap();
        // (only before the first answer: afterwards it is about some other command)
        if s.waiting.is_none() || s.silent.is_none() {
            return false;
        }
        s.off = true;
        s.waiting = None;
        s.queue.clear();
        true
    }

    /// COUNTRYLISTLOOKUPRESPONSE
    pub fn got_call(&self, call: &str, country: &str, dxcc: &str) {
        let call = call.trim().to_ascii_uppercase();
        let mut s = self.0.lock().unwrap();
        if matches!(&s.waiting, Some((Ask::Call(c), _)) if *c == call) {
            s.waiting = None;
            s.silent = None;
            s.calls.insert(call, Entity::new(country, dxcc));
        }
    }

    /// ATNORESPONSE. Gives the country and place if it is a new one that was not known as such
    pub fn got_status(&self, country: &str, dxcc: &str, band: &str, value: &str) -> Option<String> {
        let mut s = self.0.lock().unwrap();
        let Some((Ask::Status(e, b, m), _)) = s.waiting.clone() else { return None };
        // An answer that came too late, to the question before
        let other = |a: &str, b: &str| !a.trim().is_empty() && !b.is_empty() && !a.trim().eq_ignore_ascii_case(b);
        if other(band, b) || other(dxcc.trim_start_matches('0'), &e.dxcc) || (dxcc.trim().is_empty() && other(country, &e.country)) {
            return None;
        }
        s.waiting = None;
        s.silent = None;
        let Some(st) = Status::parse(value) else {
            s.failed.insert(Ask::Status(e, b, m), Instant::now());
            return None;
        };
        let old = s.status.insert((e.key(), b, m), (st, Some(Instant::now())));
        (st == Status::New && old.map(|o| o.0) != Some(st)).then(|| format!("{} ({b} m {m})", e.country))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HZ: i64 = 14_025_000;

    #[test]
    fn asks_country_then_status() {
        let n = Needed::default();
        n.restart();
        assert_eq!(n.call_status("5y7a", HZ, "CW"), (None, None));
        n.call_status("5Y7A", HZ, "CW");
        assert_eq!(n.next().unwrap(), "<CMD><COUNTRYLISTLOOKUP><CALL>5Y7A</CALL></CMD>\r\n");
        assert_eq!(n.next(), None); // one at a time
        n.got_call("5Y7A", "Kenya", "430");
        assert_eq!(n.call_status("5Y7A", HZ, "CW").1, None);
        assert_eq!(n.next().unwrap(), "<CMD><ATNO><BAND>20</BAND><MODE>CW</MODE><DXCC>430</DXCC></CMD>\r\n");
        // Late, for another band
        assert_eq!(n.got_status("Kenya", "", "15", "BMC"), None);
        // N3FJP's own example leaves DXCC empty
        assert_eq!(n.got_status("Kenya", "", "20", "ATNO").unwrap(), "Kenya (20 m CW)");
        assert_eq!(n.call_status("5Y7A", HZ, "CW").1, Some(Status::New));
        assert_eq!(n.next(), None);
        // Another station there needs only its country
        n.call_status("5Z4B", HZ, "CW");
        n.next();
        n.got_call("5Z4B", "Kenya", "430");
        assert_eq!(n.call_status("5Z4B", HZ, "CW").1, Some(Status::New));
        // Logged: asked again, the old answer shows meanwhile
        n.log_changed("Kenya");
        assert_eq!(n.call_status("5Z4B", HZ, "CW").1, Some(Status::New));
        assert!(n.next().unwrap().contains("ATNO"));
        n.got_status("Kenya", "430", "20", "OWBMW");
        assert_eq!(n.call_status("5Z4B", HZ, "CW").1, Some(Status::WorkedHere));
        assert_eq!(n.next(), None);
    }

    #[test]
    fn a_state_is_no_prefix() {
        for c in ["WW1AW/7OR", "W1AW/4SC", "AB2C/9WI", "KH6XX/7OR"] {
            assert_eq!(to_look_up(c), "W1AW", "{c}");
        }
        // Left as they are
        for c in ["W1AW", "W1AW/7", "W1AW/P", "W1AW/KH6", "W1AW/KL7", "7O/W1AW", "W1AW/7O", "DL1ABC/7OR", "DL/W1AW", "W1AW/7AK", "OE3TBU/P", "WALES/7OR"] {
            assert_eq!(to_look_up(c), c);
        }
    }

    #[test]
    fn the_log_line_goes_first() {
        let n = Needed::default();
        n.restart();
        for c in ["W1AW", "WR9R"] {
            n.call_status(c, HZ, "CW");
        }
        let e = Entity::new("Guyana", "").unwrap();
        assert_eq!(n.entity_status(&e, HZ, "FT8"), None);
        assert_eq!(n.next().unwrap(), "<CMD><ATNO><BAND>20</BAND><MODE>DIG</MODE><COUNTRYWORKED>Guyana</COUNTRYWORKED></CMD>\r\n");
    }

    #[test]
    fn a_program_that_does_not_know_it_is_left_alone() {
        let n = Needed::default();
        n.restart();
        n.call_status("W1AW", HZ, "CW");
        assert!(!n.not_found());
        n.next();
        assert!(n.not_found() && n.unanswered());
        n.call_status("WR9R", HZ, "CW");
        assert_eq!(n.next(), None);
    }

    #[test]
    fn what_counts_as_needed() {
        use Status::*;
        let all = [New, Worked, Confirmed, WorkedHere, ConfirmedElse, Done];
        let marks = |a: u8| all.map(|s| match mark(a, s) { Some(Mark::New) => 'N', Some(Mark::Needed) => 'n', None => '-' }).iter().collect::<String>();
        assert_eq!([0, 1, 2, 3, 4].map(marks), ["------", "N-----", "Nnn---", "Nn-n--", "Nnnnn-"]);
        for (c, s) in ["ATNO", "OW", "OC", "OWBMW", "OCBMW", "BMC"].iter().zip(all) {
            assert_eq!(Status::parse(c), Some(s));
        }
        // Not a country
        assert_eq!(Entity::new(" ", "0"), None);
    }
}
