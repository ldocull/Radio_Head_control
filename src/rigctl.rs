//! Hamlib-compatible "rigctld" network server.
//!
//! Lets WSJT-X, N3FJP and other programs that support "Hamlib NET rigctl" share the radio
//! with this app. This app keeps the only serial connection to the K3; network clients talk
//! to it over TCP (default 127.0.0.1:4532). Every request gets its own reply on its own
//! socket, so traffic from different programs can never get mixed up. Reads are answered
//! from the state the CAT worker already polls (no extra serial traffic); writes go through
//! the same command channel the UI uses.
//!
//! Supported (default, non-extended protocol): f F m M t T v V s S i I x X, \chk_vfo,
//! \dump_state, \get_powerstat, q. Anything else answers "RPRT -11" (not available).

use crate::comms::{RigState, SerialCmd};
use crate::programs::Programs;
use std::{
    collections::VecDeque,
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::Sender,
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

const LOG_LINES: usize = 80;

/// Everything a server thread needs; cheap to clone.
#[derive(Clone)]
struct Shared {
    rig: Arc<Mutex<RigState>>,
    tx: Sender<SerialCmd>,
    stop: Arc<AtomicBool>,
    app_running: Arc<AtomicBool>,
    clients: Arc<AtomicUsize>,
    /// Number of clients that currently have the transmitter keyed with `T 1`.
    keyed: Arc<AtomicUsize>,
    log: Arc<Mutex<VecDeque<String>>>,
    /// The App Audio Interface keys the radio when it is in use
    programs: Programs,
}

pub struct RigctlServer {
    shared: Option<Shared>,
    accept: Option<JoinHandle<()>>,
    status: Arc<Mutex<String>>,
    // The log outlives start/stop so you can still read why something failed.
    log: Arc<Mutex<VecDeque<String>>>,
    clients: Arc<AtomicUsize>,
}

impl Default for RigctlServer {
    fn default() -> Self {
        Self::new()
    }
}

impl RigctlServer {
    pub fn new() -> Self {
        Self {
            shared: None,
            accept: None,
            status: Arc::new(Mutex::new("Stopped".to_string())),
            log: Arc::new(Mutex::new(VecDeque::new())),
            clients: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn is_running(&self) -> bool {
        self.shared.is_some()
    }

    pub fn status(&self) -> String {
        self.status.lock().unwrap().clone()
    }

    pub fn client_count(&self) -> usize {
        self.clients.load(Ordering::SeqCst)
    }

    pub fn log_lines(&self) -> Vec<String> {
        self.log.lock().unwrap().iter().cloned().collect()
    }

    pub fn clear_log(&self) {
        self.log.lock().unwrap().clear();
    }

    /// Start listening. `allow_lan` = false binds to 127.0.0.1 only (this PC).
    pub fn start(
        &mut self,
        port: u16,
        allow_lan: bool,
        rig: Arc<Mutex<RigState>>,
        tx: Sender<SerialCmd>,
        app_running: Arc<AtomicBool>,
        programs: Programs,
    ) {
        self.stop();

        let ip = if allow_lan {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        } else {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        };
        let addr = SocketAddr::new(ip, port);
        let listener = match TcpListener::bind(addr) {
            Ok(l) => l,
            Err(e) => {
                *self.status.lock().unwrap() = format!("Cannot listen on port {}: {}", port, e);
                push_log(&self.log, format!("listen failed on {}: {}", addr, e));
                return;
            }
        };
        let _ = listener.set_nonblocking(true);

        let shared = Shared {
            rig,
            tx,
            stop: Arc::new(AtomicBool::new(false)),
            app_running,
            clients: Arc::clone(&self.clients),
            keyed: Arc::new(AtomicUsize::new(0)),
            log: Arc::clone(&self.log),
            programs,
        };
        *self.status.lock().unwrap() = format!("Listening on {}", addr);
        push_log(&self.log, format!("listening on {}", addr));

        let sh = shared.clone();
        self.accept = Some(thread::spawn(move || accept_loop(listener, sh)));
        self.shared = Some(shared);
    }

    /// Stop listening and drop all clients. If a client left the transmitter keyed, release it.
    pub fn stop(&mut self) {
        if let Some(sh) = self.shared.take() {
            sh.stop.store(true, Ordering::SeqCst);
            if sh.keyed.swap(0, Ordering::SeqCst) > 0 {
                sh.programs.gone();
                let _ = sh.tx.send(SerialCmd::Ptt(false));
                // let the serial thread write it before the app shuts down
                thread::sleep(Duration::from_millis(150));
            }
            push_log(&self.log, "stopped".to_string());
        }
        if let Some(h) = self.accept.take() {
            let _ = h.join();
        }
        *self.status.lock().unwrap() = "Stopped".to_string();
    }
}

pub(crate) fn push_log(log: &Arc<Mutex<VecDeque<String>>>, line: String) {
    let mut l = log.lock().unwrap();
    l.push_back(line);
    while l.len() > LOG_LINES {
        l.pop_front();
    }
}

fn accept_loop(listener: TcpListener, sh: Shared) {
    while !sh.stop.load(Ordering::SeqCst) && sh.app_running.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, peer)) => {
                let sh2 = sh.clone();
                thread::spawn(move || client_loop(stream, peer, sh2));
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(_) => thread::sleep(Duration::from_millis(200)),
        }
    }
}

