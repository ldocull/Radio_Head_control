//! The radio on another PC in the house: this program at the radio (the base) and the same
//! program on a laptop (the remote), joined by one TCP connection.
//!
//! The base keeps the radio's COM port, its scope and everything else. It sends the remote the
//! radio's state (`RigState`) whenever it changes, and the finished spectrum, cut to what the
//! remote has on screen. The remote sends CAT commands, which join the base's own queue.
//!
//! The radio's received sound goes by UDP, uncompressed, when the remote wants it: the remote
//! knocks on the base's port (the same number as the TCP one) with a token only the two know,
//! which also opens its own firewall, and the base answers to where the knock came from. A
//! Each packet also carries a copy of an earlier one, so a lost one seldom shows.
//!
//! Transmitting (only when the base allows it): the remote does not
//! send the radio a command to key. It says what it wants keyed, and says so again ten times a
//! second, by TCP and UDP. `Guard`, in a thread of its own at the base, starts it, and puts the
//! radio back to receive when it has not heard that for half a second, when the connection
//! ends, or after a time limit. Then nothing is keyed until the remote has let go and asks
//! again. Voice and data go with the remote's own sound, by UDP the other way, played on the
//! sound output that feeds the radio; without that sound the base unkeys too. Every other
//! command must be one that `allowed` knows, whatever the other end sends.
//!
//! The password is never sent: each end proves it knows it by an HMAC over two random
//! numbers. What follows is not encrypted, and the base answers private (home network)
//! addresses only.
//!
//! The logger at the base is at hand at the remote as if it ran there: the remote listens on
//! N3FJP's port, and on the one WSJT-X reports to, on its own localhost only, and what comes
//! goes through this same connection to the N3FJP the base uses, and back (`Pipes`).
//!
//! On the wire: length (u32, big endian) of what follows, a kind byte, then JSON (`MSG`) or a
//! packed spectrum (`SPECTRUM`), or the logger's bytes (`PIPE`, `WSJTX`).

use crate::audio::{self, Player};
use crate::comms::{CatTarget, RigState, SerialCmd};
use crate::config::Radio;
use crate::iq::{self, Spectrum};
use crate::kpa500::{self, AmpView, Kpa};
use crate::station::{Ask, StationView, Tuner};
use crate::wsjtx::{self, Report};
use eframe::egui;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Both ends must agree on this: raise it when the messages change.
const PROTO: u32 = 13;
pub const DEFAULT_PORT: u16 = 4540;

const MSG: u8 = 0;
const SPECTRUM: u8 = 1;
/// A connection to N3FJP: its number (u32), what happens (`OPEN`, `DATA`, `SHUT`), the bytes
const PIPE: u8 = 2;
const OPEN: u8 = 0;
const DATA: u8 = 1;
const SHUT: u8 = 2;
/// One UDP packet of WSJT-X's, or an answer to it: which of its ports (u8), the bytes
const WSJTX: u8 = 3;
/// Where WSJT-X reports to unless told otherwise: its UDP server, and the secondary one
const WSJTX_PORTS: [u16; 2] = [2237, 2333];
/// Programs at the remote connected to the logger at once, at most
const MAX_PIPES: usize = 8;
/// Nothing on the wire is longer (a spectrum is about 4 kB)
const MAX_LEN: usize = 256 * 1024;
/// "Still here" goes out this often, and the other end is gone after this long without any.
const ALIVE: Duration = Duration::from_millis(500);
const GONE: Duration = Duration::from_secs(4);
const RETRY: Duration = Duration::from_secs(2);
/// The radio's state is looked at this often, and sent at least this often.
const STATE_STEP: Duration = Duration::from_millis(40);
const STATE_MAX: Duration = Duration::from_secs(1);
/// Spectra sent and not yet confirmed: no more than this, so a slow Wi-Fi skips some
/// instead of falling behind.
const IN_FLIGHT: u64 = 3;
/// Knocks for the sound go this often, and it is sent for this long after one
const KNOCK: Duration = Duration::from_millis(500);
const KNOCK_LASTS: Duration = Duration::from_secs(3);
/// Most samples in a sound packet (5 ms at 48 kHz; with the copy it must fit in one Wi-Fi
/// frame; at lower rates a packet is still 5 ms), and how many packets later its copy goes:
/// Wi-Fi loses a few in a row
const PACKET: usize = 240;
const COPY_AFTER: usize = 6;
/// A remote that keys says so this often
const KEY_STEP: Duration = Duration::from_millis(100);
/// After keying, the remote's sound has this long to arrive; after letting go, what is still on
/// its way has this long to be sent
const SOUND_GRACE: Duration = Duration::from_millis(1500);
const SOUND_TAIL: Duration = Duration::from_millis(400);
/// The remote goes on sending its sound for this long after letting go
const REMOTE_TAIL: Duration = Duration::from_millis(40);
/// The base sends silence while the remote has it keyed, and for this long after: a K3's line
/// output may carry what it transmits, and the remote would get its own sound back late.
const OWN_TX_ENDS: Duration = Duration::from_millis(60);
const CABLE_EMPTIES: Duration = Duration::from_millis(60);
/// Longest TUNE, and longest of anything else
const MAX_TUNE: Duration = Duration::from_secs(60);
const MAX_KEYED: Duration = Duration::from_secs(300);
/// Longest tune of the KAT500 started by the remote
const MAX_KAT_TUNE: Duration = Duration::from_secs(20);
/// Nothing is keyed by the remote for this long after the antenna switch or KAT500 was set for it
const SWITCHING: Duration = Duration::from_millis(400);
const TOKEN: usize = 16;
const SOUND_PACKET: usize = TOKEN + 8 + 4 * PACKET;

/// Samples in 5 ms
fn per_packet(rate: u32) -> usize {
    (rate as usize / 200).clamp(8, PACKET)
}
/// Points in a spectrum as sent (a screen is hardly wider)
const MAX_POINTS: usize = 2048;

// ---------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Pan {
    #[default]
    None,
    /// A sound card's or RTL-SDR's I/Q: the remote picks its own span
    Iq,
    /// The FT-710's scope: the radio sets the span
    Scope,
}

/// What the base has, for the remote to show.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
pub struct BaseInfo {
    pub radio: Radio,
    pub has_2m: bool,
    pub pan: Pan,
    /// The whole width of the I/Q spectrum, Hz (0 = nothing received yet)
    pub pan_rate: u32,
    /// Trouble with the panadapter ("" = none)
    pub pan_problem: String,
    /// The CW decoder's trouble, and the sender's speed
    pub cw_problem: String,
    pub cw_wpm: Option<u32>,
    /// Why there is no sound ("" = there is)
    pub sound_problem: String,
    /// The remote may transmit
    pub may_tx: bool,
    /// Why it cannot send voice or data ("" = it can)
    pub tx_problem: String,
    /// What the remote has keyed, as the base sees it
    pub keyed: Option<Key>,
    /// How often the base has had to unkey it, and why last
    pub trips: u32,
    pub trip_why: String,
    /// Why WSJT-X's reports do not arrive at the base's N3FJP ("" = no trouble known)
    pub wsjtx_problem: String,
    /// The KAT500 is tuning for the remote, and the base watches over it
    pub kat_tune: bool,
    /// The rig in use there has no antenna switch, or no KAT500 (an older base does not say)
    #[serde(default)]
    pub no_switch: bool,
    #[serde(default)]
    pub no_kat: bool,
    /// Where the base's N3FJP is
    #[serde(skip)]
    pub logger: (String, u16),
    /// The base unkeys after hearing nothing for this long, ms
    #[serde(skip)]
    pub watchdog_ms: u32,
    /// The sound input that carries the radio's sound ("" = none chosen)
    #[serde(skip)]
    pub sound_in: String,
    /// The I/Q's offset from VFO A by mode (the base uses it, and sends true frequencies)
    #[serde(skip)]
    pub offsets: BTreeMap<u8, i32>,
}

/// What the remote has on screen, so the base reads it from the radio.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug, Default)]
pub struct Wants {
    pub meters: bool,
    pub lcd: bool,
    pub passband: bool,
    pub cw_decode: bool,
    /// The CW skimmer's lines
    #[serde(default)]
    pub skim: bool,
    pub sound: bool,
    /// The antenna switch's or the KAT500's window
    pub station: bool,
    /// Half the span shown, Hz, and whether it is centred on VFO B
    pub half_span: i64,
    pub on_b: bool,
    /// No spectrum, or at most one picture in this many ms (0 = all), to spare a slow network
    pub no_spectrum: bool,
    pub spectrum_ms: u32,
    /// The sound in both directions at about this many samples a second (0: as the sound card)
    pub sound_rate: u32,
}

/// What a remote can have keyed
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Key {
    Tune,
    /// CW text is being sent (the radio keys itself)
    Cw,
    /// The remote's microphone
    Voice,
    /// A program at the remote, such as WSJT-X, keyed through its Hamlib server
    Data,
}

impl Key {
    fn has_sound(self) -> bool {
        matches!(self, Key::Voice | Key::Data)
    }

    pub fn label(self) -> &'static str {
        match self {
            Key::Tune => "TUNE",
            Key::Cw => "sending CW",
            Key::Voice => "talking",
            Key::Data => "sending data",
        }
    }
}

#[derive(Serialize, Deserialize, Debug)]
enum ToBase {
    /// What is keyed now: sent on a change, and again and again while something is. The number
    /// is one more for each time the operator (or a program) keyed
    Key(Option<Key>, u32),
    Login { proto: u32, name: String, nonce: String, proof: String },
    Cat(String),
    Pause(u64),
    Wake,
    Wants(Wants),
    /// Antenna switch or KAT500: the base does it when it may
    Ask(Ask),
    /// The KPA500: operate, standby, clear its fault
    Amp(kpa500::Ask),
    /// The KAT500's TUNE: start, stop, and (ten times a second) "still here"
    KatTune(bool),
    KatStill,
    ClearCw,
    /// This many spectra have arrived
    Got(u64),
    Alive,
}

#[derive(Serialize, Deserialize, Debug)]
enum ToRemote {
    Hello { proto: u32, version: String, nonce: String },
    Welcome { proof: String },
    Refused(String),
    Info(BaseInfo),
    Station(Box<StationView>),
    /// The base's KPA500 (None: it has none)
    Amp(Option<AmpView>),
    State(Box<RigState>),
    Alive,
    /// The connection is being closed, and why
    Bye(String),
    /// Once a second while the remote sends sound: how it fares on its way to the base
    Link(SoundStats),
}

// ---------------------------------------------------------------------
// What may be sent to the radio
// ---------------------------------------------------------------------

/// Whether the base passes this on: every command in it must be one of these. A list of what
/// is fine, not of what is not, so nothing new can transmit by being forgotten here. Left out
/// on purpose: TX, the TUNE switch (see `Guard`), KY (see `is_cw_text`), any other switch, MN (menus) and P3 commands.
pub fn allowed(cmds: &str, radio: Radio) -> bool {
    let sw = radio.switches();
    let switch = |c: &str| -> bool {
        let is = |how: &str, n: u8| c == format!("{}{}", how, n);
        is("SWT", sw.swap_ab)
            || is("SWT", sw.copy_ab)
            || is("SWT", sw.spot)
            || is("SWH", sw.split)
            || [sw.nr, sw.ntch].iter().any(|s| s.trim_end_matches(';') == c)
            // BSET and the dual passband
            || (radio == Radio::K3 && (c == "SWH11" || c == "SWH29"))
            // APF
            || (radio != Radio::K3 && c == "SWT20")
    };
    let mut list = cmds.split(';');
    // Nothing may follow the last ';', or it would join the next command
    if list.next_back() != Some("") {
        return false;
    }
    list.all(|c| {
        if c.starts_with("SWT") || c.starts_with("SWH") {
            return switch(c);
        }
        if let Some(n) = c.strip_prefix("~SS05") {
            return radio == Radio::FT710 && n.len() == 5 && n.bytes().all(|b| b.is_ascii_digit());
        }
        // Read only
        if ["AN", "GT", "VX", "IC", "BG", "SW", "PO", "TQ", "DS", "K30", "K31", "K20", "K22", "PC", "RX", "TL"].contains(&c) {
            return true;
        }
        // (PC: the shack holds the power to its amplifier's limit, see power.rs)
        const SET: [&str; 24] = [
            "FA", "FB", "FT", "FR", "BN", "MD", "BW", "IS", "CW", "NB", "PA", "RA", "SB", "LK", "KS", "PC",
            "UPB", "DNB", "UP", "DN", "MG", "CP", "XL", "XP",
        ];
        SET.iter().any(|s| {
            c.strip_prefix(s).is_some_and(|v| v.bytes().all(|b| b.is_ascii_digit() || b"$+ ".contains(&b)))
        })
    })
}

/// CW text for the radio's keyer, and nothing else
fn is_cw_text(cmds: &str) -> bool {
    let mut list = cmds.split(';');
    list.next_back() == Some("")
        && list.all(|c| {
            c == "KY" || c.strip_prefix("KY ").is_some_and(|t| t.len() <= 24 && t.chars().all(|c| c == ' ' || crate::cw::clean(&c.to_string()).len() == 1))
        })
}

/// Stops CW text the radio still has
const CW_STOP: &str = "KY \u{4};";

// ---------------------------------------------------------------------
// The transmit watchdog
// ---------------------------------------------------------------------

struct Keyed {
    key: Key,
    since: Instant,
    heard: Instant,
    /// When its sound last came, and when it let go (the last of the sound is still played)
    sound: Option<Instant>,
    leaving: Option<Instant>,
}

/// Keys the radio for the remote, and sees to it that it does not stay keyed.
struct Guard {
    tx: Sender<SerialCmd>,
    tuner: Tuner,
    /// The amplifier goes to standby when the remote is gone or had to be unkeyed
    amp: Kpa,
    /// The KAT500 tunes for the remote: since when, and when the remote was last heard. It may
    /// key the radio itself, when wired to it.
    kat: Option<(Instant, Instant)>,
    /// The radio transmits
    busy: bool,
    keyed: Option<Keyed>,
    /// The keying the base has ended: it is not taken up again, whatever happens in between,
    /// only a new one
    dead: Option<u32>,
    press: u32,
    trips: u32,
    why: String,
    may_tx: bool,
    /// Why voice and data cannot be sent
    tx_problem: String,
    /// SPLIT across two bands (`RigState::split_bands`): no TUNE, no program's PTT
    split: Option<String>,
    /// Plays the remote's sound into the radio
    radio: Arc<Mutex<Player>>,
    sorter: Sorter,
    limit: Duration,
    /// Count in the last "still keyed" by UDP: an old one sent again does not pass
    count: u32,
}

impl Guard {
    fn new(tx: Sender<SerialCmd>, radio: Arc<Mutex<Player>>, tuner: Tuner, amp: Kpa) -> Self {
        Guard {
            tx,
            tuner,
            amp,
            kat: None,
            busy: false,
            radio,
            sorter: Sorter::default(),
            tx_problem: String::new(),
            split: None,
            keyed: None,
            dead: None,
            press: 0,
            trips: 0,
            why: String::new(),
            may_tx: false,
            limit: Duration::from_millis(500),
            count: 0,
        }
    }

    /// The remote says what it has keyed. `busy`: the radio is transmitting already.
    fn key(&mut self, want: Option<Key>, press: u32, busy: bool, now: Instant) {
        let Some(key) = want else {
            if let Some(k) = self.keyed.as_mut().filter(|k| k.key.has_sound()) {
                k.leaving.get_or_insert(now);
                return;
            }
            // (CW text it was done with plays to its end)
            if self.keyed.take().is_some_and(|k| k.key != Key::Cw) {
                self.receive();
            }
            return;
        };
        if self.dead == Some(press) {
            return;
        }
        self.press = press;
        match &mut self.keyed {
            Some(k) if k.key == key => {
                k.heard = now;
                k.leaving = None;
            }
            Some(_) => self.trip("two things were keyed at once"),
            None if !self.may_tx => self.trip("transmitting is not allowed by the base"),
            None if busy => self.trip("the radio was transmitting already"),
            None if matches!(key, Key::Tune | Key::Data) && self.split.is_some() => {
                let why = self.split.clone().unwrap_or_default();
                self.trip(&why)
            }
            None if key.has_sound() && !self.tx_problem.is_empty() => self.trip(&self.tx_problem.clone()),
            None => {
                self.amp.remote_keys();
                match key {
                    Key::Tune => drop(self.tx.send(SerialCmd::Write("SWH16;".into()))),
                    Key::Cw => {}
                    Key::Voice | Key::Data => {
                        // (afresh, but the counts go on)
                        let stats = self.sorter.stats;
                        self.sorter = Sorter { stats, ..Default::default() };
                        {
                            // (a program at the shack may have used it with less waiting)
                            let mut r = self.radio.lock().unwrap();
                            r.clear();
                            r.least(crate::audio::WAIT_MIN);
                        }
                        let _ = self.tx.send(SerialCmd::Ptt(true));
                    }
                }
                self.keyed = Some(Keyed { key, since: now, heard: now, sound: None, leaving: None });
            }
        }
    }

