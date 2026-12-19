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
//! lost packet is a short silence; nothing waits for it.
//!
//! Not yet: transmitting. Nothing that could key the transmitter gets through: the
//! base takes only the commands `allowed` knows, whatever the other end sends.
//!
//! The password is never sent: each end proves it knows it by an HMAC over two random
//! numbers. What follows is not encrypted, and the base answers private (home network)
//! addresses only.
//!
//! On the wire: length (u32, big endian) of what follows, a kind byte, then JSON (`MSG`) or a
//! packed spectrum (`SPECTRUM`).

use crate::audio::{self, Player};
use crate::comms::{CatTarget, RigState, SerialCmd};
use crate::config::Radio;
use crate::iq::{self, Spectrum};
use eframe::egui;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Both ends must agree on this: raise it when the messages change.
const PROTO: u32 = 2;
pub const DEFAULT_PORT: u16 = 4540;

const MSG: u8 = 0;
const SPECTRUM: u8 = 1;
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
/// Samples in a sound packet, at most (it must fit in one Wi-Fi frame)
const PACKET: usize = 480;
const TOKEN: usize = 16;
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
    pub sound: bool,
    /// Half the span shown, Hz, and whether it is centred on VFO B
    pub half_span: i64,
    pub on_b: bool,
}

#[derive(Serialize, Deserialize, Debug)]
enum ToBase {
    Login { proto: u32, name: String, nonce: String, proof: String },
    Cat(String),
    Pause(u64),
    Wake,
    Wants(Wants),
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
    State(Box<RigState>),
    Alive,
    /// The connection is being closed, and why
    Bye(String),
}

// ---------------------------------------------------------------------
// What may be sent to the radio
// ---------------------------------------------------------------------

/// Whether the base passes this on: every command in it must be one of these. A list of what
/// is fine, not of what is not, so nothing new can transmit by being forgotten here. Left out
/// on purpose: TX, KY (CW text), the TUNE switch, any other switch, MN (menus) and P3 commands.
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
        if ["AN", "GT", "VX", "IC", "BG", "SW", "PO", "TQ", "DS", "K30", "K31", "RX"].contains(&c) {
            return true;
        }
        const SET: [&str; 19] = [
            "FA", "FB", "FT", "FR", "BN", "MD", "BW", "IS", "CW", "NB", "PA", "RA", "SB", "LK", "KS",
            "UPB", "DNB", "UP", "DN",
        ];
        SET.iter().any(|s| {
            c.strip_prefix(s).is_some_and(|v| v.bytes().all(|b| b.is_ascii_digit() || b"$+ ".contains(&b)))
        })
    })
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
        self.sock.write_all(&v).map_err(|e| e.to_string())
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
            Err(e) => return Err(e.to_string()),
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
            Ok(u) if u.set_nonblocking(true).is_ok() => u,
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
    let mut conn = Conn::new(sock).map_err(|e| e.to_string())?;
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

/// The base's sound: sends blocks from the radio to whoever knocked last.
struct SoundSender {
    udp: UdpSocket,
    peer: IpAddr,
    token: String,
    to: Option<(SocketAddr, Instant)>,
    seq: u32,
}

impl SoundSender {
    fn send(&mut self, block: &[f32], rate: u32) {
        let mut knock = [0u8; 64];
        // (an error here is an earlier packet that was not wanted: there may be more to read)
        for _ in 0..20 {
            match self.udp.recv_from(&mut knock) {
                Ok((n, from)) if from.ip() == self.peer && same(&String::from_utf8_lossy(&knock[..n]), &self.token) => {
                    self.to = Some((from, Instant::now()));
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                _ => {}
            }
        }
        for part in block.chunks(PACKET) {
            if let Some((to, _)) = self.to.filter(|t| t.1.elapsed() < KNOCK_LASTS) {
                let mut v = Vec::with_capacity(TOKEN + 8 + 2 * part.len());
                v.extend(self.token.as_bytes());
                v.extend(self.seq.to_be_bytes());
                v.extend(rate.to_be_bytes());
                v.extend(part.iter().flat_map(|s| ((s.clamp(-1.0, 1.0) * 32767.0).round() as i16).to_be_bytes()));
                let _ = self.udp.send_to(&v, to);
            }
            self.seq = self.seq.wrapping_add(1);
        }
    }
}

/// The thread that reads the radio's sound for the remote, stopped when dropped
struct SoundJob {
    device: String,
    running: Arc<AtomicBool>,
    problem: Arc<Mutex<String>>,
}

impl SoundJob {
    fn start(device: &str, mut out: SoundSender) -> Self {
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
                |block, rate| out.send(block, rate),
            )
        });
        job
    }
}