fn client_loop(mut stream: TcpStream, peer: SocketAddr, sh: Shared) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
    let _ = stream.set_nodelay(true);

    sh.clients.fetch_add(1, Ordering::SeqCst);
    push_log(&sh.log, format!("{} connected", peer));

    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 512];
    let mut keyed = false;

    'conn: while !sh.stop.load(Ordering::SeqCst) && sh.app_running.load(Ordering::SeqCst) {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if buf.len() > 8192 {
                    break;
                }
                while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                    let raw: Vec<u8> = buf.drain(..=pos).collect();
                    let line = String::from_utf8_lossy(&raw).trim().to_string();
                    if line.is_empty() {
                        continue;
                    }
                    let (reply, quit) = handle_command(&line, &sh, &mut keyed);
                    let first = reply.lines().next().unwrap_or("").to_string();
                    push_log(&sh.log, format!("{}  {}  ->  {}", peer, line, first));
                    if !reply.is_empty() && stream.write_all(reply.as_bytes()).is_err() {
                        break 'conn;
                    }
                    if quit {
                        break 'conn;
                    }
                }
            }
            Err(ref e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(_) => break,
        }
    }

    // Never leave the transmitter keyed because a program went away.
    if keyed {
        let _ = sh
            .keyed
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                Some(v.saturating_sub(1))
            });
        sh.programs.gone();
        let _ = sh.tx.send(SerialCmd::Ptt(false));
        push_log(&sh.log, format!("{} left while keyed: sent RX;", peer));
    }
    sh.clients.fetch_sub(1, Ordering::SeqCst);
    push_log(&sh.log, format!("{} disconnected", peer));
}

// ---------------------------------------------------------------------
// Protocol
// ---------------------------------------------------------------------

fn rprt(code: i32) -> String {
    format!("RPRT {}\n", code)
}

fn send(sh: &Shared, text: String) {
    let _ = sh.tx.send(SerialCmd::Write(text));
}

/// Hamlib clients in "VFO mode" put a VFO name first ("F VFOA 14074000"). Strip it if present.
/// Returns Some(true) for VFO B / Sub, Some(false) for VFO A / Main, None for "current".
fn take_vfo(args: &mut Vec<&str>) -> Option<bool> {
    let first = args.first()?;
    let up = first.to_ascii_uppercase();
    let res = match up.as_str() {
        "VFOA" | "MAIN" => Some(false),
        "VFOB" | "SUB" => Some(true),
        "CURRVFO" | "RX" | "TX" => None,
        _ => return None,
    };
    args.remove(0);
    res
}

/// K3 mode id -> (Hamlib mode name, typical passband Hz)
fn hamlib_mode(id: Option<u8>) -> (&'static str, i32) {
    match id {
        Some(1) => ("LSB", 2400),
        Some(2) => ("USB", 2400),
        Some(3) => ("CW", 500),
        Some(4) => ("FM", 15000),
        Some(5) => ("AM", 6000),
        Some(6) => ("PKTUSB", 2400),
        Some(7) => ("CWR", 500),
        Some(9) => ("PKTLSB", 2400),
        _ => ("USB", 2400),
    }
}