    /// The remote starts or stops a tune of the KAT500.
    fn kat_tune(&mut self, on: bool, now: Instant) {
        if !on {
            if self.kat.is_some() {
                self.end_kat();
            }
            return;
        }
        // (with the radio's own TUNE on, the KAT500 has its carrier)
        let carrier = self.keyed.as_ref().is_some_and(|k| k.key == Key::Tune);
        if self.kat.is_none() && self.split.is_none() && self.may_tx && self.tuner.is_connected() && (carrier || (!self.busy && self.keyed.is_none())) {
            self.tuner.tune(true);
            self.kat = Some((now, now));
        }
    }

    /// Stop the KAT500, and the radio if it was the KAT500 that keyed it
    fn end_kat(&mut self) {
        self.kat = None;
        self.tuner.tune(false);
        if self.keyed.is_none() {
            self.receive();
        }
    }

    fn check_kat(&mut self, now: Instant) {
        let Some((since, heard)) = self.kat else { return };
        let why = if now.saturating_duration_since(heard) >= self.limit {
            "nothing heard from the remote while the KAT500 tuned"
        } else if now.saturating_duration_since(since) >= MAX_KAT_TUNE {
            "the KAT500 tuned for too long"
        } else if !self.may_tx {
            "transmitting was turned off at the base"
        } else {
            // It is done; a radio it has keyed must be back in receive too
            if !self.tuner.is_tuning() && (!self.busy || self.keyed.is_some()) {
                self.kat = None;
            }
            return;
        };
        self.trip(why);
    }

    /// "Still keyed" came by UDP, with its count
    /// How the remote's sound fares on its way here
    fn stats(&self) -> SoundStats {
        let r = self.radio.lock().unwrap();
        SoundStats { underruns: r.underruns, wait_ms: r.wait_ms(), ..self.sorter.stats }
    }

    fn still(&mut self, count: u32, now: Instant) {
        if count > self.count {
            self.count = count;
            if let Some(k) = &mut self.keyed {
                k.heard = now;
            }
            if let Some(k) = &mut self.kat {
                k.1 = now;
            }
        }
    }

    /// The remote's sound: played only while it has voice or data keyed
    fn sound(&mut self, v: &[u8], now: Instant) {
        let Some(k) = self.keyed.as_mut().filter(|k| k.key.has_sound()) else { return };
        if let Some((seq, rate, part, copy)) = read_sound(v) {
            k.sound = Some(now);
            let wait = self.radio.lock().unwrap().wait_ms();
            let (part, rate) = self.sorter.take(seq, rate, part, copy, wait);
            self.radio.lock().unwrap().push(part.into_iter(), rate);
        }
    }

    /// Call often.
    fn check(&mut self, now: Instant) {
        self.check_kat(now);
        let Some(k) = &self.keyed else { return };
        if let Some(left) = k.leaving {
            let still = k.sound.is_some_and(|t| now.saturating_duration_since(t) < REMOTE_TAIL);
            if now.saturating_duration_since(left) >= SOUND_TAIL || (!still && self.radio.lock().unwrap().is_dry()) {
                self.keyed = None;
                let _ = self.tx.send(SerialCmd::Ptt(false));
            }
            return;
        }
        let sound_due = k.sound.map_or(k.since + SOUND_GRACE, |t| t + self.limit);
        let most = if k.key == Key::Tune { MAX_TUNE } else { MAX_KEYED };
        if now.saturating_duration_since(k.heard) >= self.limit {
            self.trip(&format!("nothing heard from the remote for {} ms", self.limit.as_millis()));
        } else if now.saturating_duration_since(k.since) >= most {
            self.trip(&format!("keyed for {} seconds", most.as_secs()));
        } else if k.key.has_sound() && now >= sound_due {
            self.trip("no sound came from the remote");
        } else if !self.may_tx {
            self.trip("transmitting was turned off at the base");
        }
    }

    fn trip(&mut self, why: &str) {
        self.dead = Some(self.press);
        self.trips += 1;
        self.why = why.to_string();
        let was_keyed = self.keyed.take().is_some();
        let unkeyed = was_keyed || self.kat.is_some();
        // (the radio first, then the amplifier)
        if self.kat.is_some() {
            self.end_kat();
        } else if was_keyed {
            self.receive();
        }
        if unkeyed {
            self.amp.standby(why);
        }
    }

    /// Back to receive, whatever was going on. (Ptt goes ahead of anything queued.)
    fn receive(&self) {
        let _ = self.tx.send(SerialCmd::Ptt(false));
        let _ = self.tx.send(SerialCmd::Write(CW_STOP.into()));
    }

    fn cw_going(&self) -> bool {
        self.keyed.as_ref().is_some_and(|k| k.key == Key::Cw)
    }
}

/// A sound packet: its number, sample rate, samples, and the copy of an earlier one's
fn read_sound(v: &[u8]) -> Option<(u32, u32, Vec<f32>, Vec<f32>)> {
    if v.len() < TOKEN + 8 || v.len() > SOUND_PACKET {
        return None;
    }
    let word = |at: usize| u32::from_be_bytes([v[at], v[at + 1], v[at + 2], v[at + 3]]);
    let (seq, rate) = (word(TOKEN), word(TOKEN + 4));
    let n = (v.len() - TOKEN - 8) / 4;
    if !(7_000..=384_000).contains(&rate) || v.len() != TOKEN + 8 + 4 * n || n != per_packet(rate) {
        return None;
    }
    let samples = |at: usize| -> Vec<f32> {
        v[at..at + 2 * n].chunks_exact(2).map(|b| i16::from_be_bytes([b[0], b[1]]) as f32 / 32767.0).collect()
    };
    Some((seq, rate, samples(TOKEN + 8), samples(TOKEN + 8 + 2 * n)))
}

/// Where the sound goes, and when that was last asked for
type Listener = Arc<Mutex<Option<(SocketAddr, Instant)>>>;

/// The guard's thread, for one connection: what comes by UDP, and the watchdog. Nothing here
/// waits for the TCP connection or the window.
fn watch(udp: &UdpSocket, peer: IpAddr, token: &str, guard: &Mutex<Guard>, to: &Listener, stop: &AtomicBool) {
    let mut buf = [0u8; 2048];
    while !stop.load(Ordering::SeqCst) {
        match udp.recv_from(&mut buf) {
            Ok((n, from)) if from.ip() == peer && n >= TOKEN && buf[..TOKEN] == *token.as_bytes() => match n - TOKEN {
                0 => *to.lock().unwrap() = Some((from, Instant::now())),
                4 => {
                    let count = u32::from_be_bytes([buf[TOKEN], buf[TOKEN + 1], buf[TOKEN + 2], buf[TOKEN + 3]]);
                    guard.lock().unwrap().still(count, Instant::now());
                }
                _ => guard.lock().unwrap().sound(&buf[..n], Instant::now()),
            },
            Ok(_) => {}
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            // (an earlier packet was not wanted)
            Err(_) => thread::sleep(Duration::from_millis(2)),
        }
        guard.lock().unwrap().check(Instant::now());
    }
}

// ---------------------------------------------------------------------
// The connection
// ---------------------------------------------------------------------

fn hmac(key: &str, text: &str) -> String {
    let mut k = [0u8; 64];
    k[..32].copy_from_slice(&Sha256::digest(key.as_bytes()));
    let pad = |x: u8| k.map(|b| b ^ x);
    let inner = Sha256::new().chain_update(pad(0x36)).chain_update(text.as_bytes()).finalize();
    hex(&Sha256::new().chain_update(pad(0x5C)).chain_update(inner).finalize())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|v| format!("{:02x}", v)).collect()
}

fn nonce() -> Result<String, String> {
    let mut b = [0u8; 16];
    getrandom::getrandom(&mut b).map_err(|e| e.to_string())?;
    Ok(hex(&b))
}

/// Compares in the same time whether or not they differ early
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

fn proof(password: &str, who: &str, base: &str, remote: &str) -> String {
    hmac(password, &format!("{} {} {}", who, base, remote))
}

fn sound_token(password: &str, base: &str, remote: &str) -> String {
    proof(password, "sound", base, remote)[..TOKEN].to_string()
}

/// A network error as text, without asking Windows for its own wording: on Larry's laptop,
/// formatting a socket error crashed the program inside Rust's error formatting (Dec 21,
/// crash.log). The kind and Windows' error number say the same.
fn io_text(e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(code) => format!("{:?} (os error {})", e.kind(), code),
        None => format!("{:?}", e.kind()),
    }
}

struct Conn {
    sock: TcpStream,
    buf: Vec<u8>,
    heard: Instant,
    spoke: Instant,
    /// Marks the sound packets of this connection
    token: String,
}

impl Conn {
    fn new(sock: TcpStream) -> std::io::Result<Self> {
        sock.set_nonblocking(false)?;
        sock.set_nodelay(true)?;
        sock.set_read_timeout(Some(Duration::from_millis(10)))?;
        sock.set_write_timeout(Some(GONE))?;
        Ok(Conn { sock, buf: Vec::new(), heard: Instant::now(), spoke: Instant::now(), token: String::new() })
    }

    fn send_raw(&mut self, kind: u8, body: &[u8]) -> Result<(), String> {
        let mut v = Vec::with_capacity(body.len() + 5);
        v.extend((body.len() as u32 + 1).to_be_bytes());
        v.push(kind);
        v.extend(body);
        self.spoke = Instant::now();
        self.sock.write_all(&v).map_err(|e| io_text(&e))
    }

    fn send(&mut self, msg: &impl Serialize) -> Result<(), String> {
        self.send_raw(MSG, &serde_json::to_vec(msg).map_err(|e| e.to_string())?)
    }

    /// What has arrived, after waiting up to 10 ms for something to.
    fn receive(&mut self) -> Result<Vec<(u8, Vec<u8>)>, String> {
        let mut tmp = [0u8; 16 * 1024];
        match self.sock.read(&mut tmp) {
            Ok(0) => return Err("the connection was closed".into()),
            Ok(n) => {
                self.buf.extend(&tmp[..n]);
                self.heard = Instant::now();
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {}
            Err(e) => return Err(io_text(&e)),
        }
        if self.heard.elapsed() > GONE {
            return Err("no answer".into());
        }
        let mut out = Vec::new();
        let mut at = 0;
        while let Some(head) = self.buf.get(at..at + 4) {
            let len = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
            if len == 0 || len > MAX_LEN {
                return Err("not a Radio Head".into());
            }
            let Some(body) = self.buf.get(at + 4..at + 4 + len) else { break };
            out.push((body[0], body[1..].to_vec()));
            at += 4 + len;
        }
        self.buf.drain(..at);
        Ok(out)
    }

    /// The next message, while greeting (a few seconds at most)
    fn expect<T: DeserializeOwned>(&mut self, running: &AtomicBool) -> Result<T, String> {
        let since = Instant::now();
        while since.elapsed() < GONE && running.load(Ordering::SeqCst) {
            // (nothing else is sent until the greeting is over)
            if let Some((MSG, body)) = self.receive()?.into_iter().next() {
                return serde_json::from_slice(&body).map_err(|_| "a different version answered".into());
            }
        }
        Err("no answer".into())
    }
}

// ---------------------------------------------------------------------
// The logger
// ---------------------------------------------------------------------

/// The local ends of the connections to N3FJP: the programs at the remote, or N3FJP at the base
#[derive(Default)]
struct Pipes {
    socks: BTreeMap<u32, (TcpStream, Vec<u8>)>,
    /// Closed at the other PC: here too, once everything is written. With when this end was
    /// told so: the program then closes, and what it still says is read, as Windows may throw
    /// away what was just written when a connection is dropped with something unread.
    ending: Vec<(u32, Option<Instant>)>,
}

impl Pipes {
    /// The port of the program at the other end of connection `id`
    fn peer(&self, id: u32) -> Option<u16> {
        self.socks.get(&id)?.0.peer_addr().ok().map(|a| a.port())
    }

    fn end(&mut self, id: u32) {
        if self.socks.contains_key(&id) {
            self.ending.push((id, None));
        }
    }

    fn add(&mut self, id: u32, sock: TcpStream) -> bool {
        let ok = sock.set_nonblocking(true).is_ok();
        let _ = sock.set_nodelay(true);
        if ok {
            self.socks.insert(id, (sock, Vec::new()));
        }
        ok
    }

    /// Bytes from the other PC, written as the program takes them
    fn give(&mut self, id: u32, data: &[u8]) {
        if let Some((_, out)) = self.socks.get_mut(&id) {
            out.extend(data);
        }
    }

    /// What the programs sent, as bodies for `PIPE`
    fn poll(&mut self) -> Vec<Vec<u8>> {
        let mut to_send = Vec::new();
        let mut buf = [0u8; 16 * 1024];
        let ending = &mut self.ending;
        self.socks.retain(|&id, (sock, out)| {
            let mut open = out.len() < 16 * 1024 * 1024; // (else it has stopped reading)
            let end = ending.iter().position(|e| e.0 == id);
            // Read first: a program may have sent its contact and gone
            let mut gone = false;
            for _ in 0..64 {
                match sock.read(&mut buf) {
                    Ok(0) => gone = true,
                    Ok(n) => {
                        // (also when nobody waits for it any more: it is shown)
                        to_send.push(pipe(id, DATA, &buf[..n]));
                        continue;
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(_) => gone = true,
                }
                break;
            }
            while open && !out.is_empty() {
                match sock.write(out) {
                    Ok(0) => open = false,
                    Ok(n) => drop(out.drain(..n)),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(_) => open = false,
                }
            }
            open &= !gone;
            if let Some(i) = end {
                if open && out.is_empty() {
                    let told = *ending[i].1.get_or_insert_with(|| {
                        let _ = sock.shutdown(std::net::Shutdown::Write);
                        Instant::now()
                    });
                    open = told.elapsed() < Duration::from_secs(2);
                }
                if !open {
                    ending.remove(i);
                }
                return open;
            }
            if !open {
                to_send.push(pipe(id, SHUT, &[]));
            }
            open
        });
        to_send
    }
}

fn pipe(id: u32, what: u8, data: &[u8]) -> Vec<u8> {
    [&id.to_be_bytes()[..], &[what], data].concat()
}

fn read_pipe(v: &[u8]) -> Option<(u32, u8, &[u8])> {
    Some((u32::from_be_bytes(v.get(..4)?.try_into().ok()?), *v.get(4)?, &v[5..]))
}

/// The last talk another program on this PC (VarAC, JS8Call) had with N3FJP, to show
#[derive(Clone, Default)]
pub struct Talk {
    id: u32,
    /// The start of what it sent, and of N3FJP's answer
    pub sent: String,
    pub answer: String,
}

/// Enough to see what it was about
const TALK: usize = 600;

fn add_text(to: &mut String, data: &[u8]) {
    let room = TALK.saturating_sub(to.len()).min(data.len());
    to.push_str(&String::from_utf8_lossy(&data[..room]));
}

/// The base's end: connections to the N3FJP it uses, and WSJT-X's packets for it
struct LoggerBase {
    pipes: Pipes,
    /// Connections being made, each in its own thread (it can take Windows two seconds to say
    /// that nobody is there), with what the program has already sent, and whether it has
    /// hung up since
    coming: Vec<(u32, Receiver<Option<TcpStream>>, Vec<u8>, bool)>,
    /// One for each of WSJT-X's ports, with when Windows last said that nobody listens there,
    /// and when something was last sent or heard
    udp: [(Option<UdpSocket>, Option<Instant>); 2],
}

/// The next packet waiting; None when there is none. Windows gives an error for an earlier
/// packet that nobody took: noted in `refused`, and the next one is tried.
fn next_packet(u: &UdpSocket, buf: &mut [u8], refused: &mut Option<Instant>) -> Option<(usize, SocketAddr)> {
    for _ in 0..100 {
        match u.recv_from(buf) {
            Ok(x) => return Some(x),
            Err(e) if matches!(e.kind(), ErrorKind::ConnectionReset | ErrorKind::ConnectionRefused) => {
                *refused = Some(Instant::now());
            }
            Err(_) => return None,
        }
    }
    None
}

impl LoggerBase {
    fn new() -> Self {
        let udp = [0, 1].map(|_| {
            (UdpSocket::bind("0.0.0.0:0").ok().filter(|u| u.set_nonblocking(true).is_ok()), None)
        });
        LoggerBase { pipes: Pipes::default(), coming: Vec::new(), udp }
    }

    fn pipe(&mut self, body: &[u8], host: &str, port: u16) {
        match read_pipe(body) {
            Some((id, OPEN, _)) if self.pipes.socks.len() + self.coming.len() < MAX_PIPES => {
                let (tx, rx) = std::sync::mpsc::channel();
                let host = host.to_string();
                thread::spawn(move || {
                    let addr = (host.as_str(), port).to_socket_addrs().ok().and_then(|mut a| a.find(|a| a.is_ipv4()));
                    let _ = tx.send(addr.and_then(|a| TcpStream::connect_timeout(&a, Duration::from_secs(3)).ok()));
                });
                self.coming.push((id, rx, Vec::new(), false));
            }
            Some((id, DATA, data)) => match self.coming.iter_mut().find(|c| c.0 == id) {
                Some(c) => c.2.extend(data),
                None => self.pipes.give(id, data),
            },
            Some((id, SHUT, _)) => match self.coming.iter_mut().find(|c| c.0 == id) {
                // What it sent must still get there
                Some(c) => c.3 = true,
                None => self.pipes.end(id),
            },
            _ => {}
        }
    }