impl Drop for SoundJob {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
    }
}

fn session(mut conn: Conn, listener: &TcpListener, p: &BaseParts) -> Result<(), String> {
    let mut sent_state = String::new();
    let (mut state_at, mut looked_at) = (Instant::now() - STATE_MAX, Instant::now() - STATE_STEP);
    let mut sent_info: Option<BaseInfo> = None;
    let (mut last_seq, mut sent, mut got) = (None, 0u64, 0u64);
    let mut rate = 0;
    let peer = conn.sock.peer_addr().map_err(|e| e.to_string())?.ip();
    let mut sound: Option<SoundJob> = None;
    while p.running.load(Ordering::SeqCst) {
        for (kind, body) in conn.receive()? {
            if kind != MSG {
                continue;
            }
            let msg: ToBase = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
            match msg {
                ToBase::Cat(c) => {
                    let radio = p.shared.lock().unwrap().info.radio;
                    if allowed(&c, radio) {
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
                ToBase::ClearCw => p.rig.lock().unwrap().cw_text.clear(),
                ToBase::Got(n) => got = n,
                ToBase::Alive | ToBase::Login { .. } => {}
            }
        }

        let (info, wants, held) = {
            let sh = p.shared.lock().unwrap();
            (sh.info.clone(), sh.wants, sh.held)
        };
        if held {
            let _ = conn.send(&ToRemote::Bye("disconnected at the base".into()));
            return Err("disconnected here".into());
        }

        // The spectrum
        if let Some(s) = p.pan.spectrum().filter(|_| info.pan != Pan::None) {
            rate = s.rate;
            if last_seq != Some(s.seq) && sent.saturating_sub(got) < IN_FLIGHT {
                last_seq = Some(s.seq);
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
        let want = Some(info.sound_in.as_str()).filter(|d| wants.sound && !d.is_empty());
        if want != sound.as_ref().map(|s| s.device.as_str()) {
            sound = match (want, p.udp.try_clone()) {
                (Some(d), Ok(udp)) => {
                    let out = SoundSender { udp, peer, token: conn.token.clone(), to: None, seq: 0 };
                    Some(SoundJob::start(d, out))
                }
                _ => None,
            };
        }
        let sound_problem = if info.sound_in.is_empty() {
            "no sound input chosen in Setup at the base".to_string()
        } else {
            sound.as_ref().map(|s| s.problem.lock().unwrap().clone()).unwrap_or_default()
        };

        let info = BaseInfo { pan_rate: if info.pan == Pan::None { 0 } else { rate }, sound_problem, ..info };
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
    note: Option<(String, Instant)>,
    connected: bool,
    /// When sound last arrived
    sound_at: Arc<Mutex<Option<Instant>>>,
}

/// The remote's side, shared by the window and the CAT worker (which runs it in place of a
/// COM port: see `comms::cat_worker`).
#[derive(Clone)]
pub struct Link {
    shared: Arc<Mutex<LinkShared>>,
    pan: iq::Tap,
    /// What plays the radio's sound here: the speaker, and the feed to other programs
    players: [Arc<Mutex<Player>>; 2],
    ctx: egui::Context,
}

/// Hear the base's sound until `stop`: knock, and hand what comes to the players.
fn hear(base: SocketAddr, token: &str, players: &[Arc<Mutex<Player>>; 2], last: &Mutex<Option<Instant>>, stop: &AtomicBool) {
    let Ok(udp) = UdpSocket::bind("0.0.0.0:0") else { return };
    if udp.connect(base).is_err() || udp.set_read_timeout(Some(Duration::from_millis(100))).is_err() {
        return;
    }
    let mut knocked: Option<Instant> = None;
    let mut next: Option<u32> = None;
    let mut buf = [0u8; 2048];
    while !stop.load(Ordering::SeqCst) {
        if knocked.is_none_or(|t| t.elapsed() >= KNOCK) {
            let _ = udp.send(token.as_bytes());
            knocked = Some(Instant::now());
        }
        let n = match udp.recv(&mut buf) {
            Ok(n) => n,
            Err(e) => {
                // (nobody on that port yet, say: do not spin)
                if !matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) {
                    thread::sleep(Duration::from_millis(50));
                }
                continue;
            }
        };
        let v = &buf[..n];
        if n < TOKEN + 10 || &v[..TOKEN] != token.as_bytes() {
            continue;
        }
        let word = |at: usize| u32::from_be_bytes([v[at], v[at + 1], v[at + 2], v[at + 3]]);
        let (seq, rate) = (word(TOKEN), word(TOKEN + 4));
        if !(8_000..=384_000).contains(&rate) {
            continue;
        }
        let gap = next.map_or(0, |x| seq.wrapping_sub(x) as i32);
        if (-50..0).contains(&gap) {
            continue; // late, or twice: its time has passed
        }
        next = Some(seq.wrapping_add(1));
        let sound: Vec<f32> =
            v[TOKEN + 8..].chunks_exact(2).map(|b| i16::from_be_bytes([b[0], b[1]]) as f32 / 32767.0).collect();
        // Silence for what got lost, so that programs reading the time from the sound
        // (WSJT-X) do not see it jump
        let lost = if gap < 20 { gap.max(0) as usize * sound.len() } else { 0 };
        for p in players {
            p.lock().unwrap().push(std::iter::repeat_n(0.0, lost).chain(sound.iter().copied()), rate);
        }
        *last.lock().unwrap() = Some(Instant::now());
    }
}

/// Stops its thread when the connection ends, however it ends
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl Link {
    pub fn new(pan: iq::Tap, players: [Arc<Mutex<Player>>; 2], ctx: egui::Context) -> Self {
        Link { shared: Arc::default(), pan, players, ctx }
    }

    /// Sound has arrived from the base within the last second or so
    pub fn hears(&self) -> bool {
        self.shared.lock().unwrap().sound_at.lock().unwrap().is_some_and(|t| t.elapsed() < Duration::from_millis(1500))
    }

    /// What the base has, once it has said so
    pub fn info(&self) -> Option<BaseInfo> {
        self.shared.lock().unwrap().info.clone()
    }

    pub fn is_connected(&self) -> bool {
        self.shared.lock().unwrap().connected
    }

    pub fn set_wants(&self, wants: Wants) {
        self.shared.lock().unwrap().wants = wants;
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
        let mut conn = Conn::new(sock).map_err(|e| e.to_string())?;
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
        let sound_at = Arc::clone(&self.shared.lock().unwrap().sound_at);
        let mut ears: Option<StopOnDrop> = None;
        let mut radio = None;
        let mut told: Option<Wants> = None;
        let mut spectra = 0u64;
        let mut queue: VecDeque<SerialCmd> = VecDeque::new();
        while running.load(Ordering::SeqCst) {
            let mut fresh = false;
            for (kind, body) in conn.receive()? {
                fresh = true;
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
                        // (these two tell the window of a change, and it takes them)
                        new.band_id = if new.band_a != st.band_a { new.band_a } else { st.band_id };
                        new.mode_id = if new.mode_a != st.mode_a { new.mode_a } else { st.mode_id };
                        new.status_msg = format!("{} at {}", new.status_msg, host);
                        *st = *new;
                    }
                    ToRemote::Info(i) => {
                        radio = Some(i.radio);
                        if !i.pan_problem.is_empty() {
                            self.pan.put(None, &format!("Base: {}", i.pan_problem), false);
                        }
                        self.shared.lock().unwrap().info = Some(i);
                    }
                    ToRemote::Bye(why) => return Err(why),
                    _ => {}
                }
            }
            if spectra > 0 && fresh {
                conn.send(&ToBase::Got(spectra))?;
            }
            if fresh {
                self.ctx.request_repaint();
            }

            queue.extend(rx.try_iter());
            while let Some(cmd) = queue.pop_front() {
                match cmd {
                    SerialCmd::Reconnect(t) => return Ok(Some(t)),
                    SerialCmd::Write(c) if radio.is_some_and(|r| allowed(&c, r)) => conn.send(&ToBase::Cat(c))?,
                    SerialCmd::Write(c) => {
                        // Only what was clicked deserves a word, not the window's own reads
                        if ["TX", "KY", "SWH16", "MN"].iter().any(|p| c.starts_with(p)) {
                            self.set_note("Not available from the remote yet");
                        }
                    }
                    SerialCmd::Pause(ms) => conn.send(&ToBase::Pause(ms))?,
                    SerialCmd::Wake => conn.send(&ToBase::Wake)?,
                    SerialCmd::Ptt(on) => {
                        rig.lock().unwrap().is_tx = false;
                        if on {
                            self.set_note("Transmitting from the remote is not available yet");
                        }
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
                if wants.sound != ears.is_some() {
                    ears = wants.sound.then(|| {
                        let stop = Arc::new(AtomicBool::new(false));
                        let (token, players, at, off) =
                            (token.clone(), self.players.clone(), Arc::clone(&sound_at), Arc::clone(&stop));
                        thread::spawn(move || hear(addr, &token, &players, &at, &off));
                        StopOnDrop(stop)
                    });
                }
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
                "FA000140KY;", "TB;", "PC100;", "AN2;", "tx;", " TX;", "\nTX;", "SWH016;", "SWH+16;", "FA;;TX;",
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
                "UP3;FA;", "DNB3;FB;", "NB1;NB;", "K31;DS;K30;", "AN;GT;PA;RA;BW;IS;CW;VX;NB;IC;", "KS022;KS;", "PA+;", "RX;",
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
        base.set_info(BaseInfo { radio: Radio::FT710, pan: Pan::Scope, ..Default::default() });
        base.start(port, "secret", Arc::clone(&base_rig), btx, base_pan.clone(), ctx.clone());
        assert!(base.is_running(), "{}", base.status().0);
        let (tx, rx) = mpsc::channel();
        let rig = Arc::new(Mutex::new(RigState::default()));
        let link = Link::new(iq::Tap::default(), Default::default(), ctx);
        let running = Arc::new(AtomicBool::new(true));
        let worker = {
            let (link, rig, running, password) = (link.clone(), Arc::clone(&rig), Arc::clone(&running), password.to_string());
            Some(thread::spawn(move || link.run("127.0.0.1", port, &password, &rx, &rig, &running)))
        };
        Setup { base, base_rx, base_rig, base_pan, tx, rig, link, running, worker }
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
        assert!(s.link.note().is_some());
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
        udp.set_nonblocking(true).unwrap();
        let (base, peer) = (udp.local_addr().unwrap(), "127.0.0.1".parse().unwrap());
        let token = sound_token("secret", "a", "b");
        assert_eq!(token.len(), TOKEN);
        let mut out = SoundSender { udp, peer, token: token.clone(), to: None, seq: u32::MAX - 20 };
        // Nothing goes out to nobody, nor to somebody with another token
        let other = UdpSocket::bind("127.0.0.1:0").unwrap();
        other.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        other.send_to(sound_token("Secret", "a", "b").as_bytes(), base).unwrap();
        thread::sleep(Duration::from_millis(50));
        out.send(&[0.5; 480], 48_000);
        assert!(out.to.is_none() && other.recv(&mut [0; 2048]).is_err());

        let players: [Arc<Mutex<Player>>; 2] = Default::default();
        let (at, stop) = (Arc::new(Mutex::new(None)), Arc::new(AtomicBool::new(false)));
        let ear = {
            let (players, at, stop) = (players.clone(), Arc::clone(&at), Arc::clone(&stop));
            thread::spawn(move || hear(base, &token, &players, &at, &stop))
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
        stop.store(true, Ordering::SeqCst);
        ear.join().unwrap();
        assert!(at.lock().unwrap().is_some());
        for g in got {
            assert!(g.iter().filter(|v| (**v - 0.5).abs() < 0.01).count() > 44_100 / 4, "sound missing");
        }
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
        s.base.start(45_402, " ", Arc::clone(&s.base_rig), tx, iq::Tap::default(), egui::Context::default());
        assert!(!s.base.is_running());
    }

    #[test]
    fn only_the_home_network() {
        for (ip, ok) in [("192.168.1.20", true), ("10.0.0.5", true), ("172.20.1.1", true), ("127.0.0.1", true), ("8.8.8.8", false), ("172.32.0.1", false)] {
            assert_eq!(is_home(ip.parse().unwrap()), ok, "{}", ip);
        }
    }
}