/// Hamlib mode name -> K3 mode id
fn k3_mode(name: &str) -> Option<u8> {
    match name.to_ascii_uppercase().as_str() {
        "LSB" => Some(1),
        "USB" => Some(2),
        "CW" => Some(3),
        "FM" | "PKTFM" => Some(4),
        "AM" => Some(5),
        "PKTUSB" | "RTTY" => Some(6),
        "CWR" => Some(7),
        "PKTLSB" | "RTTYR" => Some(9),
        _ => None,
    }
}

/// Amateur band for a frequency (K3 band codes), used to decide when the K3 needs time to
/// settle after a band change.
pub(crate) fn band_of_hz(hz: i64) -> Option<u8> {
    match hz {
        1_800_000..=2_000_000 => Some(0),
        3_500_000..=4_000_000 => Some(1),
        5_000_000..=5_500_000 => Some(2),
        7_000_000..=7_300_000 => Some(3),
        10_100_000..=10_150_000 => Some(4),
        14_000_000..=14_350_000 => Some(5),
        18_068_000..=18_168_000 => Some(6),
        21_000_000..=21_450_000 => Some(7),
        24_890_000..=24_990_000 => Some(8),
        28_000_000..=29_700_000 => Some(9),
        50_000_000..=54_000_000 => Some(10),
        144_000_000..=148_000_000 => Some(crate::comms::BAND_2M),
        _ => None,
    }
}

fn set_keyed(sh: &Shared, keyed: &mut bool, on: bool) {
    if on && !*keyed {
        sh.keyed.fetch_add(1, Ordering::SeqCst);
    } else if !on && *keyed {
        let _ = sh
            .keyed
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                Some(v.saturating_sub(1))
            });
    }
    *keyed = on;
}

/// Set a VFO's frequency. Updates the cached state at once (so the client's read-back sees
/// it) and gives the K3 time to settle if the band changed.
fn set_frequency(sh: &Shared, vfo_b: bool, hz: i64) {
    let (old, move_b) = {
        let mut st = sh.rig.lock().unwrap();
        let old = if vfo_b { st.frequency_b } else { st.frequency };
        // VFO A to a new band: VFO B goes with it (the KX3 cannot work cross-band)
        let move_b = !vfo_b
            && st.b_follows_a
            && band_of_hz(hz).is_some()
            // 2 m: the CAT worker decides, by radio, once the radio is there
            && !crate::comms::is_vhf(band_of_hz(hz))
            && band_of_hz(old) != band_of_hz(hz)
            && band_of_hz(st.frequency_b) != band_of_hz(hz);
        if vfo_b {
            st.frequency_b = hz;
        } else {
            st.frequency = hz;
            if move_b {
                st.frequency_b = hz;
            }
        }
        (old, move_b)
    };
    let reg = if vfo_b { "FB" } else { "FA" };
    send(sh, format!("{}{:011};{};", reg, hz, reg));
    if move_b {
        send(sh, format!("FB{:011};FB;", hz));
    }
    if band_of_hz(old) != band_of_hz(hz) {
        let _ = sh.tx.send(SerialCmd::Pause(500));
    }
}

fn set_mode(sh: &Shared, vfo_b: bool, id: u8) {
    {
        let mut st = sh.rig.lock().unwrap();
        if vfo_b {
            st.mode_b = Some(id);
        } else {
            st.mode_a = Some(id);
        }
    }
    if vfo_b {
        send(sh, format!("MD${};MD$;", id));
    } else {
        send(sh, format!("MD{};MD;", id));
    }
}