    fn wsjtx(&self, body: &[u8], host: &str) {
        let Some((&which, packet)) = body.split_first() else { return };
        if let (Some((Some(u), _)), Some(&port)) = (self.udp.get(which as usize), WSJTX_PORTS.get(which as usize)) {
            // ("localhost" may come as an IPv6 address first, which this socket cannot send to)
            if let Some(to) = (host, port).to_socket_addrs().ok().and_then(|mut a| a.find(|a| a.is_ipv4())) {
                let _ = u.send_to(packet, to);
            }
        }
    }

    /// Nobody took what WSJT-X sent lately to its main port ("" = someone did, or it is not
    /// known: only Windows tells)
    fn problem(&self) -> String {
        match self.udp[0].1 {
            Some(t) if t.elapsed() < Duration::from_secs(20) => {
                format!("nothing listens on UDP {} at the base: N3FJP, Settings > Application Program Interface > Listen for WSJT-X", WSJTX_PORTS[0])
            }
            _ => String::new(),
        }
    }

    /// What to send the remote: (kind, body)
    fn poll(&mut self) -> Vec<(u8, Vec<u8>)> {
        let mut out: Vec<(u8, Vec<u8>)> = Vec::new();
        let pipes = &mut self.pipes;
        self.coming.retain(|(id, rx, early, hung_up)| {
            let ok = match rx.try_recv() {
                Err(std::sync::mpsc::TryRecvError::Empty) => return true,
                Ok(Some(sock)) => {
                    let ok = pipes.add(*id, sock);
                    pipes.give(*id, early);
                    if *hung_up {
                        pipes.end(*id);
                    }
                    ok
                }
                _ => false,
            };
            if !ok {
                out.push((PIPE, pipe(*id, SHUT, &[])));
            }
            false
        });
        out.extend(self.pipes.poll().into_iter().map(|b| (PIPE, b)));
        let mut buf = [0u8; 16 * 1024];
        for (which, (u, refused)) in self.udp.iter_mut().enumerate() {
            let Some(u) = u else { continue };
            while let Some((n, _)) = next_packet(u, &mut buf, refused) {
                out.push((WSJTX, [&[which as u8], &buf[..n]].concat()));
            }
        }
        out
    }
}

/// The remote's end: stands in for N3FJP on this PC's localhost
struct LoggerRemote {
    port: u16,
    listener: Option<TcpListener>,
    pipes: Pipes,
    next: u32,
    /// For each of WSJT-X's ports, and where it is, to answer it
    udp: [(Option<UdpSocket>, Option<SocketAddr>); 2],
    /// WSJT-X's packets passed on, and answers
    counts: (u32, u32),
    /// What it said that matters here, not yet taken by the window
    said: Vec<Report>,
    talk: Option<Talk>,
    problem: String,
}

impl LoggerRemote {
    fn new(port: u16, wsjtx_ports: [u16; 2]) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", port)).ok().filter(|l| l.set_nonblocking(true).is_ok());
        let udp = wsjtx_ports
            .map(|p| (UdpSocket::bind(("127.0.0.1", p)).ok().filter(|u| u.set_nonblocking(true).is_ok()), None));
        let problem = match (&listener, &udp[0].0) {
            (None, _) => format!("port {} is in use on this PC (is N3FJP running here too?)", port),
            (_, None) => format!("UDP port {} is in use on this PC (JTAlert, GridTracker?)", wsjtx_ports[0]),
            _ => String::new(),
        };
        LoggerRemote { port, listener, pipes: Pipes::default(), next: 0, udp, counts: (0, 0), said: Vec::new(), talk: None, problem }
    }

    fn pipe(&mut self, body: &[u8]) {
        match read_pipe(body) {
            Some((id, DATA, data)) => {
                if let Some(t) = self.talk.as_mut().filter(|t| t.id == id) {
                    add_text(&mut t.answer, data);
                }
                self.pipes.give(id, data)
            }
            Some((id, SHUT, _)) => self.pipes.end(id),
            _ => {}
        }
    }

    fn answer(&mut self, body: &[u8]) {
        let Some((&which, packet)) = body.split_first() else { return };
        if let Some((Some(u), Some(to))) = self.udp.get(which as usize) {
            let _ = u.send_to(packet, to);
            self.counts.1 += 1;
        }
    }

    fn poll(&mut self) -> Vec<(u8, Vec<u8>)> {
        let mut out = Vec::new();
        while let Some(Ok((sock, _))) = self.listener.as_ref().map(|l| l.accept()) {
            self.next += 1;
            if self.pipes.socks.len() < MAX_PIPES && self.pipes.add(self.next, sock) {
                out.push((PIPE, pipe(self.next, OPEN, &[])));
            }
        }
        for body in self.pipes.poll() {
            let Some((id, what, data)) = read_pipe(&body) else { continue };
            let ours = self.pipes.peer(id) == Some(crate::n3fjp::OWN_PORT.load(Ordering::SeqCst));
            if what == DATA && !ours {
                if self.talk.as_ref().is_none_or(|t| t.id != id) {
                    self.talk = Some(Talk { id, ..Default::default() });
                }
                if let Some(t) = &mut self.talk {
                    add_text(&mut t.sent, data);
                }
            }
            out.push((PIPE, body));
        }
        let mut buf = [0u8; 16 * 1024];
        for (which, (u, at)) in self.udp.iter_mut().enumerate() {
            let Some(u) = u else { continue };
            while let Some((n, from)) = next_packet(u, &mut buf, &mut None) {
                *at = Some(from);
                self.counts.0 += 1;
                if which == 0 {
                    self.said.extend(wsjtx::parse(&buf[..n]).filter(|r| *r != Report::Other));
                }
                out.push((WSJTX, [&[which as u8], &buf[..n]].concat()));
            }
        }
        out
    }
}

// ---------------------------------------------------------------------
// Spectra
// ---------------------------------------------------------------------

/// Pack a spectrum whose middle is at `center` Hz, cut to `view` (middle and half width, Hz)
/// and to `MAX_POINTS` by keeping the strongest of neighbouring points.
fn pack(s: &Spectrum, center: i64, view: Option<(i64, i64)>) -> Option<Vec<u8>> {
    let total = s.db.len();
    let bin = s.rate as f64 / total as f64;
    let low = center as f64 - s.rate as f64 / 2.0;
    let (a, b) = match view {
        Some((mid, half)) => {
            let at = |f: f64| ((f - low) / bin).round().clamp(0.0, total as f64) as usize;
            (at((mid - half) as f64), at((mid + half) as f64))
        }
        None => (0, total),
    };
    let group = (b - a).div_ceil(MAX_POINTS).max(1);
    let n = (b - a) / group;
    if n < 8 {
        return None;
    }
    let width = n as f64 * group as f64 * bin;
    // A group stands for its middle point
    let mid = low + a as f64 * bin + width / 2.0 + (group - 1) as f64 / 2.0 * bin;
    let mut v = Vec::with_capacity(24 + 2 * n);
    v.extend(s.seq.to_be_bytes());
    v.extend((mid.round() as i64).to_be_bytes());
    v.extend((width.round() as u32).to_be_bytes());
    for g in s.db[a..a + n * group].chunks_exact(group) {
        let db = g.iter().copied().fold(f32::MIN, f32::max);
        v.extend((((db + 250.0) * 100.0).clamp(0.0, 65_535.0) as u16).to_be_bytes());
    }
    Some(v)
}

fn unpack(v: &[u8]) -> Option<Spectrum> {
    let db: Vec<f32> =
        v.get(20..)?.chunks_exact(2).map(|b| u16::from_be_bytes([b[0], b[1]]) as f32 / 100.0 - 250.0).collect();
    let rate = u32::from_be_bytes(v[16..20].try_into().ok()?);
    if db.len() < 8 || rate == 0 {
        return None;
    }
    Some(Spectrum {
        db,
        rate,
        seq: u64::from_be_bytes(v[..8].try_into().ok()?),
        center_hz: Some(i64::from_be_bytes(v[8..16].try_into().ok()?)),
    })
}

// ---------------------------------------------------------------------
// The base
// ---------------------------------------------------------------------

#[derive(Default)]
struct BaseShared {
    info: BaseInfo,
    wants: Wants,
    /// Who is connected
    peer: Option<String>,
    keyed: Option<Key>,
    station: Option<StationView>,
    asks: Vec<Ask>,
    /// The antenna switch or KAT500 is being set: nothing is keyed until then
    switching: Option<Instant>,
    /// "Disconnect" was clicked: nobody gets in until it is allowed again
    held: bool,
    status: String,
    ok: bool,
}

/// The base's side: one remote at a time.
#[derive(Default)]
pub struct Base {
    shared: Arc<Mutex<BaseShared>>,
    running: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

struct BaseParts {
    rig: Arc<Mutex<RigState>>,
    tx: Sender<SerialCmd>,
    pan: iq::Tap,
    radio_out: Arc<Mutex<Player>>,
    tuner: Tuner,
    amp: Kpa,
    ctx: egui::Context,
    password: String,
    shared: Arc<Mutex<BaseShared>>,
    running: Arc<AtomicBool>,
    udp: UdpSocket,
}

impl Base {
    pub fn start(
        &mut self,
        port: u16,
        password: &str,
        rig: Arc<Mutex<RigState>>,
        tx: Sender<SerialCmd>,
        pan: iq::Tap,
        radio_out: Arc<Mutex<Player>>,
        tuner: Tuner,
        amp: Kpa,
        ctx: egui::Context,
    ) {
        self.stop();
        let fail = |s: String| {
            let mut sh = self.shared.lock().unwrap();
            sh.status = s;
            sh.ok = false;
        };
        if password.trim().is_empty() {
            return fail("Set a password first.".into());
        }
        let listener = match TcpListener::bind(("0.0.0.0", port)) {
            Ok(l) if l.set_nonblocking(true).is_ok() => l,
            Ok(_) => return fail(format!("Cannot listen on port {}", port)),
            Err(e) => return fail(format!("Cannot listen on port {}: {}", port, e)),
        };
        let udp = match UdpSocket::bind(("0.0.0.0", port)) {
            Ok(u) if u.set_read_timeout(Some(Duration::from_millis(20))).is_ok() => u,
            _ => return fail(format!("Cannot use UDP port {} for the sound", port)),
        };
        {
            let mut sh = self.shared.lock().unwrap();
            sh.held = false;
            sh.ok = true;
            sh.status = "Waiting for a remote".into();
        }
        self.running = Arc::new(AtomicBool::new(true));
        let parts = BaseParts {
            rig,
            tx,
            pan,
            radio_out,
            tuner,
            amp,
            ctx,
            password: password.trim().to_string(),
            shared: Arc::clone(&self.shared),
            running: Arc::clone(&self.running),
            udp,
        };
        self.handle = Some(thread::spawn(move || serve(&listener, &parts)));
    }

    pub fn stop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let mut sh = self.shared.lock().unwrap();
        sh.peer = None;
        sh.wants = Wants::default();
        sh.status.clear();
        sh.ok = false;
    }

    pub fn is_running(&self) -> bool {
        self.handle.is_some()
    }

    /// (status text, all well)
    pub fn status(&self) -> (String, bool) {
        let sh = self.shared.lock().unwrap();
        (sh.status.clone(), sh.ok)
    }

    pub fn peer(&self) -> Option<String> {
        self.shared.lock().unwrap().peer.clone()
    }

    /// What the remote has keyed
    pub fn keyed(&self) -> Option<Key> {
        self.shared.lock().unwrap().keyed
    }

    pub fn held(&self) -> bool {
        self.shared.lock().unwrap().held
    }

    /// Send the remote away and keep it out (true), or let it in again
    pub fn hold(&self, on: bool) {
        self.shared.lock().unwrap().held = on;
    }

    /// What the remote needs read from the radio (nothing when none is connected)
    pub fn wants(&self) -> Wants {
        self.shared.lock().unwrap().wants
    }

    /// What the remote has asked of the station since last time
    pub fn take_asks(&self) -> Vec<Ask> {
        std::mem::take(&mut self.shared.lock().unwrap().asks)
    }

    pub fn set_station(&self, view: Option<StationView>) {
        self.shared.lock().unwrap().station = view;
    }

    /// The antenna switch or KAT500 is about to be set: false if the remote has something
    /// keyed, else it cannot key for a moment
    pub fn may_switch(&self) -> bool {
        let mut sh = self.shared.lock().unwrap();
        if sh.keyed.is_some() {
            return false;
        }
        sh.switching = Some(Instant::now() + SWITCHING);
        true
    }

    pub fn set_info(&self, info: BaseInfo) {
        self.shared.lock().unwrap().info = info;
    }
}

impl Drop for Base {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
    }
}

/// On the home network: not an address from the internet
fn is_home(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.is_private() || v.is_loopback() || v.is_link_local(),
        IpAddr::V6(v) => v.is_loopback(),
    }
}

fn serve(listener: &TcpListener, p: &BaseParts) {
    while p.running.load(Ordering::SeqCst) {
        let Ok((sock, from)) = listener.accept() else {
            thread::sleep(Duration::from_millis(50));
            continue;
        };
        if !is_home(from.ip()) {
            continue;
        }
        let result = greet(sock, from, p).and_then(|(conn, name)| {
            let mut sh = p.shared.lock().unwrap();
            sh.peer = Some(name.clone());
            sh.status = format!("{} is connected", name);
            sh.ok = true;
            drop(sh);
            p.ctx.request_repaint();
            session(conn, listener, p)
        });
        let mut sh = p.shared.lock().unwrap();
        sh.peer = None;
        sh.keyed = None;
        sh.wants = Wants::default();
        if let Err(e) = result {
            sh.status = format!("Waiting for a remote (last one: {})", e);
        }
        drop(sh);
        p.ctx.request_repaint();
    }
}

/// Check the password. A wrong one costs a second, so guessing is hopeless.
fn greet(sock: TcpStream, from: SocketAddr, p: &BaseParts) -> Result<(Conn, String), String> {
    let mut conn = Conn::new(sock).map_err(|e| io_text(&e))?;
    let mine = nonce()?;
    conn.send(&ToRemote::Hello { proto: PROTO, version: crate::config::VERSION.into(), nonce: mine.clone() })?;
    let ToBase::Login { proto, name, nonce, proof: theirs } = conn.expect(&p.running)? else {
        return Err("it did not log in".into());
    };
    let mut refuse = |why: &str| {
        let _ = conn.send(&ToRemote::Refused(why.into()));
        Err(why.to_string())
    };
    if proto != PROTO {
        return refuse("the two PCs run different versions");
    }
    if !same(&theirs, &proof(&p.password, "remote", &mine, &nonce)) {
        thread::sleep(Duration::from_secs(1));
        return refuse("wrong password");
    }
    if p.shared.lock().unwrap().held {
        return refuse("disconnected at the base");
    }
    conn.send(&ToRemote::Welcome { proof: proof(&p.password, "base", &mine, &nonce) })?;
    conn.token = sound_token(&p.password, &mine, &nonce);
    let name: String = name.chars().filter(|c| !c.is_control()).take(24).collect();
    Ok((conn, if name.is_empty() { from.ip().to_string() } else { format!("{} ({})", name, from.ip()) }))
}

/// Where a `SoundSender` sends
enum Dest {
    /// To whoever knocked last (the base)
    Knocked(Listener),
    /// To the base (the remote)
    Base(SocketAddr),
}

/// Sends blocks of sound as packets.
struct SoundSender {
    udp: UdpSocket,
    token: String,
    to: Dest,
    seq: u32,
    waiting: Vec<i16>,
    /// The last few packets' samples, oldest first
    sent: VecDeque<Vec<i16>>,
    rate: u32,
    /// Takes the sound down when asked (`low`: samples a second wanted, 0 = all)
    down: crate::audio::Decimator,
    low: Arc<AtomicU32>,
    fewer: Vec<f32>,
}

impl SoundSender {
    fn new(udp: UdpSocket, token: &str, to: Dest) -> Self {
        SoundSender {
            udp,
            token: token.to_string(),
            to,
            seq: 0,
            waiting: Vec::new(),
            sent: VecDeque::new(),
            rate: 0,
            down: Default::default(),
            low: Default::default(),
            fewer: Vec::new(),
        }
    }

    fn fewer(mut self, low: &Arc<AtomicU32>) -> Self {
        self.low = Arc::clone(low);
        self
    }

    fn send(&mut self, block: &[f32], rate: u32) {
        let mut fewer = std::mem::take(&mut self.fewer);
        fewer.clear();
        let rate = self.down.run(block, rate, self.low.load(Ordering::Relaxed), &mut fewer);
        if rate != self.rate {
            // (packets of another size from here on)
            self.rate = rate;
            self.waiting.clear();
            self.sent.clear();
        }
        self.waiting.extend(fewer.iter().map(|s| (s.clamp(-1.0, 1.0) * 32767.0).round() as i16));
        self.fewer = fewer;
        let n = per_packet(rate);
        while self.waiting.len() >= n {
            let part: Vec<i16> = self.waiting.drain(..n).collect();
            if self.sent.len() == COPY_AFTER {
                self.sent.pop_front();
            }
            self.sent.push_back(part);
            let to = match &self.to {
                Dest::Knocked(l) => l.lock().unwrap().filter(|t| t.1.elapsed() < KNOCK_LASTS).map(|t| t.0),
                Dest::Base(a) => Some(*a),
            };
            if let Some(to) = to {
                let mut v = Vec::with_capacity(SOUND_PACKET);
                v.extend(self.token.as_bytes());
                v.extend(self.seq.to_be_bytes());
                v.extend(rate.to_be_bytes());
                // This one, and the one COPY_AFTER - 1 before it
                for part in [self.sent.back(), self.sent.front()].into_iter().flatten() {
                    v.extend(part.iter().flat_map(|s| s.to_be_bytes()));
                }
                let _ = self.udp.send_to(&v, to);
            }
            self.seq = self.seq.wrapping_add(1);
        }
    }
}

/// How the sound fared on its way, counted where it arrives (since the connection began)
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct SoundStats {
    /// 5 ms slots played: with their own packet, with its copy, or with silence (lost)
    pub slots: u64,
    pub from_copy: u64,
    pub lost: u64,
    /// Packets that came after their slot had been filled with silence
    pub late: u64,
    /// The player ran dry in the middle of a sound
    pub underruns: u64,
    /// What the player keeps waiting, ms
    pub wait_ms: u32,
}

/// Puts the packets in order where they arrive, and covers what is lost for good.
#[derive(Default)]
struct Sorter {
    next: Option<u32>,
    /// Packets waiting for their turn, and whether only the copy came
    early: BTreeMap<u32, (Vec<f32>, bool)>,
    /// The last slots filled with silence, to know a late packet when it comes
    gone: VecDeque<u32>,
    pub stats: SoundStats,
    last: f32,
    fade_in: bool,
    /// Samples in a packet
    len: usize,
    /// Brings a low rate up before it is played
    up: crate::audio::Interpolator,
}

impl Sorter {
    /// Add what came; returns what can be played now.
    /// Add what came, at `rate`; returns what can be played now, and its rate. A missing packet
    /// is waited for while the player still has `wait_ms` of sound to cover it.
    fn take(&mut self, seq: u32, rate: u32, now: Vec<f32>, copy: Vec<f32>, wait_ms: u32) -> (Vec<f32>, u32) {
        // (5 ms a packet; 10 ms kept in hand)
        let hold = (wait_ms.saturating_sub(10) / 5).max(COPY_AFTER as u32) as i32;
        let part = self.add(seq, now, copy, hold);
        let mut out = Vec::with_capacity(part.len() * 4);
        let rate = self.up.run(&part, rate, &mut out);
        (out, rate)
    }

    fn add(&mut self, seq: u32, now: Vec<f32>, copy: Vec<f32>, hold: i32) -> Vec<f32> {
        if now.len() != self.len {
            // Another rate: start afresh
            self.len = now.len();
            self.next = None;
        }
        let ahead = |next: u32, s: u32| s.wrapping_sub(next) as i32;
        // The first, or the numbers start afresh
        let next = match self.next {
            Some(n) if ahead(n, seq).abs() < 200 => n,
            _ => {
                self.early.clear();
                seq
            }
        };
        if ahead(next, seq) < 0 && self.gone.contains(&seq) {
            self.stats.late += 1;
        }
        for (s, part, is_copy) in [(seq, now, false), (seq.wrapping_sub(COPY_AFTER as u32 - 1), copy, true)] {
            if ahead(next, s) >= 0 {
                self.early.entry(s).or_insert((part, is_copy));
            }
        }
        let mut next = next;
        let mut out = Vec::new();
        loop {
            if let Some((mut part, is_copy)) = self.early.remove(&next) {
                self.stats.slots += 1;
                self.stats.from_copy += u64::from(is_copy);
                if std::mem::take(&mut self.fade_in) {
                    for (i, v) in part.iter_mut().take(96).enumerate() {
                        *v *= i as f32 / 96.0;
                    }
                }
                self.last = part.last().copied().unwrap_or(0.0);
                out.extend(part);
            } else if ahead(next, seq) >= hold {
                // Neither it nor its copy came while the player could wait: fade to silence of
                // the same length, so that programs reading the time from the sound (WSJT-X) do
                // not see it jump
                self.stats.slots += 1;
                self.stats.lost += 1;
                if self.gone.len() == 64 {
                    self.gone.pop_front();
                }
                self.gone.push_back(next);
                out.extend((0..self.len).map(|i| self.last * 0.96f32.powi(i as i32)));
                self.last = 0.0;
                self.fade_in = true;
            } else {
                break;
            }
            next = next.wrapping_add(1);
        }
        self.next = Some(next);
        out
    }
}

/// A thread that reads a sound input, stopped when dropped
pub struct SoundJob {
    device: String,
    running: Arc<AtomicBool>,
    problem: Arc<Mutex<String>>,
}

impl SoundJob {
    pub fn start(device: &str, out: impl FnMut(&[f32], u32) + Send + 'static) -> Self {
        let job = SoundJob {
            device: device.to_string(),
            running: Arc::new(AtomicBool::new(true)),
            problem: Arc::default(),
        };
        let (device, running, problem) = (job.device.clone(), Arc::clone(&job.running), Arc::clone(&job.problem));
        thread::spawn(move || {
            audio::read_input(
                &device,
                &running,
                |text, ok| *problem.lock().unwrap() = if ok { String::new() } else { text },
                out,
            )
        });
        job
    }

    /// What is wrong with it ("" = nothing)
    pub fn problem(&self) -> String {
        self.problem.lock().unwrap().clone()
    }
}

impl Drop for SoundJob {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
    }
}

struct EndOfSession {
    guard: Arc<Mutex<Guard>>,
    stop: Arc<AtomicBool>,
}

impl Drop for EndOfSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let mut g = self.guard.lock().unwrap_or_else(|e| e.into_inner());
        if g.keyed.is_some() || g.kat.is_some() {
            g.trip("the connection ended");
        }
        g.amp.remote_gone();
        g.may_tx = false;
    }
}

fn session(mut conn: Conn, listener: &TcpListener, p: &BaseParts) -> Result<(), String> {
    let mut sent_state = String::new();
    let (mut state_at, mut looked_at) = (Instant::now() - STATE_MAX, Instant::now() - STATE_STEP);
    let mut sent_info: Option<BaseInfo> = None;
    let mut sent_station: Option<StationView> = None;
    let mut sent_amp: Option<Option<AmpView>> = None;
    p.shared.lock().unwrap().asks.clear();
    let (mut last_seq, mut sent, mut got) = (None, 0u64, 0u64);
    let mut last_pic = Instant::now() - Duration::from_secs(1);
    let mut rate = 0;
    let peer = conn.sock.peer_addr().map_err(|e| io_text(&e))?.ip();
    let mut sound: Option<SoundJob> = None;
    let mut logger = LoggerBase::new();
    let (quiet, mut own_tx) = (Arc::new(AtomicBool::new(false)), None::<Instant>);
    let low = Arc::new(AtomicU32::new(0));
    let guard = Arc::new(Mutex::new(Guard::new(p.tx.clone(), Arc::clone(&p.radio_out), p.tuner.clone(), p.amp.clone())));
    let listener_at: Listener = Arc::default();
    let udp = p.udp.try_clone().map_err(|e| io_text(&e))?;
    let stop = Arc::new(AtomicBool::new(false));
    // However this ends, the radio goes back to receive
    let _end = EndOfSession { guard: Arc::clone(&guard), stop: Arc::clone(&stop) };
    let (mut link_at, mut sent_link) = (Instant::now(), None::<SoundStats>);
    {
        let (token, guard, to) = (conn.token.clone(), Arc::clone(&guard), Arc::clone(&listener_at));
        thread::spawn(move || watch(&udp, peer, &token, &guard, &to, &stop));
    }
    while p.running.load(Ordering::SeqCst) {
        for (kind, body) in conn.receive()? {
            if kind != MSG {
                let (host, port) = p.shared.lock().unwrap().info.logger.clone();
                match kind {
                    PIPE => logger.pipe(&body, &host, port),
                    WSJTX => logger.wsjtx(&body, &host),
                    _ => {}
                }
                continue;
            }
            let msg: ToBase = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
            match msg {
                ToBase::Cat(c) => {
                    let radio = p.shared.lock().unwrap().info.radio;
                    if allowed(&c, radio) || c == CW_STOP || (is_cw_text(&c) && guard.lock().unwrap().cw_going()) {
                        let _ = p.tx.send(SerialCmd::Write(c));
                    }
                }
                ToBase::Pause(ms) => {
                    let _ = p.tx.send(SerialCmd::Pause(ms.min(1000)));
                }
                ToBase::Wake => {
                    let _ = p.tx.send(SerialCmd::Wake);
                }
                ToBase::Wants(w) => {
                    p.shared.lock().unwrap().wants = w;
                    // The window's thread sets the polling (see sync_display_flags)
                    p.ctx.request_repaint();
                }
                ToBase::Key(k, press) => {
                    let (busy, split) = {
                        let r = p.rig.lock().unwrap();
                        (r.is_tx, r.split_bands())
                    };
                    let mut sh = p.shared.lock().unwrap();
                    // (it says so again in a moment)
                    if k.is_some() && sh.switching.is_some_and(|t| Instant::now() < t) {
                        continue;
                    }
                    let mut g = guard.lock().unwrap();
                    g.split = split;
                    g.key(k, press, busy, Instant::now());
                    let keyed = g.keyed.as_ref().map(|k| k.key);
                    if sh.keyed != keyed {
                        sh.keyed = keyed;
                        p.ctx.request_repaint();
                    }
                }
                ToBase::Ask(a) => {
                    let mut sh = p.shared.lock().unwrap();
                    if sh.asks.len() < 20 {
                        sh.asks.push(a);
                    }
                    p.ctx.request_repaint();
                }
                ToBase::Amp(a) => {
                    // (to transmit with it, the remote must be allowed to transmit)
                    let may = p.shared.lock().unwrap().info.may_tx;
                    if may || !a.needs_tx() {
                        p.amp.ask(a, true);
                        p.ctx.request_repaint();
                    }
                }
                ToBase::KatTune(on) => {
                    let busy = p.rig.lock().unwrap().is_tx;
                    let mut g = guard.lock().unwrap();
                    g.busy = busy;
                    g.kat_tune(on, Instant::now());
                }
                ToBase::KatStill => {
                    if let Some(k) = &mut guard.lock().unwrap().kat {
                        k.1 = Instant::now();
                    }
                }
                ToBase::ClearCw => p.rig.lock().unwrap().cw_text.clear(),
                ToBase::Got(n) => got = n,
                ToBase::Alive | ToBase::Login { .. } => {}
            }
        }

        for (kind, body) in logger.poll() {
            conn.send_raw(kind, &body)?;
        }

        let (info, wants, held, station) = {
            let sh = p.shared.lock().unwrap();
            (sh.info.clone(), sh.wants, sh.held, sh.station.clone())
        };
        if station != sent_station {
            if let Some(v) = &station {
                conn.send(&ToRemote::Station(Box::new(v.clone())))?;
            }
            sent_station = station;
        }
        let amp = p.amp.is_set_up().then(|| p.amp.view());
        if sent_amp.as_ref() != Some(&amp) {
            conn.send(&ToRemote::Amp(amp.clone()))?;
            sent_amp = Some(amp);
        }
        // How the remote's sound fares on its way here, once a second when it changed
        if link_at.elapsed() >= Duration::from_secs(1) {
            link_at = Instant::now();
            let stats = guard.lock().unwrap().stats();
            if sent_link != Some(stats) {
                conn.send(&ToRemote::Link(stats))?;
                sent_link = Some(stats);
            }
        }
        let busy = p.rig.lock().unwrap().is_tx;
        let info = {
            let mut g = guard.lock().unwrap();
            g.busy = busy;
            g.may_tx = info.may_tx;
            if g.tx_problem != info.tx_problem {
                g.tx_problem = info.tx_problem.clone();
            }
            g.limit = Duration::from_millis(info.watchdog_ms.clamp(300, 1000) as u64);
            BaseInfo { keyed: g.keyed.as_ref().map(|k| k.key), trips: g.trips, trip_why: g.why.clone(), kat_tune: g.kat.is_some(), ..info }
        };
        if p.shared.lock().unwrap().keyed != info.keyed {
            p.shared.lock().unwrap().keyed = info.keyed;
            p.ctx.request_repaint();
        }
        // (not in CW: the band is heard between the letters)
        if info.keyed.is_some_and(|k| k != Key::Cw) {
            own_tx = Some(Instant::now());
        }
        quiet.store(own_tx.is_some_and(|t| t.elapsed() < OWN_TX_ENDS), Ordering::SeqCst);
        if held {
            let _ = conn.send(&ToRemote::Bye("disconnected at the base".into()));
            return Err("disconnected here".into());
        }

        // The spectrum
        if let Some(s) = p.pan.spectrum().filter(|_| info.pan != Pan::None && !wants.no_spectrum) {
            rate = s.rate;
            let due = last_pic.elapsed() >= Duration::from_millis(wants.spectrum_ms as u64);
            if last_seq != Some(s.seq) && sent.saturating_sub(got) < IN_FLIGHT && due {
                last_seq = Some(s.seq);
                last_pic = Instant::now();
                let (a, b, mode) = {
                    let st = p.rig.lock().unwrap();
                    (st.frequency, st.frequency_b, st.mode_a)
                };
                let offset = mode.and_then(|m| info.offsets.get(&m)).copied().unwrap_or(0);
                let center = s.center_hz.unwrap_or(a + offset as i64);
                // A little more than the screen, so tuning shows no empty edge
                let view = (info.pan == Pan::Iq)
                    .then(|| (if wants.on_b { b } else { a }, (wants.half_span.max(500) as f64 * 1.15) as i64));
                if let Some(v) = pack(&s, center, view) {
                    conn.send_raw(SPECTRUM, &v)?;
                    sent += 1;
                }
            }
        }

        // The sound
        low.store(wants.sound_rate, Ordering::Relaxed);
        let want = Some(info.sound_in.as_str()).filter(|d| wants.sound && !d.is_empty());
        if want != sound.as_ref().map(|s| s.device.as_str()) {
            sound = match (want, p.udp.try_clone()) {
                (Some(d), Ok(udp)) => {
                    let mut out = SoundSender::new(udp, &conn.token, Dest::Knocked(Arc::clone(&listener_at))).fewer(&low);
                    let quiet = Arc::clone(&quiet);
                    let mut silence = Vec::new();
                    Some(SoundJob::start(d, move |block, rate| {
                        if quiet.load(Ordering::SeqCst) {
                            silence.resize(block.len(), 0.0);
                            out.send(&silence, rate)
                        } else {
                            out.send(block, rate)
                        }
                    }))
                }
                _ => None,
            };
        }
        let sound_problem = if info.sound_in.is_empty() {
            "no sound input chosen in Setup at the base".to_string()
        } else {
            sound.as_ref().map(|s| s.problem.lock().unwrap().clone()).unwrap_or_default()
        };

        let info = BaseInfo {
            pan_rate: if info.pan == Pan::None { 0 } else { rate },
            sound_problem,
            wsjtx_problem: logger.problem(),
            ..info
        };
        if sent_info.as_ref() != Some(&info) {
            conn.send(&ToRemote::Info(info.clone()))?;
            sent_info = Some(info);
        }

        // The radio's state
        if looked_at.elapsed() >= STATE_STEP {
            looked_at = Instant::now();
            let now = serde_json::to_string(&*p.rig.lock().unwrap()).map_err(|e| e.to_string())?;
            if now != sent_state || state_at.elapsed() >= STATE_MAX {
                conn.send_raw(MSG, format!("{{\"State\":{}}}", now).as_bytes())?;
                sent_state = now;
                state_at = Instant::now();
            }
        }
        if conn.spoke.elapsed() >= ALIVE {
            conn.send(&ToRemote::Alive)?;
        }

        // One at a time: anyone else is told so
        if let Ok((sock, from)) = listener.accept() {
            if is_home(from.ip()) {
                if let Ok(mut c) = Conn::new(sock) {
                    let _ = c.send(&ToRemote::Refused("another remote is connected".into()));
                }
            }
        }
    }
    let _ = conn.send(&ToRemote::Bye("sharing was turned off at the base".into()));
    Ok(())
}

// ---------------------------------------------------------------------
// The remote
// ---------------------------------------------------------------------