/// Returns (reply text, close the connection).
fn handle_command(line: &str, sh: &Shared, keyed: &mut bool) -> (String, bool) {
    let mut parts = line.split_whitespace();
    let cmd = parts.next().unwrap_or("");
    let mut args: Vec<&str> = parts.collect();

    match cmd {
        "\\chk_vfo" | "chk_vfo" => ("0\n".to_string(), false),
        "\\dump_state" | "dump_state" => {
            let two_m = sh.rig.lock().unwrap().has_2m;
            (dump_state(two_m), false)
        },
        "\\get_powerstat" | "get_powerstat" => ("1\n".to_string(), false),
        "q" | "Q" | "\\quit" => (String::new(), true),

        // ---- frequency ----
        "f" | "\\get_freq" => {
            let vfo = take_vfo(&mut args);
            let st = sh.rig.lock().unwrap();
            let b = vfo.unwrap_or(st.rx_vfo_b);
            let f = if b { st.frequency_b } else { st.frequency };
            (format!("{}\n", f), false)
        }
        "F" | "\\set_freq" => {
            let vfo = take_vfo(&mut args);
            let Some(f) = args.first().and_then(|s| s.parse::<f64>().ok()) else {
                return (rprt(-1), false);
            };
            let hz = f.round() as i64;
            if !sh.rig.lock().unwrap().can_tune(hz) {
                return (rprt(-1), false);
            }
            let b = vfo.unwrap_or_else(|| sh.rig.lock().unwrap().rx_vfo_b);
            set_frequency(sh, b, hz);
            (rprt(0), false)
        }

        // ---- mode ----
        "m" | "\\get_mode" => {
            let vfo = take_vfo(&mut args);
            let st = sh.rig.lock().unwrap();
            let b = vfo.unwrap_or(st.rx_vfo_b);
            let (name, width) = hamlib_mode(if b { st.mode_b } else { st.mode_a });
            (format!("{}\n{}\n", name, width), false)
        }
        "M" | "\\set_mode" => {
            let vfo = take_vfo(&mut args);
            let Some(id) = args.first().and_then(|n| k3_mode(n)) else {
                return (rprt(-1), false);
            };
            let b = vfo.unwrap_or_else(|| sh.rig.lock().unwrap().rx_vfo_b);
            set_mode(sh, b, id);
            (rprt(0), false)
        }

        // ---- PTT ----
        "t" | "\\get_ptt" => {
            let _ = take_vfo(&mut args);
            let tx = sh.programs.keyed().unwrap_or_else(|| sh.rig.lock().unwrap().is_tx);
            (format!("{}\n", if tx { 1 } else { 0 }), false)
        }
        "T" | "\\set_ptt" => {
            let _ = take_vfo(&mut args);
            let Some(v) = args.first() else {
                return (rprt(-1), false);
            };
            let on = *v != "0";
            // (one already sending is not cut off)
            let split = if on && !*keyed { sh.rig.lock().unwrap().split_bands() } else { None };
            match split.map_or_else(|| sh.programs.ptt(on), Err) {
                Ok(true) => {}
                // Ahead of anything queued, so the radio keys / unkeys at once
                Ok(false) => drop(sh.tx.send(SerialCmd::Ptt(on))),
                Err(why) => {
                    crate::comms::ptt_log(&format!("PTT from a program refused: {}", why));
                    push_log(&sh.log, format!("PTT refused: {}", why));
                    return (rprt(-9), false);
                }
            }
            set_keyed(sh, keyed, on);
            (rprt(0), false)
        }

        // ---- current VFO ----
        "v" | "\\get_vfo" => {
            let b = sh.rig.lock().unwrap().rx_vfo_b;
            (format!("{}\n", if b { "VFOB" } else { "VFOA" }), false)
        }
        "V" | "\\set_vfo" => {
            let Some(name) = args.first() else {
                return (rprt(-1), false);
            };
            let b = match name.to_ascii_uppercase().as_str() {
                "VFOA" | "MAIN" => false,
                "VFOB" | "SUB" => true,
                _ => return (rprt(-1), false),
            };
            let split = {
                let mut st = sh.rig.lock().unwrap();
                st.rx_vfo_b = b;
                let split = st.is_split();
                if !split {
                    st.tx_vfo_b = b;
                }
                split
            };
            // In split, only the receive VFO moves; otherwise TX follows RX.
            let rx = if b { "FR1;" } else { "FR0;" };
            let txv = if b { "FT1;" } else { "FT0;" };
            send(
                sh,
                if split {
                    rx.to_string()
                } else {
                    format!("{}{}", rx, txv)
                },
            );
            (rprt(0), false)
        }

        // ---- split ----
        "s" | "\\get_split_vfo" => {
            let _ = take_vfo(&mut args);
            let split = sh.rig.lock().unwrap().is_split();
            if split {
                ("1\nVFOB\n".to_string(), false)
            } else {
                ("0\nVFOA\n".to_string(), false)
            }
        }
        "S" | "\\set_split_vfo" => {
            let _ = take_vfo(&mut args);
            let Some(v) = args.first() else {
                return (rprt(-1), false);
            };
            let on = *v != "0";
            {
                let mut st = sh.rig.lock().unwrap();
                st.rx_vfo_b = false;
                st.tx_vfo_b = on;
            }
            send(
                sh,
                if on {
                    "FR0;FT1;FR;FT;"
                } else {
                    "FR0;FT0;FR;FT;"
                }
                .to_string(),
            );
            (rprt(0), false)
        }
        "i" | "\\get_split_freq" => {
            let _ = take_vfo(&mut args);
            let f = sh.rig.lock().unwrap().frequency_b;
            (format!("{}\n", f), false)
        }
        "I" | "\\set_split_freq" => {
            let _ = take_vfo(&mut args);
            let Some(f) = args.first().and_then(|s| s.parse::<f64>().ok()) else {
                return (rprt(-1), false);
            };
            let hz = f.round() as i64;
            if !sh.rig.lock().unwrap().can_tune(hz) {
                return (rprt(-1), false);
            }
            set_frequency(sh, true, hz);
            (rprt(0), false)
        }
        "x" | "\\get_split_mode" => {
            let _ = take_vfo(&mut args);
            let (name, width) = hamlib_mode(sh.rig.lock().unwrap().mode_b);
            (format!("{}\n{}\n", name, width), false)
        }
        "X" | "\\set_split_mode" => {
            let _ = take_vfo(&mut args);
            let Some(id) = args.first().and_then(|n| k3_mode(n)) else {
                return (rprt(-1), false);
            };
            set_mode(sh, true, id);
            (rprt(0), false)
        }

        _ => (rprt(-11), false),
    }
}