#[derive(Default)]
struct LinkShared {
    info: Option<BaseInfo>,
    wants: Wants,
    clear_cw: bool,
    station: Option<StationView>,
    asks: Vec<Ask>,
    amp: Option<AmpView>,
    amp_asks: Vec<kpa500::Ask>,
    /// The KAT500's TUNE was clicked: start or stop; and when the window last wanted it going
    kat_tune: Option<bool>,
    kat_wanted: Option<Instant>,
    note: Option<(String, Instant)>,
    connected: bool,
    /// What is keyed here, and when the window last said so
    key: Option<(Key, Instant)>,
    /// How often something was keyed here
    presses: u32,
    out: SoundOut,
    logger: LoggerPort,
    logger_problem: String,
    logger_counts: (u32, u32),
    talk: Option<Talk>,
    wsjtx_said: Vec<Report>,
    /// What is wrong with the microphone or the sound from programs here ("" = nothing)
    out_problem: String,
    /// When sound last arrived
    sound_at: Arc<Mutex<Option<Instant>>>,
    /// How the sound fares: the radio's coming here, and this PC's at the base
    sound_in: SoundStats,
    sound_out: Option<SoundStats>,
}

/// The sound the remote sends
#[derive(Clone, PartialEq, Debug, Default)]
pub struct SoundOut {
    /// The microphone ("" = the PC's default input), and its gain
    pub mic: String,
    pub mic_gain: f32,
    /// Keep the microphone open (it takes a moment, and the first word would be lost)
    pub mic_ready: bool,
    /// The input that carries the sound of WSJT-X and the like ("" = none)
    pub programs: String,
}

/// The logger: the base's N3FJP stands at this port here (None: it does not)
type LoggerPort = Option<u16>;

/// The remote's side, shared by the window and the CAT worker (which runs it in place of a
/// COM port: see `comms::cat_worker`).
#[derive(Clone)]
pub struct Link {
    shared: Arc<Mutex<LinkShared>>,
    pan: iq::Tap,
    /// What plays the radio's sound here: the speaker, and the feed to other programs
    players: [Arc<Mutex<Player>>; 2],
    /// Plays here what a program is sending
    monitor: Arc<Mutex<Player>>,
    /// The loudest of the sound being sent, thousandths of full scale
    level: Arc<AtomicU32>,
    /// The same for the sound programs send, also while they are not keyed
    program_level: Arc<AtomicU32>,
    /// Samples a second for the sound sent from here (0: as the sound card)
    low: Arc<AtomicU32>,
    /// Where the Audio deck gets the radio's sound
    scope: Arc<Mutex<Option<Scoped>>>,
    ctx: egui::Context,
}

/// What the remote's UDP thread and the link share
#[derive(Default)]
struct Ear {
    stop: AtomicBool,
    /// The sound is wanted
    sound: AtomicBool,
    /// Something is keyed: keep telling the base
    keyed: AtomicBool,
    /// How the radio's sound fares on its way here
    stats: Mutex<SoundStats>,
    /// The Audio deck, when it is on screen
    scope: Arc<Mutex<Option<Scoped>>>,
}

/// Hands the Audio deck a piece of sound and its rate
pub type Scoped = Box<dyn Fn(&[f32], u32) + Send>;

/// The remote's UDP thread: knock and hand the sound that comes to the players, and tell the
/// base that something is still keyed (TCP may hold that up on a poor Wi-Fi).
fn hear(udp: &UdpSocket, base: SocketAddr, token: &str, players: &[Arc<Mutex<Player>>; 2], last: &Mutex<Option<Instant>>, ear: &Ear) {
    let mut knocked: Option<Instant> = None;
    let mut still = Instant::now() - KEY_STEP;
    let mut count = 0u32;
    let mut sorter = Sorter::default();
    let mut buf = [0u8; 2048];
    while !ear.stop.load(Ordering::SeqCst) {
        if ear.keyed.load(Ordering::SeqCst) && still.elapsed() >= KEY_STEP {
            still = Instant::now();
            count += 1;
            let _ = udp.send_to(&[token.as_bytes(), &count.to_be_bytes()].concat(), base);
        }
        if ear.sound.load(Ordering::SeqCst) && knocked.is_none_or(|t| t.elapsed() >= KNOCK) {
            let _ = udp.send_to(token.as_bytes(), base);
            knocked = Some(Instant::now());
        }
        let n = match udp.recv_from(&mut buf) {
            Ok((n, from)) if from == base => n,
            Ok(_) => continue,
            Err(e) => {
                // (nobody on that port yet, say: do not spin)
                if !matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) {
                    thread::sleep(Duration::from_millis(20));
                }
                continue;
            }
        };
        let v = &buf[..n];
        if n < TOKEN || &v[..TOKEN] != token.as_bytes() {
            continue;
        }
        let Some((seq, rate, part, copy)) = read_sound(v) else { continue };
        // (the feed to WSJT-X and VARA sets the pace: it matters most there)
        let wait = players[1].lock().unwrap().wait_ms();
        let (sound, rate) = sorter.take(seq, rate, part, copy, wait);
        {
            let p = players[1].lock().unwrap();
            *ear.stats.lock().unwrap() = SoundStats { underruns: p.underruns, wait_ms: p.wait_ms(), ..sorter.stats };
        }
        for p in players {
            p.lock().unwrap().push(sound.iter().copied(), rate);
        }
        if let Some(f) = ear.scope.lock().unwrap().as_ref() {
            f(&sound, rate);
        }
        *last.lock().unwrap() = Some(Instant::now());
    }
}

/// Stops its thread when the connection ends, however it ends
struct StopOnDrop(Arc<Ear>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.stop.store(true, Ordering::SeqCst);
    }
}

impl Link {
    pub fn new(pan: iq::Tap, players: [Arc<Mutex<Player>>; 2], monitor: Arc<Mutex<Player>>, ctx: egui::Context) -> Self {
        Link { shared: Arc::default(), scope: Arc::default(), pan, players, monitor, level: Arc::default(), program_level: Arc::default(), low: Arc::default(), ctx }
    }

    /// Sound has arrived from the base within the last second or so
    pub fn hears(&self) -> bool {
        self.shared.lock().unwrap().sound_at.lock().unwrap().is_some_and(|t| t.elapsed() < Duration::from_millis(1500))
    }

    /// What the base has, once it has said so
    pub fn info(&self) -> Option<BaseInfo> {
        self.shared.lock().unwrap().info.clone()
    }

    /// How the sound fares: the radio's arriving here, and this PC's arriving at the base
    pub fn sound_stats(&self) -> (SoundStats, Option<SoundStats>) {
        let s = self.shared.lock().unwrap();
        (s.sound_in, s.sound_out)
    }

    pub fn is_connected(&self) -> bool {
        self.shared.lock().unwrap().connected
    }

    /// The Audio deck gets the sound that arrives; None: it is not on screen
    pub fn set_scope(&self, scope: Option<Scoped>) {
        *self.scope.lock().unwrap() = scope;
    }

    pub fn set_wants(&self, wants: Wants) {
        self.low.store(wants.sound_rate, Ordering::Relaxed);
        self.shared.lock().unwrap().wants = wants;
    }

    /// What is keyed here now. Call every frame: it counts for a second.
    pub fn set_key(&self, key: Option<Key>) {
        let mut sh = self.shared.lock().unwrap();
        if key.is_some() && sh.key.map(|k| k.0) != key {
            sh.presses = sh.presses.wrapping_add(1);
        }
        sh.key = key.map(|k| (k, Instant::now()));
    }

    /// The antenna switch and KAT500 as the base sees them
    pub fn station(&self) -> Option<StationView> {
        self.shared.lock().unwrap().station.clone()
    }

    /// Ask the base to set the antenna switch or KAT500 (nothing while not connected)
    pub fn ask(&self, asks: Vec<Ask>, kat_tune: Option<bool>) {
        let mut sh = self.shared.lock().unwrap();
        if sh.connected {
            sh.asks.extend(asks);
            sh.kat_tune = kat_tune.or(sh.kat_tune);
        }
    }

    /// The base's KPA500, if it has one
    pub fn amp(&self) -> Option<AmpView> {
        self.shared.lock().unwrap().amp.clone()
    }

    pub fn ask_amp(&self, ask: kpa500::Ask) {
        let mut sh = self.shared.lock().unwrap();
        if sh.connected {
            sh.amp_asks.push(ask);
        }
    }

    /// The KAT500's tune goes on: call every frame, it counts for a second.
    pub fn kat_going(&self) {
        self.shared.lock().unwrap().kat_wanted = Some(Instant::now());
    }

    pub fn set_sound_out(&self, out: SoundOut) {
        self.shared.lock().unwrap().out = out;
    }

    pub fn set_logger(&self, port: LoggerPort) {
        self.shared.lock().unwrap().logger = port;
    }

    /// Why the base's N3FJP cannot stand in for one here ("" = it does, or is not wanted)
    pub fn logger_problem(&self) -> String {
        self.shared.lock().unwrap().logger_problem.clone()
    }

    /// WSJT-X's reports passed on to the base, and answers to them
    /// What another program here last said to N3FJP
    pub fn logger_talk(&self) -> Option<Talk> {
        self.shared.lock().unwrap().talk.clone()
    }

    pub fn logger_counts(&self) -> (u32, u32) {
        self.shared.lock().unwrap().logger_counts
    }

    /// What WSJT-X on this PC has reported since last asked
    pub fn wsjtx_said(&self) -> Vec<Report> {
        std::mem::take(&mut self.shared.lock().unwrap().wsjtx_said)
    }

    pub fn out_problem(&self) -> String {
        self.shared.lock().unwrap().out_problem.clone()
    }

    /// The loudest of the sound just sent: 1 is full scale
    pub fn level(&self) -> f32 {
        self.level.load(Ordering::Relaxed) as f32 / 1000.0
    }

    pub fn program_level(&self) -> f32 {
        self.program_level.load(Ordering::Relaxed) as f32 / 1000.0
    }

    pub fn clear_cw(&self) {
        self.shared.lock().unwrap().clear_cw = true;
    }

    /// Why something did nothing, for a few seconds
    pub fn note(&self) -> Option<String> {
        let sh = self.shared.lock().unwrap();
        sh.note.as_ref().filter(|n| n.1.elapsed() < Duration::from_secs(5)).map(|n| n.0.clone())
    }

    pub fn set_note(&self, text: &str) {
        self.shared.lock().unwrap().note = Some((text.to_string(), Instant::now()));
        self.ctx.request_repaint();
    }

    /// Work with the base at `host` until told to connect elsewhere (returned) or to end.
    pub fn run(
        &self,
        host: &str,
        port: u16,
        password: &str,
        rx: &Receiver<SerialCmd>,
        rig: &Mutex<RigState>,
        running: &AtomicBool,
    ) -> Option<CatTarget> {
        while running.load(Ordering::SeqCst) {
            let why = match self.connect(host, port, password, rx, rig, running) {
                Ok(next) => {
                    self.lost(rig, "Remote off");
                    return next;
                }
                Err(e) => e,
            };
            self.lost(rig, &format!("Base {}: {}", host, why));
            // Commands given meanwhile are dropped: doing them later would surprise
            let since = Instant::now();
            while since.elapsed() < RETRY && running.load(Ordering::SeqCst) {
                while let Ok(cmd) = rx.try_recv() {
                    if let SerialCmd::Reconnect(t) = cmd {
                        return Some(t);
                    }
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
        None
    }

    fn lost(&self, rig: &Mutex<RigState>, why: &str) {
        {
            let mut sh = self.shared.lock().unwrap();
            sh.connected = false;
            sh.key = None;
            sh.station = None;
            sh.asks.clear();
            sh.amp = None;
            sh.amp_asks.clear();
            (sh.kat_tune, sh.kat_wanted) = (None, None);
        }
        self.pan.put(None, why, false);
        let mut st = rig.lock().unwrap();
        st.connected = false;
        st.is_tx = false;
        st.status_msg = why.to_string();
        drop(st);
        self.ctx.request_repaint();
    }

    fn connect(
        &self,
        host: &str,
        port: u16,
        password: &str,
        rx: &Receiver<SerialCmd>,
        rig: &Mutex<RigState>,
        running: &AtomicBool,
    ) -> Result<Option<CatTarget>, String> {
        if host.is_empty() {
            return Err("no address set".into());
        }
        let addr = (host, port)
            .to_socket_addrs()
            .ok()
            .and_then(|mut a| a.find(|a| a.is_ipv4()))
            .ok_or("address not found")?;
        let sock = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).map_err(|e| match e.kind() {
            ErrorKind::ConnectionRefused => "not sharing (check the port there)".to_string(),
            _ => "does not answer (is it on, and is its firewall letting this in?)".to_string(),
        })?;
        let mut conn = Conn::new(sock).map_err(|e| io_text(&e))?;
        let theirs = match conn.expect(running)? {
            ToRemote::Hello { proto: PROTO, nonce, .. } => nonce,
            ToRemote::Hello { version, .. } => return Err(format!("runs {}: both PCs need the same version", version)),
            ToRemote::Refused(why) => return Err(why),
            _ => return Err("a different version answered".into()),
        };
        let mine = nonce()?;
        conn.send(&ToBase::Login {
            proto: PROTO,
            name: pc_name(),
            nonce: mine.clone(),
            proof: proof(password.trim(), "remote", &theirs, &mine),
        })?;
        match conn.expect(running)? {
            ToRemote::Welcome { proof: p } if same(&p, &proof(password.trim(), "base", &theirs, &mine)) => {}
            ToRemote::Refused(why) => return Err(why),
            _ => return Err("it does not know the password".into()),
        }

        *rig.lock().unwrap() = RigState::default();
        self.shared.lock().unwrap().connected = true;
        let token = sound_token(password.trim(), &theirs, &mine);
        let low = Arc::clone(&self.low);
        let sound_at = Arc::clone(&self.shared.lock().unwrap().sound_at);
        let ear = StopOnDrop(Arc::new(Ear { scope: Arc::clone(&self.scope), ..Default::default() }));
        let udp = UdpSocket::bind("0.0.0.0:0").map_err(|e| io_text(&e))?;
        udp.set_read_timeout(Some(Duration::from_millis(20))).map_err(|e| io_text(&e))?;
        {
            let (players, flags, token) = (self.players.clone(), Arc::clone(&ear.0), token.clone());
            let udp = udp.try_clone().map_err(|e| io_text(&e))?;
            thread::spawn(move || hear(&udp, addr, &token, &players, &sound_at, &flags));
        }
        // Reads a sound input and sends it while `gate` is open
        let sender = |device: &str, gate: &Arc<AtomicBool>, gain: &Arc<AtomicU32>, level: &Arc<AtomicU32>, monitor: Option<Arc<Mutex<Player>>>| -> Option<SoundJob> {
            let mut out = SoundSender::new(udp.try_clone().ok()?, &token, Dest::Base(addr)).fewer(&low);
            let (gate, gain, level) = (Arc::clone(gate), Arc::clone(gain), Arc::clone(level));
            let mut was_open = false;
            Some(SoundJob::start(device, move |block, rate| {
                let open = gate.load(Ordering::SeqCst);
                if let Some(m) = monitor.as_ref().filter(|_| open || was_open) {
                    let mut m = m.lock().unwrap();
                    if open {
                        m.push(block.iter().copied(), rate);
                    } else {
                        m.clear();
                    }
                }
                was_open = open;
                if !open {
                    out.waiting.clear();
                }
                let gain = gain.load(Ordering::Relaxed) as f32 / 1000.0;
                let block: Vec<f32> = block.iter().map(|v| v * gain).collect();
                let peak = block.iter().fold(0.0f32, |m, v| m.max(v.abs()));
                level.store((peak * 1000.0) as u32, Ordering::Relaxed);
                if open {
                    out.send(&block, rate);
                }
            }))
        };
        let (mic_gate, mic_gain) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicU32::new(1000)));
        let (data_gate, unity) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicU32::new(1000)));
        let (mut mic, mut programs): (Option<SoundJob>, Option<SoundJob>) = (None, None);
        let mut had_sound: (Option<Key>, Instant) = (None, Instant::now());
        // PTT from the Hamlib server here, and since when
        let mut ptt: (bool, Option<Instant>) = (false, None);
        let mut trips = 0;
        let mut logger: Option<LoggerRemote> = None;
        let mut keyed: Option<Key> = None;
        let mut key_at = Instant::now();
        let mut kat_at = Instant::now();
        let mut radio = None;
        let mut told: Option<Wants> = None;
        let mut spectra = 0u64;
        let mut queue: VecDeque<SerialCmd> = VecDeque::new();
        while running.load(Ordering::SeqCst) {
            let mut fresh = false;
            self.shared.lock().unwrap().sound_in = *ear.0.stats.lock().unwrap();
            for (kind, body) in conn.receive()? {
                fresh = true;
                if kind == PIPE || kind == WSJTX {
                    match &mut logger {
                        Some(l) if kind == PIPE => l.pipe(&body),
                        Some(l) => l.answer(&body),
                        None => {}
                    }
                    continue;
                }
                if kind == SPECTRUM {
                    spectra += 1;
                    if let Some(s) = unpack(&body) {
                        self.pan.put(Some(s), &format!("Spectrum from {}", host), true);
                    }
                    continue;
                }
                match serde_json::from_slice(&body).map_err(|e| e.to_string())? {
                    ToRemote::State(mut new) => {
                        let mut st = rig.lock().unwrap();
                        // (these two are for the window, which takes them)
                        new.band_id = new.band_a;
                        new.mode_id = new.mode_a;
                        new.status_msg = format!("{} at {}", new.status_msg, host);
                        // (WSJT-X asks whether its PTT took before that has been there and back)
                        if ptt.1.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
                            new.is_tx = ptt.0;
                        }
                        *st = *new;
                    }
                    ToRemote::Info(i) => {
                        radio = Some(i.radio);
                        if i.trips > trips {
                            ptt = (false, None);
                        }
                        trips = i.trips;
                        if !i.pan_problem.is_empty() {
                            self.pan.put(None, &format!("Base: {}", i.pan_problem), false);
                        }
                        self.shared.lock().unwrap().info = Some(i);
                    }
                    ToRemote::Amp(v) => self.shared.lock().unwrap().amp = v,
                    ToRemote::Station(v) => self.shared.lock().unwrap().station = Some(*v),
                    ToRemote::Bye(why) => return Err(why),
                    ToRemote::Link(s) => self.shared.lock().unwrap().sound_out = Some(s),
                    _ => {}
                }
            }
            if spectra > 0 && fresh {
                conn.send(&ToBase::Got(spectra))?;
            }
            if fresh {
                self.ctx.request_repaint();
            }

            let port = self.shared.lock().unwrap().logger;
            if port != logger.as_ref().map(|l| l.port) {
                drop(logger.take()); // (frees the port first)
                logger = port.map(|p| LoggerRemote::new(p, WSJTX_PORTS));
                self.shared.lock().unwrap().logger_problem =
                    logger.as_ref().map_or(String::new(), |l| l.problem.clone());
            }
            for (kind, body) in logger.iter_mut().flat_map(|l| l.poll()) {
                conn.send_raw(kind, &body)?;
            }
            {
                let mut sh = self.shared.lock().unwrap();
                sh.logger_counts = logger.as_ref().map_or((0, 0), |l| l.counts);
                sh.talk = logger.as_ref().and_then(|l| l.talk.clone());
                if let Some(l) = logger.as_mut().filter(|l| !l.said.is_empty()) {
                    sh.wsjtx_said.append(&mut l.said);
                    self.ctx.request_repaint();
                }
            }
            // (commands first, then the key: CW text must not go ahead of the word that CW is keyed)
            queue.extend(rx.try_iter());
            // Keyed only while the window keeps saying so: if it hangs, nobody could stop it
            let (key, press) = {
                let sh = self.shared.lock().unwrap();
                (sh.key, sh.presses)
            };
            let want = key.filter(|k| k.1.elapsed() < Duration::from_secs(1)).map(|k| k.0);
            let want = want.or(ptt.0.then_some(Key::Data));
            if want != keyed || (want.is_some() && key_at.elapsed() >= KEY_STEP) {
                keyed = want;
                key_at = Instant::now();
                conn.send(&ToBase::Key(want, press))?;
            }
            let (asks, kat_tune, kat_wanted) = {
                let mut sh = self.shared.lock().unwrap();
                (std::mem::take(&mut sh.asks), sh.kat_tune.take(), sh.kat_wanted)
            };
            for a in asks {
                conn.send(&ToBase::Ask(a))?;
            }
            let amp_asks = std::mem::take(&mut self.shared.lock().unwrap().amp_asks);
            for a in amp_asks {
                conn.send(&ToBase::Amp(a))?;
            }
            if let Some(on) = kat_tune {
                conn.send(&ToBase::KatTune(on))?;
            }
            let kat = kat_wanted.is_some_and(|t| t.elapsed() < Duration::from_secs(1));
            if kat && kat_at.elapsed() >= KEY_STEP {
                kat_at = Instant::now();
                conn.send(&ToBase::KatStill)?;
            }
            ear.0.keyed.store(want.is_some() || kat, Ordering::SeqCst);
            // The sound for it
            let sound_key = keyed.filter(|k| k.has_sound());
            if sound_key.is_some() {
                had_sound = (sound_key, Instant::now());
            } else if had_sound.1.elapsed() >= REMOTE_TAIL {
                had_sound.0 = None;
            }
            let out = self.shared.lock().unwrap().out.clone();
            mic_gain.store((out.mic_gain * 1000.0) as u32, Ordering::Relaxed);
            // Programs get no received sound while they send: so one virtual cable can serve both
            // ways, and the radio is not sent what it just received
            let sending = had_sound.0 == Some(Key::Data);
            self.players[1].lock().unwrap().volume = if sending { 0.0 } else { 1.0 };
            // (the cable still holds a moment of received sound just after keying)
            let since = ptt.1.map_or(Duration::ZERO, |t| t.elapsed());
            data_gate.store(sending && (!ptt.0 || since >= CABLE_EMPTIES), Ordering::SeqCst);
            mic_gate.store(had_sound.0 == Some(Key::Voice), Ordering::SeqCst);
            let want_mic = (out.mic_ready || had_sound.0 == Some(Key::Voice)).then_some(out.mic.as_str());
            if want_mic != mic.as_ref().map(|j| j.device.as_str()) {
                mic = want_mic.and_then(|d| sender(d, &mic_gate, &mic_gain, &self.level, None));
            }
            let may_tx = self.shared.lock().unwrap().info.as_ref().is_some_and(|i| i.may_tx);
            let want_programs = Some(out.programs.as_str()).filter(|d| may_tx && !d.is_empty());
            if want_programs != programs.as_ref().map(|j| j.device.as_str()) {
                programs = want_programs.and_then(|d| sender(d, &data_gate, &unity, &self.program_level, Some(Arc::clone(&self.monitor))));
            }
            if had_sound.0.is_none() && mic.is_none() {
                self.level.store(0, Ordering::Relaxed);
            }
            if programs.is_none() {
                self.program_level.store(0, Ordering::Relaxed);
            }
            {
                let problem = [&mic, &programs].into_iter().flatten().map(|j| j.problem.lock().unwrap().clone());
                let problem = problem.into_iter().find(|p| !p.is_empty()).unwrap_or_default();
                let mut sh = self.shared.lock().unwrap();
                if sh.out_problem != problem {
                    sh.out_problem = problem;
                }
            }
            while let Some(cmd) = queue.pop_front() {
                match cmd {
                    // (the analyzer is for the shack only)
                    SerialCmd::Sweep(_, live) => live.finish(crate::analyzer::End::Failed("Only at the shack PC.".into())),
                    SerialCmd::Reconnect(t) => return Ok(Some(t)),
                    SerialCmd::Write(c) if radio.is_some_and(|r| allowed(&c, r)) || is_cw_text(&c) || c == CW_STOP => conn.send(&ToBase::Cat(c))?,
                    SerialCmd::Write(c) => {
                        // Only what was clicked deserves a word, not the window's own reads
                        if ["TX", "SWH16", "MN"].iter().any(|p| c.starts_with(p)) {
                            self.set_note("Not available from the remote yet");
                        }
                    }
                    SerialCmd::Pause(ms) => conn.send(&ToBase::Pause(ms))?,
                    SerialCmd::Wake => conn.send(&ToBase::Wake)?,
                    SerialCmd::Ptt(on) => {
                        let info = self.shared.lock().unwrap().info.clone().unwrap_or_default();
                        let why = if !info.may_tx {
                            "the base does not let the remote transmit (its Setup)"
                        } else if !info.tx_problem.is_empty() {
                            &info.tx_problem
                        } else if out.programs.is_empty() {
                            "choose \"Sound from WSJT-X\" in Setup"
                        } else {
                            ""
                        };
                        if on && !why.is_empty() {
                            self.set_note(&format!("PTT from a program refused: {}", why));
                        }
                        let on = on && why.is_empty();
                        if on && !ptt.0 {
                            let mut sh = self.shared.lock().unwrap();
                            sh.presses = sh.presses.wrapping_add(1);
                        }
                        ptt = (on, Some(Instant::now()));
                        rig.lock().unwrap().is_tx = ptt.0;
                    }
                }
            }
            let (wants, clear) = {
                let mut sh = self.shared.lock().unwrap();
                (sh.wants, std::mem::take(&mut sh.clear_cw))
            };
            if told != Some(wants) {
                conn.send(&ToBase::Wants(wants))?;
                told = Some(wants);
                ear.0.sound.store(wants.sound, Ordering::SeqCst);
            }
            if clear {
                conn.send(&ToBase::ClearCw)?;
            }
            if conn.spoke.elapsed() >= ALIVE {
                conn.send(&ToBase::Alive)?;
            }
        }
        Ok(None)
    }
}

fn pc_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .or_else(|_| std::fs::read_to_string("/etc/hostname").map(|s| s.trim().to_string()))
        .unwrap_or_default()
}