/// Capability block a Hamlib NET client reads when it connects. Describes a plain HF
/// transceiver with VFO A/B, the modes we map, and CAT PTT.
fn dump_state(two_m: bool) -> String {
    // Modes: AM CW USB LSB FM CWR PKTLSB PKTUSB
    let modes = "0xcaf";
    let mut s = String::new();
    s.push_str("1\n"); // protocol version
    s.push_str("2029\n"); // model (Elecraft K3)
    s.push_str("0\n"); // ITU region
    s.push_str(&format!(
        "100000.000000 60000000.000000 {} -1 -1 0x3 0x1\n",
        modes
    ));
    const RANGE_2M: &str = "144000000.000000 148000000.000000";
    if two_m {
        s.push_str(&format!("{} {} -1 -1 0x3 0x1\n", RANGE_2M, modes));
    }
    s.push_str("0 0 0 0 0 0 0\n"); // end of RX ranges
    s.push_str(&format!(
        "100000.000000 60000000.000000 {} 5000 110000 0x3 0x1\n",
        modes
    ));
    if two_m {
        s.push_str(&format!("{} {} 100 10000 0x3 0x1\n", RANGE_2M, modes));
    }
    s.push_str("0 0 0 0 0 0 0\n"); // end of TX ranges
    s.push_str(&format!("{} 10\n", modes)); // tuning step
    s.push_str("0 0\n");
    s.push_str(&format!("{} 2400\n", modes)); // filter
    s.push_str("0 0\n");
    s.push_str("0\n0\n0\n0\n"); // max RIT, max XIT, max IF shift, announces
    s.push_str("\n\n"); // preamp list, attenuator list
    s.push_str("0x0\n0x0\n0x0\n0x0\n0x0\n0x0\n"); // get/set func, level, parm masks
    s.push_str("vfo_ops=0x0\n");
    s.push_str("ptt_type=0x1\n"); // CAT PTT
    s.push_str("targetable_vfo=0x0\n");
    s.push_str("has_set_vfo=1\n");
    s.push_str("has_get_vfo=1\n");
    s.push_str("has_set_freq=1\n");
    s.push_str("has_get_freq=1\n");
    s.push_str("timeout=0\n");
    s.push_str("done\n");
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::comms::BAND_2M;

    #[test]
    fn bands() {
        assert_eq!(band_of_hz(14_074_000), Some(5));
        assert_eq!(band_of_hz(144_200_000), Some(BAND_2M));
        assert_eq!(band_of_hz(44_200_000), None);
    }

    #[test]
    fn dump_state_lists_2m_only_when_fitted() {
        assert!(!dump_state(false).contains("144000000"));
        let s = dump_state(true);
        assert_eq!(s.matches("144000000.000000 148000000.000000").count(), 2);
    }
}