/// This PC's address on the home network, to type in at the remote. (Nothing is sent: it only
/// asks which way a packet would leave.)
pub fn my_address() -> Option<IpAddr> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.168.255.254:9").ok()?;
    s.local_addr().ok().map(|a| a.ip()).filter(|ip| !ip.is_unspecified())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn nothing_that_transmits_gets_through() {
        let all = [Radio::K3, Radio::KX3, Radio::FT710, Radio::FT891];
        for r in all {
            for bad in [
                "TX;", "TX1;", "KY CQ;", "KYA;", "SWH16;", "FA;TX;", "FA00014074000;TX;", "SWH16", "FA", "FA;TX",
                "~TX1;", "~MX1;", "~SS0550000;~TX1;", "MN135;", "#SPN;", "SWT99;", "SWTx;", "SWH;", "~KY05;", "~AC002;",
                "FA000140KY;", "TB;", "PC1x0;", "AN2;", "tx;", " TX;", "\nTX;", "SWH016;", "SWH+16;", "FA;;TX;",
            ] {
                assert!(!allowed(bad, r), "{} on {:?}", bad, r);
            }
            // Every switch number there could be
            let sw = r.switches();
            assert!(!(0..100).any(|n| n == sw.tune && allowed(&format!("SWH{:02};", n), r)));
            let open = (0..100)
                .flat_map(|n| [format!("SWT{:02};", n), format!("SWH{:02};", n)])
                .filter(|c| allowed(c, r))
                .count();
            assert!(open <= 8, "{:?} {}", r, open);
            for good in [
                "FA00014074000;FA;", "FB00007030000;FB;BN$;", "MD3;", "MD$2;MD$;", "BN05;", "BW0050;BW;IS;", "IS 9999;IS;",
                "UP3;FA;", "DNB3;FB;", "NB1;NB;", "K31;DS;K30;", "AN;GT;PA;RA;BW;IS;CW;VX;NB;IC;", "KS022;KS;", "PA+;", "RX;", "K22;PC;K20;", "PC050;PC;", "MG030;MG;", "XL050;TL;", "CP010;CP;", "XP1;TL;", "K22;PC0250;PC;K20;",
            ] {
                assert!(allowed(good, r), "{} on {:?}", good, r);
            }
            assert!(allowed(&format!("SWT{};FA;FB;", sw.swap_ab), r) && allowed(sw.nr, r) && allowed(sw.ntch, r));
        }
        assert!(allowed("~SS0550000;", Radio::FT710) && !allowed("~SS0550000;", Radio::K3));
        assert!(!allowed("~SS0640000;", Radio::FT710));
    }

    #[test]
    fn spectra_are_cut_and_keep_their_frequencies() {
        // A carrier 12 kHz up in 256 kHz of I/Q
        let n = 16_384;
        let mut db = vec![-120.0; n];
        db[(n as f64 * (0.5 + 12_000.0 / 256_000.0)) as usize] = -33.25;
        let s = Spectrum { db, rate: 256_000, seq: 7, center_hz: None };
        for half in [5_000i64, 12_500, 25_000, 100_000, 500_000] {
            let u = unpack(&pack(&s, 14_100_000, Some((14_110_000, half))).unwrap()).unwrap();
            assert!(u.seq == 7 && u.db.len() <= MAX_POINTS);
            let (f, db) = u.strongest(-1e9, 1e9, 0.0).unwrap();
            let at = u.center_hz.unwrap() as f64 + f;
            let step = u.rate as f64 / u.db.len() as f64;
            assert!((at - 14_112_000.0).abs() <= step.max(16.0), "{} at {}", half, at);
            assert!((db + 33.25).abs() < 0.02);
        }
        assert!(pack(&s, 14_100_000, Some((7_000_000, 5_000))).is_none());
        assert!(unpack(&[0; 10]).is_none() && unpack(&[0; 60]).is_none());
    }

    struct Setup {
        base: Base,
        amp: Kpa,
        base_rx: Receiver<SerialCmd>,
        base_rig: Arc<Mutex<RigState>>,
        base_pan: iq::Tap,
        tx: Sender<SerialCmd>,
        rig: Arc<Mutex<RigState>>,
        link: Link,
        running: Arc<AtomicBool>,
        worker: Option<JoinHandle<Option<CatTarget>>>,
    }

    fn connect(port: u16, password: &str) -> Setup {
        let ctx = egui::Context::default();
        let (btx, base_rx) = mpsc::channel();
        let base_rig = Arc::new(Mutex::new(RigState::default()));
        let base_pan = iq::Tap::default();
        let mut base = Base::default();
        let amp = Kpa::default();
        base.set_info(BaseInfo { radio: Radio::FT710, pan: Pan::Scope, ..Default::default() });
        base.start(port, "secret", Arc::clone(&base_rig), btx, base_pan.clone(), Default::default(), Default::default(), amp.clone(), ctx.clone());
        assert!(base.is_running(), "{}", base.status().0);
        let (tx, rx) = mpsc::channel();
        let rig = Arc::new(Mutex::new(RigState::default()));
        let link = Link::new(iq::Tap::default(), Default::default(), Default::default(), ctx);
        let running = Arc::new(AtomicBool::new(true));
        let worker = {
            let (link, rig, running, password) = (link.clone(), Arc::clone(&rig), Arc::clone(&running), password.to_string());
            Some(thread::spawn(move || link.run("127.0.0.1", port, &password, &rx, &rig, &running)))
        };
        Setup { base, amp, base_rx, base_rig, base_pan, tx, rig, link, running, worker }
    }

    fn wait(what: &str, f: impl Fn() -> bool) {
        let t = Instant::now();
        while !f() {
            assert!(t.elapsed() < Duration::from_secs(8), "waited for: {}", what);
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_remote_runs_the_radio() {
        let mut s = connect(45_401, "secret");
        wait("radio", || s.link.info().is_some_and(|i| i.radio == Radio::FT710));
        assert!(s.link.is_connected() && s.base.peer().is_some());
        // State down
        {
            let mut st = s.base_rig.lock().unwrap();
            (st.frequency, st.mode_a, st.connected) = (7_030_000, Some(3), true);
            st.add_cw_text("CQ DE W1AW");
        }
        wait("state", || {
            let st = s.rig.lock().unwrap();
            st.frequency == 7_030_000 && st.mode_id == Some(3) && st.connected && st.cw_text == "CQ DE W1AW"
        });
        // Spectrum down
        s.base_pan.put(
            Some(Spectrum { db: vec![-100.0; 850], rate: 53_475, seq: 3, center_hz: Some(7_030_000) }),
            "",
            true,
        );
        wait("spectrum", || s.link.pan.spectrum().is_some_and(|p| p.seq == 3 && p.db.len() == 850 && p.rate == 53_475));
        // Commands up, and nothing that keys the radio
        for c in ["SWH16;", "KY TEST;", "FA00007040000;FA;"] {
            s.tx.send(SerialCmd::Write(c.into())).unwrap();
        }
        s.tx.send(SerialCmd::Ptt(true)).unwrap();
        s.tx.send(SerialCmd::Write("MD2;".into())).unwrap();
        let got: Vec<String> = (0..2)
            .map(|_| match s.base_rx.recv_timeout(Duration::from_secs(5)).unwrap() {
                SerialCmd::Write(c) => c,
                _ => panic!("something else came through"),
            })
            .collect();
        assert_eq!(got, ["FA00007040000;FA;", "MD2;"]);
        // TUNE, not allowed at first
        s.link.set_key(Some(Key::Tune));
        wait("refusal", || s.link.info().is_some_and(|i| i.trips == 1 && i.trip_why.contains("not allowed")));
        assert!(s.base_rx.try_recv().is_err());
        s.link.set_key(None);
        s.base.set_info(BaseInfo { radio: Radio::FT710, pan: Pan::Scope, may_tx: true, watchdog_ms: 500, ..Default::default() });
        wait("allowed", || s.link.info().is_some_and(|i| i.may_tx));
        let next = |what: &str| match s.base_rx.recv_timeout(Duration::from_secs(5)).expect(what) {
            SerialCmd::Write(c) => c,
            SerialCmd::Ptt(on) => format!("ptt {}", on),
            _ => panic!("{}", what),
        };
        s.link.set_key(Some(Key::Tune));
        assert_eq!(next("tune"), "SWH16;");
        // Kept up for longer than the watchdog's time
        for _ in 0..15 {
            s.link.set_key(Some(Key::Tune));
            thread::sleep(Duration::from_millis(100));
        }
        assert!(s.base_rx.try_recv().is_err() && s.base.keyed() == Some(Key::Tune));
        s.link.set_key(None);
        assert_eq!((next("off"), next("off")), ("ptt false".into(), CW_STOP.into()));
        // The window hangs: it is off within a second and a bit
        s.link.set_key(Some(Key::Tune));
        assert_eq!(next("tune again"), "SWH16;");
        let t = Instant::now();
        assert_eq!((next("off by itself"), next("off by itself")), ("ptt false".into(), CW_STOP.into()));
        assert!(t.elapsed() < Duration::from_millis(1400), "{:?}", t.elapsed());
        // CW text goes through while CW is keyed, and only then
        s.tx.send(SerialCmd::Write("KY NO;KY;".into())).unwrap();
        thread::sleep(Duration::from_millis(200));
        assert!(s.base_rx.try_recv().is_err());
        s.link.set_key(Some(Key::Cw));
        wait("cw", || s.base.keyed() == Some(Key::Cw));
        s.tx.send(SerialCmd::Write("KY CQ DE W1AW ;KY;".into())).unwrap();
        assert_eq!(next("text"), "KY CQ DE W1AW ;KY;");
        s.link.set_key(None);
        wait("cw done", || s.base.keyed().is_none());
        assert!(s.base_rx.try_recv().is_err(), "the text plays to its end");
        // Sent away while tuning: unkeyed at once
        s.link.set_key(Some(Key::Tune));
        assert_eq!(next("tune"), "SWH16;");
        s.base.hold(true);
        assert_eq!((next("off"), next("off")), ("ptt false".into(), CW_STOP.into()));
        s.base.hold(false);
        wait("back again", || s.link.is_connected());
        assert!(s.link.note().is_some());
        // The base's N3FJP, on the remote's localhost
        let n3fjp = TcpListener::bind("127.0.0.1:0").unwrap();
        let info = BaseInfo {
            radio: Radio::FT710,
            pan: Pan::Scope,
            may_tx: true,
            watchdog_ms: 500,
            logger: ("127.0.0.1".into(), n3fjp.local_addr().unwrap().port()),
            ..Default::default()
        };
        s.base.set_info(info);
        s.link.set_logger(Some(45_411));
        wait("logger port", || TcpStream::connect("127.0.0.1:45411").is_ok());
        let (probe, _) = n3fjp.accept().unwrap();
        drop(probe);
        let mut program = TcpStream::connect("127.0.0.1:45411").unwrap();
        program.write_all(b"<CMD><PROGRAM></CMD>\r\n").unwrap();
        let (mut at_base, _) = n3fjp.accept().unwrap();
        at_base.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut b = [0u8; 64];
        let n = at_base.read(&mut b).unwrap();
        assert_eq!(&b[..n], b"<CMD><PROGRAM></CMD>\r\n");
        // A long answer, whole and in order; then N3FJP closes
        let answer: Vec<u8> = (0..300_000u32).map(|i| (i * 7 % 251) as u8).collect();
        {
            let answer = answer.clone();
            thread::spawn(move || at_base.write_all(&answer));
        }
        program.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut got = Vec::new();
        program.read_to_end(&mut got).unwrap();
        assert!(got == answer, "{} of {} bytes", got.len(), answer.len());
        s.link.set_logger(None);
        wait("port given back", || TcpStream::connect("127.0.0.1:45411").is_err());
        // What is on the remote's screen
        s.link.set_wants(Wants { meters: true, ..Default::default() });
        wait("wants", || s.base.wants().meters);
        // Sent away at the base, and kept out until allowed again
        s.base.hold(true);
        wait("disconnect", || !s.link.is_connected() && s.base.peer().is_none() && !s.base.wants().meters);
        thread::sleep(RETRY + Duration::from_millis(500));
        assert!(!s.link.is_connected() && !s.rig.lock().unwrap().connected);
        s.base.hold(false);
        wait("back", || s.link.is_connected());
        // Back to a COM port
        s.tx.send(SerialCmd::Reconnect(CatTarget::Hamlib { host: "x".into(), port: 1 })).unwrap();
        let next = s.worker.take().unwrap().join().unwrap();
        assert!(matches!(next, Some(CatTarget::Hamlib { .. })));
        s.base.stop();
    }

    #[test]
    fn sound_goes_to_the_one_who_knocks() {
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (base, peer) = (udp.local_addr().unwrap(), "127.0.0.1".parse().unwrap());
        let token = sound_token("secret", "a", "b");
        assert_eq!(token.len(), TOKEN);
        udp.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        let (tx, _rx) = mpsc::channel();
        let (guard, to, off) = (Arc::new(Mutex::new(Guard::new(tx, Default::default(), Tuner::default(), Kpa::default()))), Listener::default(), Arc::new(AtomicBool::new(false)));
        {
            let (udp, token, guard, to, off) =
                (udp.try_clone().unwrap(), token.clone(), Arc::clone(&guard), Arc::clone(&to), Arc::clone(&off));
            thread::spawn(move || watch(&udp, peer, &token, &guard, &to, &off));
        }
        let mut out = SoundSender::new(udp, &token, Dest::Knocked(Arc::clone(&to)));
        out.seq = u32::MAX - 20;
        // Nothing goes out to nobody, nor to somebody with another token
        let other = UdpSocket::bind("127.0.0.1:0").unwrap();
        other.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        other.send_to(sound_token("Secret", "a", "b").as_bytes(), base).unwrap();
        thread::sleep(Duration::from_millis(50));
        out.send(&[0.5; 480], 48_000);
        assert!(to.lock().unwrap().is_none() && other.recv(&mut [0; 2048]).is_err());

        let players: [Arc<Mutex<Player>>; 2] = Default::default();
        let (at, flags) = (Arc::new(Mutex::new(None)), Arc::new(Ear::default()));
        flags.sound.store(true, Ordering::SeqCst);
        let ear = {
            let (players, at, flags) = (players.clone(), Arc::clone(&at), Arc::clone(&flags));
            let mine = UdpSocket::bind("127.0.0.1:0").unwrap();
            mine.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
            thread::spawn(move || hear(&mine, base, &token, &players, &at, &flags))
        };
        // 48 kHz in, 44.1 kHz out, the packet count running over on the way
        let mut got = [Vec::new(), Vec::new()];
        for i in 0..60 {
            if i == 40 {
                out.seq = out.seq.wrapping_add(2); // two packets lost
            }
            out.send(&[0.5; 480], 48_000);
            thread::sleep(Duration::from_millis(10));
            for (p, g) in players.iter().zip(&mut got) {
                let mut b = [0.0; 441];
                p.lock().unwrap().pull(&mut b, 44_100);
                g.extend(b);
            }
        }
        flags.stop.store(true, Ordering::SeqCst);
        off.store(true, Ordering::SeqCst);
        ear.join().unwrap();
        assert!(at.lock().unwrap().is_some());
        for g in got {
            assert!(g.iter().filter(|v| (**v - 0.5).abs() < 0.01).count() > 44_100 / 4, "sound missing");
        }
    }

    /// VarAC and others connect, send the contact and hang up at once
    #[test]
    fn a_contact_sent_in_one_breath_arrives() {
        use std::io::{Read, Write};
        let n3fjp = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = n3fjp.local_addr().unwrap().port();
        let log = thread::spawn(move || {
            (0..3)
                .map(|_| {
                    let mut s = n3fjp.accept().unwrap().0;
                    s.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
                    // (it says something first, that nobody reads)
                    let _ = s.write_all(b"<CMD><HELLO></CMD>");
                    let mut v = Vec::new();
                    let _ = s.read_to_end(&mut v);
                    String::from_utf8(v).unwrap()
                })
                .collect::<Vec<_>>()
        });
        let (mut base, mut remote) = (LoggerBase::new(), LoggerRemote::new(45_431, [45_432, 45_434]));
        let contact = |n: usize| format!("<CMD><ADDADIFRECORD><VALUE>{}<EOR></VALUE></CMD>", "x".repeat(n * 40_000 + 10));
        for n in 0..3 {
            let mut s = TcpStream::connect("127.0.0.1:45431").unwrap();
            let text = contact(n);
            let w = thread::spawn(move || s.write_all(text.as_bytes()).unwrap());
            // As when Wi-Fi holds it up and then brings all of it in one go
            let mut held = Vec::new();
            for i in 0..40 {
                held.extend(remote.poll());
                if i == 20 || i > 30 {
                    for (_, body) in held.drain(..) {
                        base.pipe(&body, "127.0.0.1", port);
                    }
                }
                for (_, body) in base.poll() {
                    remote.pipe(&body);
                }
                thread::sleep(Duration::from_millis(5));
            }
            w.join().unwrap();
            let talk = remote.talk.clone().unwrap();
            assert!(talk.sent.starts_with("<CMD><ADDADIF") && talk.sent.len() <= TALK);
            assert_eq!(talk.answer, "<CMD><HELLO></CMD>");
        }
        for _ in 0..500 {
            base.poll();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(base.pipes.socks.is_empty() && base.coming.is_empty());
        assert!(log.is_finished(), "a contact never came");
        assert_eq!(log.join().unwrap(), [contact(0), contact(1), contact(2)]);
    }

    #[test]
    fn wsjtx_reports_go_through_and_back() {
        // N3FJP's side: on WSJT-X's port, another address of this PC
        let n3fjp = UdpSocket::bind(("127.0.0.2", WSJTX_PORTS[0])).unwrap();
        n3fjp.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let (mut base, mut remote) = (LoggerBase::new(), LoggerRemote::new(45_421, [45_422, 45_424]));
        assert!(remote.problem.is_empty(), "{}", remote.problem);
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        sock.send_to(&wsjtx::tests::status("FT8", "w1aw"), "127.0.0.1:45422").unwrap();
        thread::sleep(Duration::from_millis(50));
        for (kind, body) in remote.poll() {
            assert_eq!(kind, WSJTX);
            base.wsjtx(&body, "127.0.0.2");
        }
        assert_eq!(remote.said, [Report::Status { mode: "FT8".into(), dx_call: "W1AW".into() }]);
        let mut b = [0u8; 256];
        let (n, from) = n3fjp.recv_from(&mut b).unwrap();
        assert_eq!(&b[..n], wsjtx::tests::status("FT8", "w1aw"));
        // The colours N3FJP sends back
        n3fjp.send_to(b"colour W1AW", from).unwrap();
        thread::sleep(Duration::from_millis(50));
        for (_, body) in base.poll() {
            remote.answer(&body);
        }
        let n = sock.recv(&mut b).unwrap();
        assert_eq!(&b[..n], b"colour W1AW");
        assert_eq!(remote.counts, (1, 1));
        // The secondary server's port goes to the same one there
        let second = UdpSocket::bind(("127.0.0.2", WSJTX_PORTS[1])).unwrap();
        second.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        sock.send_to(b"<call:4>W1AW", "127.0.0.1:45424").unwrap();
        thread::sleep(Duration::from_millis(50));
        for (_, body) in remote.poll() {
            base.wsjtx(&body, "127.0.0.2");
        }
        let n = second.recv(&mut b).unwrap();
        assert_eq!(&b[..n], b"<call:4>W1AW");
        // The host given by name
        let local = UdpSocket::bind(("127.0.0.1", WSJTX_PORTS[1])).unwrap();
        local.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        base.wsjtx(b"\x01by name", "localhost");
        let n = local.recv(&mut b).unwrap();
        assert_eq!(&b[..n], b"by name");
        // Nobody else can have the port meanwhile
        assert!(!LoggerRemote::new(45_421, [45_423, 45_425]).problem.is_empty());
    }

    #[test]
    fn lost_packets_are_made_good_or_faded() {
        let part = |n: u32| vec![n as f32; PACKET];
        let back = COPY_AFTER as u32 - 1;
        let run = |drop: &dyn Fn(u32) -> bool| -> Vec<f32> {
            let mut s = Sorter::default();
            (100..160).filter(|n| !drop(*n)).flat_map(|n| s.add(n, part(n), part(n - back), COPY_AFTER as i32)).collect()
        };
        let whole = run(&|_| false);
        assert_eq!(whole.len(), 60 * PACKET);
        assert!(whole.chunks(PACKET).zip(100..).all(|(c, n)| c == part(n)));
        // As many in a row as the copy is behind come back from the copies
        assert_eq!(run(&|n| (120..120 + back).contains(&n)), whole);
        // Out of order and twice is no matter either
        let mut s = Sorter::default();
        let mixed: Vec<f32> = [100, 102, 101, 101, 103, 105, 104, 106].into_iter().flat_map(|n| s.add(n, part(n), part(n - back), COPY_AFTER as i32)).collect();
        assert_eq!(mixed, whole[..7 * PACKET]);
        // Ten in a row do not, but the time is right and it fades
        let holed = run(&|n| (120..130).contains(&n));
        assert_eq!(holed.len(), whole.len());
        assert!(holed[20 * PACKET + 200].abs() < 1.0 && holed[45 * PACKET] == 145.0);
    }

    #[test]
    fn split_across_bands_is_not_keyed() {
        let (tx, rx) = mpsc::channel();
        let (mut g, t) = (Guard::new(tx, Default::default(), Tuner::default(), Kpa::default()), Instant::now());
        g.may_tx = true;
        g.split = Some("SPLIT".into());
        g.key(Some(Key::Tune), 1, false, t);
        g.key(None, 0, false, t);
        g.key(Some(Key::Data), 2, false, t);
        assert!(!rx.try_iter().any(|c| matches!(&c, SerialCmd::Write(s) if s.contains("SWH16")) || matches!(c, SerialCmd::Ptt(true))));
        assert_eq!(g.why, "SPLIT");
        g.key(None, 0, false, t);
        g.split = None;
        g.key(Some(Key::Tune), 3, false, t);
        assert!(rx.try_iter().any(|c| matches!(c, SerialCmd::Write(s) if s == "SWH16;")));
    }

    #[test]
    fn the_watchdog() {
        let (tx, rx) = mpsc::channel();
        let sent = || -> Vec<String> {
            rx.try_iter()
                .map(|c| match c {
                    SerialCmd::Write(c) => c,
                    SerialCmd::Ptt(on) => format!("ptt {}", on),
                    _ => "?".into(),
                })
                .collect()
        };
        let off = || vec!["ptt false".to_string(), CW_STOP.to_string()];
        let (mut g, t) = (Guard::new(tx, Default::default(), Tuner::default(), Kpa::default()), Instant::now());
        let ms = |n: u64| t + Duration::from_millis(n);
        g.may_tx = true;
        g.key(Some(Key::Tune), 1, false, ms(0));
        assert_eq!(sent(), ["SWH16;"]);
        // Heard by TCP or UDP
        g.key(Some(Key::Tune), 1, true, ms(400));
        g.check(ms(800));
        g.still(1, ms(800));
        g.check(ms(1299));
        assert!(g.keyed.is_some() && sent().is_empty());
        // An old packet sent again does not keep it up
        g.still(1, ms(1290));
        g.check(ms(1300));
        assert!(g.keyed.is_none() && g.trips == 1);
        assert_eq!(sent(), off());
        // Deaf to this keying, even when the remote seemed to let go in between (it hung, and its
        // space bar is still down)
        g.key(None, 0, false, ms(1305));
        g.key(Some(Key::Tune), 1, false, ms(1310));
        g.still(2, ms(1310));
        assert!(g.keyed.is_none() && sent().is_empty());
        g.key(None, 0, false, ms(1400));
        g.key(Some(Key::Tune), 2, false, ms(1500));
        assert_eq!(sent(), ["SWH16;"]);
        // The time limit
        let mut at = 1500;
        while g.keyed.is_some() && at < 100_000 {
            at += 100;
            g.key(Some(Key::Tune), 2, true, ms(at));
            g.check(ms(at));
        }
        assert_eq!((at, sent()), (61_500, off()));
        // Someone at the base is transmitting; turned off at the base
        g.key(None, 0, false, ms(at));
        g.key(Some(Key::Tune), 3, true, ms(at));
        assert!(g.keyed.is_none() && sent().is_empty());
        g.key(None, 0, false, ms(at));
        g.key(Some(Key::Cw), 4, false, ms(at));
        assert!(g.cw_going() && sent().is_empty());
        g.may_tx = false;
        g.check(ms(at));
        assert_eq!(sent(), off());
        for (c, ok) in [("KY CQ DE WR9R ;KY;", true), ("KY;", true), ("KY A;TX;", false), ("KY <;", false), ("KYA;", false), ("KY A", false)] {
            assert_eq!(is_cw_text(c), ok, "{}", c);
        }
    }

    /// The KAT500's tune, which may key the radio without us
    #[test]
    fn the_kat500s_tune_is_watched() {
        let (tx, rx) = mpsc::channel();
        let tuner = Tuner::default();
        let (mut g, t) = (Guard::new(tx, Default::default(), tuner.clone(), Kpa::default()), Instant::now());
        let at = |ms: u64| t + Duration::from_millis(ms);
        let sent = || rx.try_iter().filter(|c| matches!(c, SerialCmd::Ptt(false))).count();
        const ON: &str = "tuner::button::Tune::1";
        const OFF: &str = "tuner::button::Tune::0";
        // Not allowed, or no KAT500 there: nothing happens
        g.kat_tune(true, at(0));
        g.may_tx = true;
        g.kat_tune(true, at(0));
        assert!(g.kat.is_none() && tuner.pretend(true, false).is_empty());
        // Nor while the radio transmits for somebody else
        g.busy = true;
        g.kat_tune(true, at(0));
        assert!(g.kat.is_none());
        g.busy = false;
        // It tunes, keys the radio, finishes: nothing to do
        g.kat_tune(true, at(0));
        assert_eq!(tuner.pretend(true, true), [ON]);
        g.busy = true;
        for i in 1..10 {
            g.kat.as_mut().unwrap().1 = at(i * 100);
            g.check(at(i * 100 + 50));
        }
        tuner.pretend(true, false);
        g.check(at(960));
        assert!(g.kat.is_some(), "the radio still transmits");
        g.busy = false;
        g.check(at(970));
        assert!(g.kat.is_none() && g.trips == 0 && sent() == 0);
        // The laptop is gone: the KAT500 is stopped and the radio put back to receive
        g.kat_tune(true, at(1000));
        tuner.pretend(true, true);
        g.busy = true;
        g.check(at(1400));
        assert!(g.kat.is_some());
        g.check(at(1500));
        assert!(g.kat.is_none() && g.trips == 1 && sent() == 1);
        assert_eq!(tuner.pretend(true, false), [OFF]);
        g.busy = false;
        // Stopped by hand; and one that never ends
        g.kat_tune(true, at(2000));
        g.kat_tune(false, at(2100));
        assert!(g.kat.is_none() && g.trips == 1 && sent() == 1);
        assert_eq!(tuner.pretend(true, true), [OFF]);
        g.kat_tune(true, at(3000));
        g.kat.as_mut().unwrap().1 = at(23_000);
        g.check(at(23_000));
        assert!(g.kat.is_none() && g.trips == 2 && sent() == 1);
        tuner.pretend(true, false);
        // With the radio's own TUNE as its carrier: stopping the KAT500 leaves that on
        g.key(Some(Key::Tune), 1, false, at(30_000));
        g.busy = true;
        g.kat_tune(true, at(30_000));
        assert!(g.kat.is_some());
        g.kat_tune(false, at(30_100));
        assert!(g.keyed.is_some() && sent() == 0);
    }

    #[test]
    fn the_amplifier_from_the_remote() {
        let s = connect(45_451, "secret");
        wait("radio", || s.link.info().is_some());
        assert!(s.link.amp().is_none());
        s.amp.pretend(&["^OS0", "^FL00", "^TM030"]);
        wait("the amplifier", || s.link.amp().is_some_and(|a| a.on && a.temp_c == Some(30)));
        // Not for a remote that may not transmit; standby it always may
        s.link.ask_amp(kpa500::Ask::Operate);
        s.link.ask_amp(kpa500::Ask::Standby);
        wait("standby", || s.amp.sent() == "^OS0;");
        assert!(!s.amp.is_holding());
        s.base.set_info(BaseInfo { radio: Radio::FT710, may_tx: true, watchdog_ms: 500, ..Default::default() });
        wait("allowed", || s.link.info().is_some_and(|i| i.may_tx));
        let rig = crate::station::RigNow { connected: true, ..Default::default() };
        s.link.ask_amp(kpa500::Ask::Operate);
        wait("the wish", || s.amp.is_holding());
        wait("operate", || {
            s.amp.serve(rig, || s.base.may_switch());
            s.amp.sent() == "^OS1;"
        });
        s.amp.pretend(&["^OS1"]);
        wait("shown", || s.link.amp().is_some_and(|a| a.operate));
        // The base has to unkey it: the radio receives, then the amplifier is off
        wait("keyed", || {
            s.link.set_key(Some(Key::Tune));
            s.base.keyed().is_some()
        });
        s.base.set_info(BaseInfo { radio: Radio::FT710, watchdog_ms: 500, ..Default::default() });
        wait("trip", || s.link.info().is_some_and(|i| i.trips >= 1));
        wait("standby", || s.amp.sent() == "^OS0;");
        s.link.set_key(None);
        s.base.set_info(BaseInfo { radio: Radio::FT710, may_tx: true, watchdog_ms: 500, ..Default::default() });
        wait("allowed again", || s.link.info().is_some_and(|i| i.may_tx));
        let cmds: Vec<String> = s.base_rx.try_iter().filter_map(|c| match c {
            SerialCmd::Write(c) => Some(c),
            SerialCmd::Ptt(on) => Some(format!("ptt {}", on)),
            _ => None,
        }).collect();
        assert_eq!(cmds[..2], ["SWH16;", "ptt false"]);
        // The remote is sent away with the amplifier in operate
        s.amp.pretend(&["^OS0"]);
        s.link.ask_amp(kpa500::Ask::Operate);
        wait("the wish", || s.amp.is_holding());
        wait("operate", || {
            s.amp.serve(rig, || s.base.may_switch());
            s.amp.sent() == "^OS1;"
        });
        s.amp.pretend(&["^OS1"]);
        s.base.hold(true);
        wait("gone", || !s.link.is_connected());
        wait("standby", || s.amp.sent() == "^OS0;");
        assert!(s.link.amp().is_none());
        s.running.store(false, Ordering::SeqCst);
    }

    /// The sound at 48 kHz, 16 kHz and 8 kHz: packets of 5 ms, a third and a sixth of the bytes,
    /// and all of it arrives
    #[test]
    fn network_errors_as_text() {
        let e = std::io::Error::from_raw_os_error(110);
        assert!(io_text(&e).ends_with("(os error 110)"), "{}", io_text(&e));
        assert_eq!(io_text(&std::io::Error::from(ErrorKind::TimedOut)), "TimedOut");
    }

    #[test]
    fn a_late_packet_is_played_when_the_player_can_wait() {
        // Packets of 4 samples, each holding its own number; `skip` never come, `late` come
        // after `after`
        let run = |wait_ms: u32, skip: &[u32], late: u32, after: u32| -> (Vec<f32>, SoundStats) {
            let mut s = Sorter::default();
            let part = |n: u32| vec![n as f32 + 1.0; 4];
            let copy_of = |n: u32| n.checked_sub(COPY_AFTER as u32 - 1);
            let mut out = Vec::new();
            let mut send = |s: &mut Sorter, n: u32| {
                let copy = copy_of(n).filter(|c| !skip.contains(c) && *c != late).map_or(vec![0.0; 4], part);
                out.extend(s.take(n, 8000, part(n), copy, wait_ms).0);
            };
            for n in 0..40 {
                if n != late && !skip.contains(&n) {
                    send(&mut s, n);
                }
                if n == after {
                    send(&mut s, late);
                }
            }
            (out, s.stats)
        };
        // Packet 10 comes 40 ms late (8 packets), its copy never: with 80 ms waiting it plays
        let (_, st) = run(80, &[10 + COPY_AFTER as u32 - 1], 10, 18);
        assert_eq!((st.lost, st.late), (0, 0), "{:?}", st);
        // With only 45 ms waiting, the same packet is too late: silence, then counted late
        let (_, st) = run(45, &[10 + COPY_AFTER as u32 - 1], 10, 18);
        assert_eq!((st.lost, st.late), (1, 1), "{:?}", st);
        // One lost for good, but its copy came: played from the copy
        let (_, st) = run(45, &[12], 99, 99);
        assert_eq!((st.lost, st.from_copy), (0, 1), "{:?}", st);
    }

    #[test]
    fn the_sound_can_be_made_smaller() {
        for (low, bytes, rate) in [(0, SOUND_PACKET, 48_000), (16_000, TOKEN + 8 + 4 * 80, 32_000), (8_000, TOKEN + 8 + 4 * 40, 32_000)] {
            let here = UdpSocket::bind("127.0.0.1:0").unwrap();
            here.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
            let setting = Arc::new(AtomicU32::new(low));
            let mut out = SoundSender::new(here.try_clone().unwrap(), &"t".repeat(TOKEN), Dest::Base(here.local_addr().unwrap())).fewer(&setting);
            let tone: Vec<f32> = (0..48_000).map(|i| (i as f32 * 0.2).sin() * 0.3).collect();
            let (mut sorter, mut got, mut sizes) = (Sorter::default(), 0usize, std::collections::HashSet::new());
            let mut buf = [0u8; 2048];
            for block in tone.chunks(480) {
                out.send(block, 48_000);
                while let Ok(n) = here.recv(&mut buf) {
                    sizes.insert(n);
                    let (seq, r, part, copy) = read_sound(&buf[..n]).expect("a sound packet");
                    let (s, played) = sorter.take(seq, r, part, copy, 45);
                    assert_eq!(played, rate);
                    got += s.len();
                    here.set_read_timeout(Some(Duration::from_millis(2))).unwrap();
                }
            }
            assert_eq!(sizes.into_iter().collect::<Vec<_>>(), [bytes], "at {}", low);
            assert!(got as i64 - rate as i64 > -(rate as i64 / 50), "{} of {} at {}", got, rate, low);
        }
        // Not a sound packet: wrong size for its rate
        let mut v = vec![0u8; TOKEN + 8 + 4 * 80];
        v[TOKEN + 4..TOKEN + 8].copy_from_slice(&48_000u32.to_be_bytes());
        assert!(read_sound(&v).is_none());
    }

    /// Fewer pictures, or none, for a slow network
    #[test]
    fn the_spectrum_can_be_spared() {
        let s = connect(45_461, "secret");
        wait("radio", || s.link.info().is_some());
        let pic = |seq: u64| Spectrum { db: vec![-100.0; 850], rate: 53_475, seq, center_hz: Some(7_030_000) };
        // Count what arrives while the base makes 40 a second for one second
        let run = |wants: Wants, from: u64| {
            s.link.set_wants(wants);
            thread::sleep(Duration::from_millis(300));
            let mut seen = std::collections::HashSet::new();
            for i in 0..40 {
                s.base_pan.put(Some(pic(from + i)), "", true);
                for _ in 0..5 {
                    thread::sleep(Duration::from_millis(5));
                    if let Some(p) = s.link.pan.spectrum().filter(|p| p.seq >= from) {
                        seen.insert(p.seq);
                    }
                }
            }
            seen.len()
        };
        let all = run(Wants::default(), 1000);
        let slow = run(Wants { spectrum_ms: 500, ..Default::default() }, 2000);
        let none = run(Wants { no_spectrum: true, ..Default::default() }, 3000);
        println!("pictures in a second: all {}, 2 a second {}, off {}", all, slow, none);
        assert!(all >= 25 && (1..=3).contains(&slow) && none == 0, "{} {} {}", all, slow, none);
        s.running.store(false, Ordering::SeqCst);
    }

    #[test]
    fn station_requests_reach_the_base() {
        let s = connect(45_441, "secret");
        wait("radio", || s.link.info().is_some());
        s.link.ask(vec![Ask::Antenna(3), Ask::KatMode(2)], None);
        let got = std::cell::RefCell::new(Vec::new());
        wait("requests", || {
            got.borrow_mut().extend(s.base.take_asks());
            got.borrow().len() == 2
        });
        assert_eq!(*got.borrow(), [Ask::Antenna(3), Ask::KatMode(2)]);
        s.base.set_station(Some(StationView::default()));
        wait("the view", || s.link.station().is_some());
        // While the switch moves, nothing is keyed; after that it is
        s.base.set_info(BaseInfo { radio: Radio::FT710, may_tx: true, watchdog_ms: 500, ..Default::default() });
        wait("allowed", || s.link.info().is_some_and(|i| i.may_tx));
        assert!(s.base.may_switch());
        let t = Instant::now();
        wait("keyed", || {
            s.link.set_key(Some(Key::Tune));
            s.base.keyed().is_some()
        });
        assert!(t.elapsed() >= SWITCHING - Duration::from_millis(50), "{:?}", t.elapsed());
        assert!(!s.base.may_switch());
        assert_eq!(s.link.info().unwrap().trips, 0);
        s.running.store(false, Ordering::SeqCst);
    }

    #[test]
    fn voice_needs_its_sound() {
        let (tx, rx) = mpsc::channel();
        let sent = || -> Vec<String> {
            rx.try_iter()
                .map(|c| match c {
                    SerialCmd::Write(c) => c,
                    SerialCmd::Ptt(on) => format!("ptt {}", on),
                    _ => "?".into(),
                })
                .collect()
        };
        let radio: Arc<Mutex<Player>> = Arc::default();
        let (mut g, t) = (Guard::new(tx, Arc::clone(&radio), Tuner::default(), Kpa::default()), Instant::now());
        let ms = |n: u64| t + Duration::from_millis(n);
        // One sound packet, as a sender makes it
        let here = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut out = SoundSender::new(here.try_clone().unwrap(), &"t".repeat(TOKEN), Dest::Base(here.local_addr().unwrap()));
        let mut packet = |n: u32| {
            out.seq = n;
            out.send(&[0.5; PACKET], 48_000);
            let mut b = vec![0; 2048];
            let n = here.recv(&mut b).unwrap();
            b.truncate(n);
            b
        };
        let p0 = packet(0);
        g.may_tx = true;
        g.tx_problem = "no output".into();
        g.key(Some(Key::Voice), 4, false, ms(0));
        assert!(g.keyed.is_none() && g.why == "no output" && sent().is_empty());
        g.key(None, 0, false, ms(0));
        g.tx_problem.clear();
        // Sound without PTT goes nowhere
        g.sound(&p0, ms(0));
        assert!(radio.lock().unwrap().is_dry());
        // Keyed, but no sound comes
        g.key(Some(Key::Voice), 5, false, ms(0));
        assert_eq!(sent(), ["ptt true"]);
        let mut at = 0;
        while g.keyed.is_some() && at < 10_000 {
            at += 50;
            g.key(Some(Key::Voice), 5, true, ms(at));
            g.check(ms(at));
        }
        assert_eq!((at, sent().len(), g.why.as_str()), (1_500, 2, "no sound came from the remote"));
        // With sound for three seconds, then let go: what is waiting is played first
        g.key(None, 0, false, ms(at));
        let mut speaker = [0.0; PACKET];
        let mut heard = 0;
        g.key(Some(Key::Data), 6, false, ms(at));
        for n in 0..600 {
            at += 5;
            g.sound(&packet(n), ms(at));
            g.key(Some(Key::Data), 6, true, ms(at));
            radio.lock().unwrap().pull(&mut speaker, 48_000);
            heard += speaker.iter().filter(|v| **v > 0.49).count();
            g.check(ms(at));
        }
        assert!(g.keyed.is_some() && heard > 2 * 48_000);
        assert_eq!(sent(), ["ptt true"]);
        g.key(None, 0, true, ms(at));
        let off = at;
        while g.keyed.is_some() && at < off + 1_000 {
            at += 5;
            radio.lock().unwrap().pull(&mut speaker, 48_000);
            heard += speaker.iter().filter(|v| **v > 0.49).count();
            g.check(ms(at));
        }
        assert_eq!(sent(), ["ptt false"]);
        assert!((35..70).contains(&(at - off)), "let go after {} ms", at - off);
        assert!(heard > 598 * PACKET, "{} of {} heard", heard, 600 * PACKET);
        // Keyed again before it was off: goes on
        g.key(Some(Key::Data), 7, false, ms(at));
        g.key(None, 0, true, ms(at + 10));
        g.key(Some(Key::Data), 8, true, ms(at + 20));
        g.check(ms(at + 30));
        assert_eq!(sent(), ["ptt true"]);
        // The remote is gone: off, whatever is waiting
        g.check(ms(at + 520));
        assert_eq!(sent(), ["ptt false", CW_STOP]);
    }

    #[test]
    fn a_wrong_password_gets_nothing() {
        let mut s = connect(45_402, "Secret");
        wait("refusal", || s.rig.lock().unwrap().status_msg.contains("wrong password"));
        assert!(s.link.info().is_none() && s.base.peer().is_none());
        s.running.store(false, Ordering::SeqCst);
        s.worker.take().unwrap().join().unwrap();
        // Commands without logging in
        let mut c = Conn::new(TcpStream::connect("127.0.0.1:45402").unwrap()).unwrap();
        let _: ToRemote = c.expect(&AtomicBool::new(true)).unwrap();
        c.send(&ToBase::Cat("FA00007040000;".into())).unwrap();
        assert!(s.base_rx.recv_timeout(Duration::from_millis(700)).is_err());
        s.base.stop();
        // No password, no sharing
        let (tx, _rx) = mpsc::channel();
        s.base.start(45_402, " ", Arc::clone(&s.base_rig), tx, iq::Tap::default(), Default::default(), Default::default(), Default::default(), egui::Context::default());
        assert!(!s.base.is_running());
    }

    #[test]
    fn only_the_home_network() {
        for (ip, ok) in [("192.168.1.20", true), ("10.0.0.5", true), ("172.20.1.1", true), ("127.0.0.1", true), ("8.8.8.8", false), ("172.32.0.1", false)] {
            assert_eq!(is_home(ip.parse().unwrap()), ok, "{}", ip);
        }
    }
}
