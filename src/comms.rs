//! Serial CAT communications with the K3 / P3 and shared rig state.

use regex::Regex;
use serde::{Deserialize, Serialize};
use serialport::SerialPort;
use std::{
    io::{Read, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::Receiver,
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

/// CAT traffic log (cat_log.txt beside the config), on when the program is started with
/// the environment variable K3P3_CAT_LOG=1. For diagnosing what the radio sends back.
pub(crate) fn cat_log(dir: &str, s: &str) {
    use std::sync::OnceLock;
    static LOG: OnceLock<Option<Mutex<(std::fs::File, Instant)>>> = OnceLock::new();
    let log = LOG.get_or_init(|| {
        if std::env::var("K3P3_CAT_LOG").map_or(true, |v| v.is_empty() || v == "0") {
            return None;
        }
        std::fs::File::create(crate::platform::config_write_path("cat_log.txt"))
            .ok()
            .map(|f| Mutex::new((f, Instant::now())))
    });
    if let Some(m) = log {
        if let Ok(mut g) = m.lock() {
            let t = g.1.elapsed().as_secs_f64();
            // Show non-ASCII bytes (IC / DS flag bytes) as <hex>
            let shown: String = s
                .chars()
                .map(|c| if (' '..='~').contains(&c) { c.to_string() } else { format!("<{:02X}>", c as u32) })
                .collect();
            let _ = writeln!(g.0, "{:9.3} {} {}", t, dir, shown);
        }
    }
}

/// Who keyed the radio and whether it took it: ptt.log beside the config, always kept, new with
/// every start of the program. For faults that come and go.
pub(crate) fn ptt_log(s: &str) {
    use std::sync::OnceLock;
    static LOG: OnceLock<Option<Mutex<(std::fs::File, usize)>>> = OnceLock::new();
    cat_log("  ptt", s);
    if cfg!(test) {
        return;
    }
    let log = LOG.get_or_init(|| std::fs::File::create(crate::platform::config_write_path("ptt.log")).ok().map(|f| Mutex::new((f, 0))));
    if let Some(mut g) = log.as_ref().and_then(|m| m.lock().ok()) {
        if g.1 < 1_000_000 {
            let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_millis());
            let line = format!("{} .{:03}  {}\n", crate::utc_now(), ms, s);
            g.1 += line.len();
            let _ = g.0.write_all(line.as_bytes());
        }
    }
}

/// Where the radio is: a COM port, or a Hamlib rigctld server that has the radio.
#[derive(Clone, Debug, PartialEq)]
pub enum CatTarget {
    /// `yaesu`: which Yaesu radio, if one, behind the translator in yaesu.rs
    Serial { port: String, rate: u32, yaesu: Option<crate::yaesu::Model> },
    Hamlib { host: String, port: u16 },
    /// Another PC running this program has the radio (see remote.rs)
    Remote { host: String, port: u16, password: String },
}

impl CatTarget {
    pub fn is_yaesu(&self) -> bool {
        matches!(self, CatTarget::Serial { yaesu: Some(_), .. })
    }

    /// For the status line: "COM5" or "Hamlib 127.0.0.1:4532"
    pub fn label(&self) -> String {
        match self {
            CatTarget::Serial { port, .. } => port.clone(),
            CatTarget::Hamlib { host, port } => format!("Hamlib {}:{}", host, port),
            CatTarget::Remote { host, .. } => host.clone(),
        }
    }
}

/// A CAT connection: bytes out, the radio's reply bytes in.
trait CatPort: Read + Write + Send {
    /// Commands written but not yet answered (a Hamlib link paces them; a COM port has none)
    fn backlog(&self) -> usize {
        0
    }
}

struct SerialLink(Box<dyn SerialPort>);

impl Read for SerialLink {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for SerialLink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl CatPort for SerialLink {}

impl CatPort for crate::yaesu::YaesuLink<SerialLink> {
    fn backlog(&self) -> usize {
        self.waiting()
    }
}

/// Commands sent to rigctld ahead of their answers. rigctld answers in order, so a few
/// in flight keep the link busy without building a queue at the server.
const HAMLIB_IN_FLIGHT: usize = 3;
/// No answer at all for this long: assume the answers were lost and carry on
const HAMLIB_STALL: Duration = Duration::from_secs(3);

/// The radio through a Hamlib rigctld server (radio model K3 / KX3). Each CAT command
/// goes out as an extended raw command ("+w FA;"), and the radio's reply is taken out
/// of rigctld's answer ("Reply: FA00014074000;" ... "RPRT 0"; replies with bytes above
/// 0x7F come as "\0x49\0x43..."). So the rest of the program sees plain CAT, as from a
/// COM port. PTT uses Hamlib's own T command, which is answered at once.
struct HamlibLink {
    sock: std::net::TcpStream,
    /// Commands waiting to be sent, each a whole rigctld line without the newline
    queue: std::collections::VecDeque<String>,
    in_flight: usize,
    /// rigctld output not yet split into lines (bytes as Latin-1 chars)
    text: String,
    /// The radio's reply bytes, ready for read()
    out: std::collections::VecDeque<u8>,
    last_heard: Instant,
    dead: bool,
}

impl HamlibLink {
    fn connect(host: &str, port: u16) -> Option<Self> {
        use std::net::ToSocketAddrs;
        let addr = (host, port).to_socket_addrs().ok()?.next()?;
        let sock = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(1500)).ok()?;
        let _ = sock.set_nodelay(true);
        sock.set_read_timeout(Some(Duration::from_millis(10))).ok()?;
        Some(HamlibLink {
            sock,
            queue: std::collections::VecDeque::new(),
            in_flight: 0,
            text: String::new(),
            out: std::collections::VecDeque::new(),
            last_heard: Instant::now(),
            dead: false,
        })
    }

    fn send_queued(&mut self) -> std::io::Result<()> {
        if self.in_flight > 0 && self.last_heard.elapsed() >= HAMLIB_STALL {
            self.in_flight = 0;
        }
        while self.in_flight < HAMLIB_IN_FLIGHT {
            let Some(line) = self.queue.pop_front() else { break };
            if self.in_flight == 0 {
                self.last_heard = Instant::now();
            }
            let mut bytes: Vec<u8> = line.chars().map(|c| c as u8).collect();
            bytes.push(b'\n');
            if let Err(e) = self.sock.write_all(&bytes) {
                self.dead = true;
                return Err(e);
            }
            self.in_flight += 1;
        }
        Ok(())
    }

    /// Take complete lines of rigctld output apart
    fn take_lines(&mut self) {
        while let Some(i) = self.text.find('\n') {
            let raw: String = self.text.drain(..=i).collect();
            let line: String = raw.chars().filter(|&c| c != '\r' && c != '\0' && c != '\n').collect();
            if let Some(rest) = line.strip_prefix("Reply: ") {
                let (data, done) = match rest.find("RPRT") {
                    Some(k) => (&rest[..k], true),
                    None => (rest, false),
                };
                if data.starts_with("\\0x") {
                    // Bytes above 0x7F: "\0x49\0x43\0xC0...\0x3B\0x0D 9"
                    let hex = data.split(' ').next().unwrap_or("");
                    for h in hex.split("\\0x").filter(|h| !h.is_empty()) {
                        if let Ok(b) = u8::from_str_radix(h, 16) {
                            if b != b'\r' && b != b'\n' {
                                self.out.push_back(b);
                            }
                        }
                    }
                } else {
                    self.out.extend(data.chars().map(|c| c as u8));
                }
                if done {
                    self.in_flight = self.in_flight.saturating_sub(1);
                }
            } else if line.starts_with("RPRT") {
                self.in_flight = self.in_flight.saturating_sub(1);
            }
            // Anything else is rigctld repeating the command ("send_cmd: FA;", "set_ptt: 1")
        }
    }
}

impl Read for HamlibLink {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.send_queued()?;
        if self.out.is_empty() {
            let mut tmp = [0u8; 1024];
            match self.sock.read(&mut tmp) {
                Ok(0) => {
                    self.dead = true;
                    return Err(std::io::ErrorKind::ConnectionAborted.into());
                }
                Ok(n) => {
                    self.last_heard = Instant::now();
                    self.text.extend(tmp[..n].iter().map(|&b| b as char));
                    self.take_lines();
                    self.send_queued()?;
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    return Err(std::io::ErrorKind::TimedOut.into());
                }
                Err(e) => {
                    self.dead = true;
                    return Err(e);
                }
            }
        }
        let n = buf.len().min(self.out.len());
        for (i, b) in self.out.drain(..n).enumerate() {
            buf[i] = b;
        }
        Ok(n)
    }
}

impl Write for HamlibLink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.dead {
            return Err(std::io::ErrorKind::ConnectionAborted.into());
        }
        let text: String = buf.iter().map(|&b| b as char).collect();
        for cmd in text.split_inclusive(';') {
            let cmd = cmd.trim_matches(|c| c == '\r' || c == '\n');
            if cmd.is_empty() || cmd == ";" {
                continue;
            }
            match cmd {
                // PTT ahead of anything waiting, through Hamlib's own (fast) PTT command
                "TX;" => self.queue.push_front("+T 1".to_string()),
                "RX;" => self.queue.push_front("+T 0".to_string()),
                _ => self.queue.push_back(format!("+w {}", cmd)),
            }
        }
        self.send_queued()?;
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl CatPort for HamlibLink {
    fn backlog(&self) -> usize {
        self.queue.len() + self.in_flight
    }
}

/// Open the radio's connection. A COM port gets DTR / RTS off (on the K3 they can key
/// the transmitter).
fn open_link(target: &CatTarget) -> Option<Box<dyn CatPort>> {
    match target {
        CatTarget::Serial { port, rate, yaesu } => {
            let mut p = serialport::new(port, *rate)
                .timeout(Duration::from_millis(10))
                .open()
                .ok()?;
            let _ = p.write_data_terminal_ready(false);
            let _ = p.write_request_to_send(false);
            if let Some(model) = yaesu {
                return Some(Box::new(crate::yaesu::YaesuLink::new(SerialLink(p), *model)));
            }
            Some(Box::new(SerialLink(p)))
        }
        CatTarget::Hamlib { host, port } => {
            HamlibLink::connect(host, *port).map(|l| Box::new(l) as Box<dyn CatPort>)
        }
        CatTarget::Remote { .. } => None, // (cat_worker never gets here with one)
    }
}

pub enum SerialCmd {
    Write(String),
    Reconnect(CatTarget),
    /// Wait (ms) before the next command, e.g. the K3 needs time to settle after a band change
    Pause(u64),
    /// Send nothing, but switch to fast polling for a while (e.g. a KAT500 tune is starting)
    Wake,
    /// The antenna analyzer's sweep: the radio is its own until that ends
    Sweep(Box<crate::analyzer::Plan>, crate::analyzer::Live),
    /// Key (true) or unkey the transmitter: sent ahead of anything queued, with polling
    /// held off for a moment so the radio acts on it at once
    Ptt(bool),
}

/// After a PTT change: no polls for this long (the radio switches without a backlog of
/// queries to answer first), and TX / RX replies to older polls are not believed.
const PTT_HOLD: Duration = Duration::from_millis(250);
/// Meter polling in DATA modes, where the meters need not swing smoothly: lighter, so PTT
/// and the digital-mode program's own commands get through quickly.
const METER_STEP_DATA: Duration = Duration::from_millis(150);
const METER_STEP_RX_DATA: Duration = Duration::from_millis(250);

/// How long polling stays fast after the last command or the last change seen at the rig.
const ACTIVE_HOLD: Duration = Duration::from_millis(3000);
/// Fast-mode state rotation step (FA/FB, #REF, #SCL, BN, MD ...).
const ACTIVE_STATE_STEP: Duration = Duration::from_millis(250);
/// Idle: one combined status burst per second.
const IDLE_STATE_STEP: Duration = Duration::from_millis(1000);
/// TX query cadence while active (meters off): keeps TUNE / PTT feeling immediate.
const ACTIVE_TX_STEP: Duration = Duration::from_millis(250);
/// Meter cadence when the meters are shown: fast while transmitting, slower while receiving.
const METER_STEP: Duration = Duration::from_millis(45);
const METER_STEP_RX: Duration = Duration::from_millis(100);
/// After a band change the K3 switches relays and reloads per-band DSP settings with its
/// audio muted. CAT traffic during that window can leave the audio stuck muted (only
/// plugging / unplugging headphones brought it back), so the worker sends nothing at all --
/// no polls and no queued commands -- for this long.
const BAND_SETTLE: Duration = Duration::from_millis(700);

/// True if this CAT write sets a band (BNnn;) or jumps a VFO by more than 1 MHz
/// (which on the K3 usually means a band change).
fn is_band_change(cmd: &str, fa_hz: i64, fb_hz: i64) -> bool {
    cmd.split(';').any(|c| {
        if let Some(d) = c.strip_prefix("BN") {
            // a set (BN05), not a BN; or BN$; query
            return !d.is_empty() && !d.starts_with('$');
        }
        let (rest, cur) = if let Some(d) = c.strip_prefix("FA") {
            (d, fa_hz)
        } else if let Some(d) = c.strip_prefix("FB") {
            (d, fb_hz)
        } else {
            return false;
        };
        rest.parse::<i64>()
            .map_or(false, |f| (f - cur).abs() > 1_000_000)
    })
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct RigState {
    pub frequency: i64,
    pub frequency_b: i64,
    // VFO B goes along when VFO A changes band (the KX3 cannot work cross-band). Not on a
    // Yaesu, whose two VFOs are independent.
    pub b_follows_a: bool,
    // 2 m ticked in Setup: the radio has the module or a transverter for it
    pub has_2m: bool,
    // Last VFO A frequency read on 2 m, to return to
    pub last_2m: Option<i64>,
    // TX / RX VFO selection (FT; / FR;) -- split = TX on B while RX on A
    pub tx_vfo_b: bool,
    pub rx_vfo_b: bool,
    // Band / mode currently reported for VFO B (BN$; / MD$;)
    pub band_b: Option<u8>,
    // K3 sub receiver on/off (SB;)
    pub sub_on: bool,
    // VFO A / VFO B lock (LK; / LK$;)
    pub lock_a: bool,
    pub lock_b: bool,
    pub mode_b: Option<u8>,
    // Last band / mode reported for VFO A. Unlike band_id / mode_id (consumed by the UI),
    // these stay put so other threads (the rigctl server) can read them.
    pub band_a: Option<u8>,
    pub mode_a: Option<u8>,
    #[serde(skip)]
    pub band_id: Option<u8>,
    #[serde(skip)]
    pub mode_id: Option<u8>,
    #[serde(skip)]
    pub span_val: Option<u32>,
    #[serde(skip)]
    pub scale_val: Option<f32>,
    #[serde(skip)]
    pub ref_val: Option<f32>,
    pub connected: bool,
    pub status_msg: String,

    // K3 Meter states
    pub is_tx: bool,
    pub s_meter_bars: f32,
    pub pwr_bars: f32,
    // Transmit power in watts (K3: BG bars x 10; KX3: PO; in tenths of a watt)
    pub pwr_watts: f32,
    pub swr_val: f32,

    // CW / Data Text Decode buffer (TB;)
    pub cw_text: String,
    /// The CW skimmer's lines (None: an empty one), and what is wrong with it: "" nothing,
    /// None it does not run (or the base is too old to have one)
    pub skim: Vec<Option<crate::skimmer::Line>>,
    pub skim_note: Option<String>,

    // Front-panel status for the K3-style LCD (polled only when no P3 is fitted)
    pub ant: Option<u8>,        // AN; 1 or 2
    pub agc_slow: Option<bool>, // GT; 002 fast, 004 slow
    pub preamp: Option<bool>,   // PA;
    pub atten: Option<bool>,    // RA;
    pub front_end: Option<(u8, u8)>, // FE; Yaesu preamp and attenuator steps (yaesu.rs)
    pub bw_hz: Option<u32>,     // BW; (10 Hz units on the wire)
    pub vox: Option<bool>,      // VX;
    /// Yaesu: where the transmit sound comes from in this mode (XS; see yaesu.rs): 0 the mic,
    /// 1 the input programs use, 2 another jack, 9 none (CW, RTTY)
    pub tx_sound: Option<u8>,
    /// RF power the radio is set to, watts (PC; see power.rs)
    pub power: Option<f32>,
    /// Transmit sound levels as the radio has them: the mic's gain (MG; an Elecraft's LINE IN
    /// too), on a Yaesu the gain of the input programs use in this mode (XL), and the speech
    /// compression with its own switch on a Yaesu (CP / XP; an Elecraft is off at 0)
    pub mic_gain: Option<u16>,
    pub line_level: Option<u16>,
    pub comp: Option<u16>,
    pub comp_on: Option<bool>,
    pub nb: Option<bool>,       // NB; (main receiver)
    pub dual_pb: Option<bool>,  // IC; byte c bit 5: CW dual passband (K3) or APF on
    pub full_qsk: Option<bool>, // IC; byte c bit 6: full QSK (1) or semi break-in (0)
    // Noise reduction and notch (auto or manual), from DS; read in K3 extended mode (K31)
    pub nr: Option<bool>,
    pub ntch: Option<bool>,
    pub center_hz: Option<u32>, // IS; passband centre (audio Hz)
    // VFO B's own filter (K3): width from BW$, centre from IS read while BSET is on
    pub bw_b_hz: Option<u32>,
    pub center_b_hz: Option<u32>,
    // BSET (the K3 showing and setting VFO B's settings), from IC byte a bit 6. While it is
    // on, BW / IS replies are VFO B's.
    pub bset: Option<bool>,
    pub cw_pitch_hz: Option<u32>, // CW; (10 Hz units on the wire)
    // CW keyer speed in WPM (KS;)
    pub keyer_wpm: Option<u32>,
    // KY; reply: the K3's CW text buffer is full. ky_replies counts the replies, so the
    // keyer can tell a fresh answer from an old one.
    pub ky_full: bool,
    pub ky_replies: u64,
}

/// Everything the K3 LCD's annunciators need, in one burst (sent when an LCD appears).
pub const LCD_STATUS_QUERY: &str = "AN;GT;PA;RA;BW;IS;CW;VX;NB;IC;";

/// The filter's width, shift and CW pitch: what the I/Q display's passband bars need.
pub const PASSBAND_QUERY: &str = "BW;IS;CW;";

/// NR and notch state. Only DS reports them, and only in K3 extended mode, so switch to
/// it for this one read and straight back (one burst, so nothing else is sent between).
pub const NR_NTCH_QUERY: &str = "K31;DS;K30;";

impl Default for RigState {
    fn default() -> Self {
        Self {
            frequency: 14_074_000,
            frequency_b: 14_074_000,
            b_follows_a: true,
            has_2m: false,
            last_2m: None,
            tx_vfo_b: false,
            rx_vfo_b: false,
            band_b: None,
            sub_on: false,
            lock_a: false,
            lock_b: false,
            mode_b: None,
            band_a: None,
            mode_a: None,
            band_id: None,
            mode_id: None,
            span_val: None,
            scale_val: None,
            ref_val: None,
            connected: false,
            status_msg: "Initializing...".into(),
            is_tx: false,
            s_meter_bars: 0.0,
            pwr_bars: 0.0,
            pwr_watts: 0.0,
            swr_val: 1.0,
            cw_text: String::new(),
            skim: Vec::new(),
            skim_note: None,
            ant: None,
            agc_slow: None,
            preamp: None,
            atten: None,
            front_end: None,
            bw_hz: None,
            vox: None,
            tx_sound: None,
            power: None,
            mic_gain: None,
            line_level: None,
            comp: None,
            comp_on: None,
            nb: None,
            dual_pb: None,
            full_qsk: None,
            nr: None,
            ntch: None,
            center_hz: None,
            bw_b_hz: None,
            center_b_hz: None,
            bset: None,
            cw_pitch_hz: None,
            keyer_wpm: None,
            ky_full: false,
            ky_replies: 0,
        }
    }
}

impl RigState {
    /// Add decoded CW, and keep the last 240 characters.
    pub fn add_cw_text(&mut self, text: &str) {
        self.cw_text.push_str(text);
        let n = self.cw_text.chars().count();
        if n > 240 {
            self.cw_text = self.cw_text.chars().skip(n - 240).collect();
        }
    }

    /// Split is on when transmitting on VFO B while receiving on VFO A.
    pub fn is_split(&self) -> bool {
        self.tx_vfo_b && !self.rx_vfo_b
    }

    /// SPLIT with the two VFOs on different bands, in words: the radio would transmit into an
    /// antenna set for another band. TUNE and an app's PTT are refused then.
    pub fn split_bands(&self) -> Option<String> {
        let band = |hz| crate::rigctl::band_of_hz(hz);
        let name = |hz| band_name_of(band(hz)).unwrap_or("no ham band");
        (self.is_split() && band(self.frequency) != band(self.frequency_b))
            .then(|| format!("SPLIT is on with VFO B (transmit) on {} and VFO A on {}", name(self.frequency_b), name(self.frequency)))
    }

    /// Commands on their way to the radio, without a TUNE that `split_bands` forbids. None:
    /// nothing to change. (While it transmits the same button ends TUNE.)
    fn hold_tune(&self, cmds: &str) -> Option<String> {
        let tune = |c: &str| c == "SWH16";
        if self.is_tx || !cmds.split(';').any(tune) || self.split_bands().is_none() {
            return None;
        }
        Some(cmds.split(';').filter(|c| !c.is_empty() && !tune(c)).map(|c| format!("{c};")).collect())
    }

    /// A frequency the radio may be sent to: up to 60 MHz, and 2 m when ticked in
    /// Setup. (Asked for a band it lacks, a K3 goes to the nearest one it has instead.)
    pub fn can_tune(&self, hz: i64) -> bool {
        match crate::rigctl::band_of_hz(hz) {
            Some(BAND_2M) => self.has_2m,
            _ => (100_000..=60_000_000).contains(&hz),
        }
    }

    /// Where to go when 2 m is picked: where VFO A last was on it.
    pub fn vhf_start_hz(&self, band: u8) -> i64 {
        match band {
            BAND_2M => self.last_2m,
            _ => None,
        }
        .unwrap_or_else(|| band_default_hz(band))
    }
}

pub fn band_list() -> &'static [(&'static str, u8)] {
    &[
        ("160 M", 0),
        ("80 M", 1),
        ("60 M", 2),
        ("40 M", 3),
        ("30 M", 4),
        ("20 M", 5),
        ("17 M", 6),
        ("15 M", 7),
        ("12 M", 8),
        ("10 M", 9),
        ("6 M", 10),
    ]
}

/// App code for 2 m. Not a radio code: a K3 / KX3 reports 2 m as one of its transverter
/// bands (BN 16-24), whichever the owner assigned, so the app tells it by frequency and
/// selects it by frequency, never with BN.
pub const BAND_2M: u8 = 102;

/// The bands above 6 m the app knows, in the same form as `band_list`.
pub const VHF_BANDS: [(&str, u8); 1] = [("2 M", BAND_2M)];

/// Top of 6 m. Above it the signal leaves by the 2 m module's own antenna jack, so the HF
/// amplifier, antenna switch and tuner must not follow or be keyed.
pub const TOP_OF_6M_HZ: i64 = 54_000_000;

pub fn is_vhf(band: Option<u8>) -> bool {
    VHF_BANDS.iter().any(|&(_, id)| Some(id) == band)
}

/// Every band: `band_list` (160 M to 6 M, the radio's own BN codes), then 2 M.
pub fn all_bands() -> impl Iterator<Item = (&'static str, u8)> {
    band_list().iter().copied().chain(VHF_BANDS)
}

/// The band to show for a BN / BN$ report: a transverter band (16-24) on 2 m is
/// 2 M; any other code is kept as it is.
pub fn band_from_report(code: u8, hz: i64) -> u8 {
    match crate::rigctl::band_of_hz(hz) {
        Some(b) if (16..=24).contains(&code) && is_vhf(Some(b)) => b,
        _ => code,
    }
}

/// Frequency (Hz) in an FA / FB reply such as "FA00144200000;": 11 digits.
fn parse_vfo_hz(reply: &str) -> Option<i64> {
    reply.get(2..)?.strip_suffix(';')?.parse().ok()
}

pub fn mode_list() -> &'static [(&'static str, u8)] {
    &[
        ("LSB", 1),
        ("USB", 2),
        ("CW", 3),
        ("FM", 4),
        ("AM", 5),
        ("DATA", 6),
        ("CW-R", 7),
        ("DATA-R", 9),
    ]
}

pub fn band_name_of(id: Option<u8>) -> Option<&'static str> {
    let id = id?;
    all_bands().find(|&(_, i)| i == id).map(|(n, _)| n)
}

pub fn mode_name_of(id: Option<u8>) -> Option<&'static str> {
    let id = id?;
    mode_list().iter().find(|&&(_, i)| i == id).map(|&(n, _)| n)
}

pub fn band_id_of(name: &str) -> Option<u8> {
    all_bands().find(|&(n, _)| n == name).map(|(_, i)| i)
}

pub fn mode_id_of(name: &str) -> Option<u8> {
    mode_list()
        .iter()
        .find(|&&(n, _)| n == name)
        .map(|&(_, i)| i)
}

/// The K3 only lets CAT set the band of VFO A (BN). For VFO B the band follows the
/// frequency, so picking a band for B moves it to this typical frequency (Hz) in that band.
pub fn band_default_hz(band_id: u8) -> i64 {
    match band_id {
        0 => 1_850_000,   // 160 M
        1 => 3_750_000,   // 80 M
        2 => 5_357_000,   // 60 M
        3 => 7_150_000,   // 40 M
        4 => 10_130_000,  // 30 M
        5 => 14_200_000,  // 20 M
        6 => 18_130_000,  // 17 M
        7 => 21_250_000,  // 15 M
        8 => 24_950_000,  // 12 M
        9 => 28_400_000,  // 10 M
        10 => 50_125_000, // 6 M
        BAND_2M => 144_200_000,
        _ => 14_200_000,
    }
}

/// The CAT thread: the radio on this PC, or the link to the PC that has it.
#[allow(clippy::too_many_arguments)]
pub fn cat_worker(
    target: CatTarget,
    rx: Receiver<SerialCmd>,
    rig_state: Arc<Mutex<RigState>>,
    cw_decode_active: Arc<AtomicBool>,
    meter_poll_active: Arc<AtomicBool>,
    p3_active: Arc<AtomicBool>,
    lcd_active: Arc<AtomicBool>,
    passband_active: Arc<AtomicBool>,
    kx3_active: Arc<AtomicBool>,
    link: crate::remote::Link,
    running: Arc<AtomicBool>,
) {
    let mut next = Some(target);
    while let Some(target) = next {
        next = if let CatTarget::Remote { host, port, password } = &target {
            let next = link.run(host, *port, password, &rx, &rig_state, &running);
            // Nothing of the other radio stays behind
            let mut st = rig_state.lock().unwrap();
            *st = RigState { has_2m: st.has_2m, ..RigState::default() };
            next
        } else {
            serial_worker(
                target,
                &rx,
                Arc::clone(&rig_state),
                Arc::clone(&cw_decode_active),
                Arc::clone(&meter_poll_active),
                Arc::clone(&p3_active),
                Arc::clone(&lcd_active),
                Arc::clone(&passband_active),
                Arc::clone(&kx3_active),
                Arc::clone(&running),
            )
        };
    }
}

/// Work with the radio until told to end, or to connect to another PC instead (returned).
#[allow(clippy::too_many_arguments)]
fn serial_worker(
    mut target: CatTarget,
    rx: &Receiver<SerialCmd>,
    rig_state: Arc<Mutex<RigState>>,
    cw_decode_active: Arc<AtomicBool>,
    meter_poll_active: Arc<AtomicBool>,
    p3_active: Arc<AtomicBool>,
    // K3 LCD on screen: poll its front-panel annunciators (AN / GT / PA / RA / BW)
    lcd_active: Arc<AtomicBool>,
    // I/Q panadapter on screen: poll the filter width / shift / pitch for its passband bars
    // (the LCD poll already includes them)
    passband_active: Arc<AtomicBool>,
    // The radio is a KX3: no TM, no R/T flag in BG (TX from TQ), power from PO
    kx3_active: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
) -> Option<CatTarget> {
    let re_fa = Regex::new(r"FA0[^;]*;").unwrap();
    let re_fb = Regex::new(r"FB0[^;]*;").unwrap();
    let re_ft = Regex::new(r"FT[01];").unwrap();
    let re_fr = Regex::new(r"FR[01];").unwrap();
    let re_sb = Regex::new(r"SB[01];").unwrap();
    let re_lkb = Regex::new(r"LK\$([01]);").unwrap();
    let re_lk = Regex::new(r"LK([01]);").unwrap();
    let re_bn = Regex::new(r"BN[^;]*;").unwrap();
    let re_bnb = Regex::new(r"BN\$[^;]*;").unwrap();
    let re_mdb = Regex::new(r"MD\$[^;]*;").unwrap();
    let re_md = Regex::new(r"MD[^;]*;").unwrap();
    let re_spn = Regex::new(r"#SPN[^;]*;").unwrap();
    let re_scl = Regex::new(r"#SCL[^;]*;").unwrap();
    let re_ref = Regex::new(r"#REF[^;]*;").unwrap();
    let re_bg = Regex::new(r"BG[^;]*;").unwrap();
    let re_sw = Regex::new(r"SW[^;]*;").unwrap();
    let re_tq = Regex::new(r"TQ[01];").unwrap();
    let re_an = Regex::new(r"AN[12];").unwrap();
    let re_gt = Regex::new(r"GT\d{3}[^;]*;").unwrap();
    let re_pa = Regex::new(r"PA[01];").unwrap();
    let re_ra = Regex::new(r"RA\d{2};").unwrap();
    let re_xs = Regex::new(r"^XS\d;").unwrap();
    let re_fe = Regex::new(r"^FE\d\d;").unwrap();
    let re_bw = Regex::new(r"BW\d{4};").unwrap();
    // VFO B's filter width (BW$), 10 Hz units
    let re_bw_b = Regex::new(r"^BW\$(\d{4});").unwrap();
    let re_vx = Regex::new(r"VX[01];").unwrap();
    let re_pc = Regex::new(r"^PC\d{3}[01]?;").unwrap();
    let re_nb = Regex::new(r"NB[01];").unwrap();
    // IC: five flag bytes, each with bit 7 set (so never ';'), read as Latin-1 chars
    let re_ic = Regex::new(r"^IC(.{5});").unwrap();
    // DS: 8 display characters, the icon byte and (in K31 mode) the extra icon byte
    let re_ds = Regex::new(r"^DS(.{8})(.)(.);").unwrap();
    // IS: a space, then the passband centre in Hz
    let re_is = Regex::new(r"IS (\d{4});").unwrap();
    // CW pitch, 10 Hz units (anchored: "CW" can turn up inside other text)
    let re_cwp = Regex::new(r"^CW(\d{2});").unwrap();
    let re_ks = Regex::new(r"^KS(\d{3});").unwrap();
    // (XPnnnb: a Yaesu's, with its switch)
    let re_level = Regex::new(r"^(MG|XL|CP|XP)(\d{3})([01]?);").unwrap();
    let re_ky = Regex::new(r"^KY([0-2]);").unwrap();
    // Power output, tenths of a watt: three digits from a KX3, four from yaesu.rs (100 W)
    let re_po = Regex::new(r"^PO(\d{3,4});").unwrap();

    let open_port = |target: &CatTarget, cw_on: bool, p3: bool, lcd: bool| -> Option<Box<dyn CatPort>> {
        let mut p = open_link(target)?;
        // Disable unsolicited K3 terminal text streaming (TT0;) on startup
        let mut init_cmd = b"TT0;".to_vec();
        if p3 {
            init_cmd.extend_from_slice(b"#SPN;#SCL;#REF;");
        }
        if lcd {
            init_cmd.extend_from_slice(LCD_STATUS_QUERY.as_bytes());
        } else if passband_active.load(Ordering::Relaxed) {
            init_cmd.extend_from_slice(PASSBAND_QUERY.as_bytes());
        }
        init_cmd.extend_from_slice(b"FB;FT;FR;LK;LK$;KS;");
        if cw_on {
            init_cmd.extend_from_slice(b"TB;");
        }
        cat_log("->", &String::from_utf8_lossy(&init_cmd));
        let _ = p.write_all(&init_cmd);
        Some(p)
    };

    let mut port = open_port(
        &target,
        cw_decode_active.load(Ordering::Relaxed),
        p3_active.load(Ordering::Relaxed),
        lcd_active.load(Ordering::Relaxed),
    );
    {
        let mut st = rig_state.lock().unwrap();
        st.connected = port.is_some();
        st.b_follows_a = !target.is_yaesu();
        st.status_msg = if port.is_some() {
            format!("CAT: {}", target.label())
        } else {
            format!("CAT Offline ({})", target.label())
        };
    }

    let mut slow_step: u8 = 0;
    let mut idle_step: u8 = 0;
    let mut last_band: Option<u8> = None;
    let mut last_mode: Option<u8> = None;
    let mut read_buf = String::new();
    let mut last_fast_poll = Instant::now();
    // TM0; (K3 meter to SWR/RF) is sent once when the meters are switched on or the port
    // opens, and again at the start of each transmission. These track when it is due.
    let mut tm0_sent = false;
    let mut prev_tx = false;
    let mut vfo_check_due = false;
    let mut port_was_open = false;
    let mut last_cw_poll = Instant::now();
    let mut last_slow_poll = Instant::now();
    let mut last_reconnect_try = Instant::now();
    // Start in fast mode so the UI fills in quickly after launch.
    let mut active_until = Instant::now() + ACTIVE_HOLD;
    // Send nothing until this time: the K3 is settling after a band change
    let mut quiet_until = Instant::now();
    // Commands waiting their turn (PTT skips the line)
    let mut pending: std::collections::VecDeque<SerialCmd> = std::collections::VecDeque::new();
    // After a PTT change: no polls, and no TX / RX state from replies, until then; then one
    // TQ; confirms the radio's state
    let mut ptt_hold_until = Instant::now();
    let mut ptt_confirm = false;
    let mut last_status_log = Instant::now();
    // A command that came while the loop rested
    let mut early: Option<SerialCmd> = None;
    // VFO A's band as last read back from the radio (FA;). When it changes, VFO B is moved
    // onto the same band: the KX3 cannot work cross-band, and A / B on different bands
    // confuses band follow and A>B. Kept here (not in RigState) so a change a client has
    // already written into RigState is still seen when the radio confirms it.
    let mut fa_band_seen: Option<u8> = None;

    while running.load(Ordering::SeqCst) {
        // PTT goes straight out, ahead of anything queued (even while settling after a band
        // change); everything else joins the queue
        while let Some(cmd) = early.take().or_else(|| rx.try_recv().ok()) {
            if let SerialCmd::Ptt(on) = cmd {
                ptt_log(if on { "PTT on, by CAT" } else { "PTT off, by CAT" });
                if let Some(p) = port.as_mut() {
                    cat_log("->", if on { "TX;" } else { "RX;" });
                    let _ = p.write_all(if on { b"TX;" } else { b"RX;" });
                }
                let mut st = rig_state.lock().unwrap();
                st.is_tx = on;
                if !on {
                    st.pwr_bars = 0.0;
                    st.pwr_watts = 0.0;
                    st.swr_val = 1.0;
                }
                drop(st);
                ptt_hold_until = Instant::now() + PTT_HOLD;
                ptt_confirm = true;
                active_until = Instant::now() + ACTIVE_HOLD;
            } else {
                pending.push_back(cmd);
            }
        }
        // Queued commands wait while the K3 settles after a band change
        while Instant::now() >= quiet_until {
            let Some(cmd) = pending.pop_front() else { break };
            match cmd {
                SerialCmd::Ptt(_) => {} // handled above
                SerialCmd::Sweep(plan, live) => {
                    use crate::analyzer::End;
                    let Some(p) = port.as_mut().filter(|_| matches!(target, CatTarget::Serial { .. })) else {
                        live.finish(End::Failed("The radio is not connected.".into()));
                        continue;
                    };
                    rig_state.lock().unwrap().is_tx = true; // (nobody else keys it now)
                    // Whatever comes meanwhile is dropped, or a program's PTT would key the radio
                    // just after. Anything that unkeys, or another connection, ends the sweep.
                    let mut kept = Vec::new();
                    let mut stop = || {
                        let mut end = !running.load(Ordering::SeqCst) || !kept.is_empty();
                        while let Ok(cmd) = rx.try_recv() {
                            match cmd {
                                SerialCmd::Ptt(_) => end = true,
                                SerialCmd::Write(s) if s.split(';').any(|c| c == "RX") => end = true,
                                SerialCmd::Reconnect(_) => {
                                    kept.push(cmd);
                                    end = true;
                                }
                                _ => {}
                            }
                        }
                        end
                    };
                    let mut trace = crate::analyzer::Trace::new(&crate::platform::config_write_path("analyzer.log"), &crate::platform::config_write_path("analyzer-before.log"), &plan);
                    crate::analyzer::run(p, &plan, &live, &mut stop, &mut |way, s| {
                        trace.line(way, s);
                        cat_log(way, s)
                    });
                    trace.line("end", &format!("{:?} {}", live.get().end, live.get().note));
                    stop();
                    pending.clear();
                    pending.extend(kept);
                    read_buf.clear();
                    let mut st = rig_state.lock().unwrap();
                    st.is_tx = false;
                    (st.pwr_bars, st.pwr_watts, st.swr_val) = (0.0, 0.0, 1.0);
                    drop(st);
                    active_until = Instant::now() + ACTIVE_HOLD;
                }
                SerialCmd::Write(s) => {
                    active_until = Instant::now() + ACTIVE_HOLD;
                    // An amplifier in use: no power above its limit, whoever asks
                    let s = crate::power::hold(&s, crate::power::cap()).unwrap_or(s);
                    let (fa, fb, held) = {
                        let st = rig_state.lock().unwrap();
                        (st.frequency, st.frequency_b, st.hold_tune(&s))
                    };
                    if held.is_some() {
                        ptt_log("TUNE refused: SPLIT is on with the VFOs on different bands");
                    }
                    let s = held.unwrap_or(s);
                    if let Some(p) = port.as_mut() {
                        cat_log("->", &s);
                        let _ = p.write_all(s.as_bytes());
                    }
                    if is_band_change(&s, fa, fb) {
                        // the rest stays queued until the radio has settled
                        quiet_until = Instant::now() + BAND_SETTLE;
                    }
                }
                SerialCmd::Pause(ms) => {
                    thread::sleep(Duration::from_millis(ms));
                }
                SerialCmd::Wake => {
                    active_until = Instant::now() + ACTIVE_HOLD;
                }
                SerialCmd::Reconnect(new_target @ CatTarget::Remote { .. }) => return Some(new_target),
                SerialCmd::Reconnect(new_target) => {
                    target = new_target;
                    read_buf.clear();
                    port = open_port(
                        &target,
                        cw_decode_active.load(Ordering::Relaxed),
                        p3_active.load(Ordering::Relaxed),
                        lcd_active.load(Ordering::Relaxed),
                    );
                    let mut st = rig_state.lock().unwrap();
                    st.b_follows_a = !target.is_yaesu();
                    st.front_end = None;
                    st.tx_sound = None;
                    (st.mic_gain, st.line_level, st.comp, st.comp_on) = (None, None, None, None);
                    st.connected = port.is_some();
                    st.status_msg = if port.is_some() {
                        format!("CAT: {}", target.label())
                    } else {
                        format!("CAT Offline ({})", target.label())
                    };
                }
            }
        }

        if port.is_none() && last_reconnect_try.elapsed() >= Duration::from_secs(3) {
            last_reconnect_try = Instant::now();
            port = open_port(
                &target,
                cw_decode_active.load(Ordering::Relaxed),
                p3_active.load(Ordering::Relaxed),
                lcd_active.load(Ordering::Relaxed),
            );
            let mut st = rig_state.lock().unwrap();
            st.connected = port.is_some();
            if port.is_some() {
                st.status_msg = format!("CAT: {}", target.label());
                active_until = Instant::now() + ACTIVE_HOLD;
            }
        }

        if let Some(p) = port.as_mut() {
            let mut tmp = [0u8; 512];
            if let Ok(n) = p.read(&mut tmp) {
                if n > 0 {
                    // Byte-for-byte (Latin-1): the K3 is ASCII except the IC; flag bytes,
                    // which have bit 7 set and would be lost to UTF-8 decoding
                    read_buf.extend(tmp[..n].iter().map(|&b| b as char));
                    if read_buf.len() > 4096 {
                        read_buf.clear();
                    }
                    while let Some(semi_idx) = read_buf.find(';') {
                        let msg: String = read_buf.drain(..=semi_idx).collect();
                        cat_log("<-", &msg);
                        let mut st = rig_state.lock().unwrap();
                        // Any change reported by the rig (knob turned, band/mode/TX switched at
                        // the radio) wakes fast polling so the UI follows it closely.
                        let mut changed = false;

                        // Just after a PTT change, replies to older polls still carry the old
                        // TX / RX state: ignore that part of them until the confirming TQ;
                        let ptt_settled = Instant::now() >= ptt_hold_until;
                        if let Some(m) = re_tq.find(&msg) {
                            // TQ0; = receive, TQ1; = transmit (cheap TX query when meters are off)
                            let tx = if ptt_settled { m.as_str().as_bytes()[2] == b'1' } else { st.is_tx };
                            if st.is_tx != tx {
                                ptt_log(if tx {
                                    "the radio transmits without PTT from here (sound at its jack, mic, TUNE or CW text)"
                                } else {
                                    "the radio went to receive by itself"
                                });
                            }
                            changed |= st.is_tx != tx;
                            st.is_tx = tx;
                            if !tx {
                                st.pwr_bars = 0.0;
                                st.pwr_watts = 0.0;
                                st.swr_val = 1.0;
                            }
                        } else if let Some(m) = re_bg.find(&msg) {
                            let s = m.as_str();
                            let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
                            let val = digits.parse::<f32>().unwrap_or(0.0);
                            if kx3_active.load(Ordering::Relaxed) {
                                // KX3: BGnn; with no R/T flag. TX comes from TQ; power from PO.
                                if !st.is_tx {
                                    st.s_meter_bars = val;
                                }
                            } else {
                                let tx = if ptt_settled { s.contains('T') } else { st.is_tx };
                                changed |= st.is_tx != tx;
                                st.is_tx = tx;
                                if tx {
                                    st.pwr_bars = val;
                                    // 10 W a bar on HF; on 2 m (10 W at most) 1 W a bar
                                    let vhf = is_vhf(crate::rigctl::band_of_hz(st.frequency));
                                    st.pwr_watts = val * if vhf { 1.0 } else { 10.0 };
                                } else {
                                    st.s_meter_bars = val;
                                    st.pwr_bars = 0.0;
                                    st.pwr_watts = 0.0;
                                    st.swr_val = 1.0;
                                }
                            }
                        } else if let Some(c) = re_po.captures(&msg) {
                            // POnnn; = KX3 output power in tenths of a watt
                            if let Ok(v) = c[1].parse::<f32>() {
                                if st.is_tx {
                                    st.pwr_watts = v / 10.0;
                                    // The LCD's RF bargraph: about one bar per watt, or per
                                    // 10 W for a 100 W radio
                                    st.pwr_bars = if c[1].len() == 4 { v / 100.0 } else { v / 10.0 };
                                }
                            }
                        } else if let Some(m) = re_sw.find(&msg) {
                            let s = m.as_str();
                            let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
                            if !digits.is_empty() && digits != "209" {
                                if let Ok(raw_swr) = digits.parse::<f32>() {
                                    st.swr_val = (raw_swr / 10.0).max(1.0);
                                }
                            }
                        } else if let Some(m) = re_fa.find(&msg) {
                            let s = m.as_str();
                            if s.len() > 6 {
                                if let Some(f) = parse_vfo_hz(s) {
                                    changed |= st.frequency != f;
                                    st.frequency = f;
                                    let band = crate::rigctl::band_of_hz(f);
                                    if band == Some(BAND_2M) {
                                        st.last_2m = Some(f);
                                    }
                                    // The radio's BN only says "transverter band" here
                                    if is_vhf(band) && st.band_a != band {
                                        st.band_a = band;
                                        st.band_id = band;
                                    }
                                    // (not while transmitting: the next read in receive does it)
                                    if band.is_some() && band != fa_band_seen && !st.is_tx {
                                        let first = fa_band_seen.is_none();
                                        fa_band_seen = band;
                                        // Not at start-up: only when A actually changes band
                                        // (a K3's VFO B may stay on HF while A is on 2 m: the
                                        // sub receiver still works there)
                                        let stay = is_vhf(band) && !kx3_active.load(Ordering::Relaxed);
                                        if !first && !stay && st.b_follows_a && crate::rigctl::band_of_hz(st.frequency_b) != band {
                                            st.frequency_b = f;
                                            pending.push_back(SerialCmd::Write(format!(
                                                "FB{:011};FB;BN$;",
                                                f
                                            )));
                                        }
                                    }
                                }
                            }
                        } else if let Some(m) = re_fb.find(&msg) {
                            let s = m.as_str();
                            if s.len() > 6 {
                                if let Some(f) = parse_vfo_hz(s) {
                                    changed |= st.frequency_b != f;
                                    st.frequency_b = f;
                                }
                            }
                        } else if let Some(m) = re_ft.find(&msg) {
                            // FT0; = TX on VFO A, FT1; = TX on VFO B
                            let v = m.as_str().as_bytes()[2] == b'1';
                            changed |= st.tx_vfo_b != v;
                            st.tx_vfo_b = v;
                        } else if let Some(m) = re_fr.find(&msg) {
                            // FR0; = RX on VFO A, FR1; = RX on VFO B
                            let v = m.as_str().as_bytes()[2] == b'1';
                            changed |= st.rx_vfo_b != v;
                            st.rx_vfo_b = v;
                        } else if let Some(c) = re_lkb.captures(&msg) {
                            // LK$1; = VFO B locked
                            let v = &c[1] == "1";
                            changed |= st.lock_b != v;
                            st.lock_b = v;
                        } else if let Some(c) = re_lk.captures(&msg) {
                            // LK1; = VFO A locked
                            let v = &c[1] == "1";
                            changed |= st.lock_a != v;
                            st.lock_a = v;
                        } else if let Some(m) = re_sb.find(&msg) {
                            // SB0; = sub receiver off, SB1; = on
                            let v = m.as_str().as_bytes()[2] == b'1';
                            changed |= st.sub_on != v;
                            st.sub_on = v;
                        } else if let Some(m) = re_bnb.find(&msg) {
                            // BN$nn; = VFO B band
                            let s = m.as_str();
                            if s.len() > 4 {
                                if let Ok(b) = s[3..s.len() - 1].parse::<u8>() {
                                    let b = band_from_report(b, st.frequency_b);
                                    changed |= st.band_b != Some(b);
                                    st.band_b = Some(b);
                                }
                            }
                        } else if let Some(m) = re_mdb.find(&msg) {
                            // MD$n; = VFO B mode
                            let s = m.as_str();
                            if s.len() > 4 {
                                if let Ok(md) = s[3..s.len() - 1].parse::<u8>() {
                                    changed |= st.mode_b != Some(md);
                                    st.mode_b = Some(md);
                                }
                            }
                        } else if let Some(m) = re_bn.find(&msg) {
                            let s = m.as_str();
                            if s.len() > 3 {
                                if let Ok(b) = s[2..s.len() - 1].parse::<u8>() {
                                    // band_id is take()n by the UI, so track the last value here
                                    changed |= last_band != Some(b);
                                    // Band changed at the radio (front panel, etc.): go quiet
                                    if last_band.is_some() && last_band != Some(b) {
                                        quiet_until = Instant::now() + BAND_SETTLE;
                                    }
                                    last_band = Some(b);
                                    let b = band_from_report(b, st.frequency);
                                    st.band_a = Some(b);
                                    st.band_id = Some(b);
                                }
                            }
                        } else if let Some(m) = re_md.find(&msg) {
                            let s = m.as_str();
                            if s.len() > 3 {
                                if let Ok(md) = s[2..s.len() - 1].parse::<u8>() {
                                    changed |= last_mode != Some(md);
                                    last_mode = Some(md);
                                    st.mode_a = Some(md);
                                    st.mode_id = Some(md);
                                }
                            }
                        } else if let Some(m) = re_spn.find(&msg) {
                            let s = m.as_str();
                            if s.len() > 5 {
                                if let Ok(span) = s[4..s.len() - 1].parse::<u32>() {
                                    st.span_val = Some(span);
                                }
                            }
                        } else if let Some(m) = re_scl.find(&msg) {
                            let s = m.as_str();
                            if s.len() > 5 {
                                if let Ok(scl) = s[4..s.len() - 1].parse::<f32>() {
                                    st.scale_val = Some(scl);
                                }
                            }
                        } else if let Some(m) = re_ref.find(&msg) {
                            let s = m.as_str();
                            if s.len() > 5 {
                                if let Ok(rf) = s[4..s.len() - 1].parse::<f32>() {
                                    st.ref_val = Some(rf);
                                }
                            }
                        } else if let Some(m) = re_an.find(&msg) {
                            let v = m.as_str().as_bytes()[2] - b'0';
                            changed |= st.ant != Some(v);
                            st.ant = Some(v);
                        } else if let Some(m) = re_gt.find(&msg) {
                            // GT002; = fast AGC, GT004; = slow AGC
                            let v = &m.as_str()[2..5] == "004";
                            changed |= st.agc_slow != Some(v);
                            st.agc_slow = Some(v);
                        } else if let Some(m) = re_pa.find(&msg) {
                            let v = m.as_str().as_bytes()[2] == b'1';
                            changed |= st.preamp != Some(v);
                            st.preamp = Some(v);
                        } else if let Some(m) = re_ra.find(&msg) {
                            let v = &m.as_str()[2..4] != "00";
                            changed |= st.atten != Some(v);
                            st.atten = Some(v);
                        } else if let Some(m) = re_fe.find(&msg) {
                            let b = m.as_str().as_bytes();
                            let v = (b[2] - b'0', b[3] - b'0');
                            changed |= st.front_end != Some(v);
                            st.front_end = Some(v);
                        } else if let Some(m) = re_xs.find(&msg) {
                            let v = Some(m.as_str().as_bytes()[2] - b'0');
                            changed |= st.tx_sound != v;
                            st.tx_sound = v;
                        } else if let Some(c) = re_level.captures(&msg) {
                            let v: Option<u16> = c[2].parse().ok();
                            let now = (st.mic_gain, st.line_level, st.comp, st.comp_on);
                            match &c[1] {
                                "MG" => st.mic_gain = v,
                                "XL" => st.line_level = v,
                                what => {
                                    st.comp = v;
                                    st.comp_on = Some(if what == "XP" { &c[3] == "1" } else { v > Some(0) });
                                }
                            }
                            changed |= now != (st.mic_gain, st.line_level, st.comp, st.comp_on);
                        } else if let Some(m) = re_pc.find(&msg) {
                            let v = crate::power::parse(m.as_str().trim_end_matches(';'));
                            changed |= st.power != v;
                            st.power = v;
                        } else if let Some(m) = re_vx.find(&msg) {
                            let v = m.as_str().as_bytes()[2] == b'1';
                            changed |= st.vox != Some(v);
                            st.vox = Some(v);
                        } else if let Some(m) = re_nb.find(&msg) {
                            let v = m.as_str().as_bytes()[2] == b'1';
                            changed |= st.nb != Some(v);
                            st.nb = Some(v);
                        } else if let Some(c) = re_ds.captures(&msg) {
                            // Extra icon byte (K31): bit 2 = NR, bit 1 = NTCH, bit 0 = manual
                            // notch. Bit 7 is always set; without it the byte is not valid.
                            if let Some(ch) = c[3].chars().next() {
                                let f = ch as u32;
                                if f & 0x80 != 0 {
                                    let nr = f & 0x04 != 0;
                                    let ntch = f & 0x03 != 0;
                                    changed |= st.nr != Some(nr) || st.ntch != Some(ntch);
                                    st.nr = Some(nr);
                                    st.ntch = Some(ntch);
                                }
                            }
                        } else if let Some(c) = re_ic.captures(&msg) {
                            // Byte a (first flag byte), bit 6 = BSET
                            if let Some(ch) = c[1].chars().next() {
                                let v = (ch as u32) & 0x40 != 0;
                                changed |= st.bset != Some(v);
                                st.bset = Some(v);
                            }
                            // Byte c (third flag byte), bit 6 = full QSK, bit 5 = dual
                            // passband CW or APF in use
                            if let Some(ch) = c[1].chars().nth(2) {
                                let v = (ch as u32) & 0x40 != 0;
                                changed |= st.full_qsk != Some(v);
                                st.full_qsk = Some(v);
                                let d = (ch as u32) & 0x20 != 0;
                                changed |= st.dual_pb != Some(d);
                                st.dual_pb = Some(d);
                            }
                        } else if let Some(c) = re_ky.captures(&msg) {
                            // KY0; = room in the CW text buffer, KY1; = full
                            st.ky_full = &c[1] == "1";
                            st.ky_replies = st.ky_replies.wrapping_add(1);
                        } else if let Some(c) = re_ks.captures(&msg) {
                            if let Ok(v) = c[1].parse::<u32>() {
                                changed |= st.keyer_wpm != Some(v);
                                st.keyer_wpm = Some(v);
                            }
                        } else if let Some(c) = re_cwp.captures(&msg) {
                            if let Ok(v) = c[1].parse::<u32>() {
                                changed |= st.cw_pitch_hz != Some(v * 10);
                                st.cw_pitch_hz = Some(v * 10);
                            }
                        } else if let Some(c) = re_is.captures(&msg) {
                            // In BSET the radio answers for VFO B
                            if let Ok(v) = c[1].parse::<u32>() {
                                let slot = if st.bset == Some(true) {
                                    &mut st.center_b_hz
                                } else {
                                    &mut st.center_hz
                                };
                                changed |= *slot != Some(v);
                                *slot = Some(v);
                            }
                        } else if let Some(c) = re_bw_b.captures(&msg) {
                            if let Ok(v) = c[1].parse::<u32>() {
                                changed |= st.bw_b_hz != Some(v * 10);
                                st.bw_b_hz = Some(v * 10);
                            }
                        } else if let Some(m) = re_bw.find(&msg) {
                            if let Ok(v) = m.as_str()[2..6].parse::<u32>() {
                                let slot = if st.bset == Some(true) {
                                    &mut st.bw_b_hz
                                } else {
                                    &mut st.bw_hz
                                };
                                changed |= *slot != Some(v * 10);
                                *slot = Some(v * 10);
                            }
                        } else if let Some(tb_pos) = msg.find("TB") {
                            // Strictly ignore TB responses unless CW Decode button is toggled ON
                            if cw_decode_active.load(Ordering::Relaxed) {
                                // K3 TB response format: TBtrnn<text>; (5-byte header + ';' terminator)
                                let tb_slice = &msg[tb_pos..];
                                if tb_slice.len() > 6 && tb_slice.ends_with(';') {
                                    let decoded = &tb_slice[5..tb_slice.len() - 1];
                                    if !decoded.is_empty() {
                                        st.add_cw_text(decoded);
                                    }
                                }
                            }
                        }
                        if changed {
                            active_until = Instant::now() + ACTIVE_HOLD;
                        }
                    }
                }
            }

            let meters_active = meter_poll_active.load(Ordering::Relaxed);
            // RF power, with tenths where the radio has them (a Yaesu link drops the K22 / K20)
            let power_ask = crate::power::ask(crate::config::Radio::KX3);
            let p3 = p3_active.load(Ordering::Relaxed);
            let lcd = lcd_active.load(Ordering::Relaxed);
            // The LCD poll already carries BW / IS / CW
            let passband = !lcd && passband_active.load(Ordering::Relaxed);
            let (is_tx, data_mode) = {
                let st = rig_state.lock().unwrap();
                (st.is_tx, matches!(st.mode_a, Some(6) | Some(9)))
            };
            // Fast while something is changing (our commands, rig-side changes) or transmitting.
            let active = is_tx || Instant::now() < active_until;
            // While the K3 settles after a band change, or just after a PTT change, send no
            // polls at all
            let ptt_held = Instant::now() < ptt_hold_until;
            // A Hamlib server still working through earlier commands: no new polls
            let link_busy = p.backlog() > 2;
            let quiet = Instant::now() < quiet_until || ptt_held || link_busy;
            if last_status_log.elapsed() >= Duration::from_secs(2) {
                last_status_log = Instant::now();
                cat_log("--", &format!(
                    "is_tx={} quiet={} active={} kx3={} meters={}",
                    is_tx,
                    quiet,
                    active,
                    kx3_active.load(Ordering::Relaxed),
                    meter_poll_active.load(Ordering::Relaxed)
                ));
            }
            // The PTT hold is over: one TQ; to confirm what the radio is doing
            if ptt_confirm && !ptt_held {
                ptt_confirm = false;
                cat_log("->", "TQ; (PTT confirm)");
                let _ = p.write_all(b"TQ;");
            }

            // 1. TX / meter poll.
            //    Meters shown: BG; (S-meter / power) at 45 ms, plus SW; while transmitting.
            //    Meters hidden: no meter queries at all, only the tiny TQ; TX query -- every
            //    250 ms while active, otherwise folded into the once-a-second idle burst below.
            if !port_was_open || !meters_active || (is_tx && !prev_tx) {
                tm0_sent = false;
            }
            port_was_open = true;
            // With 2 m fitted, read the VFOs once as a transmission starts: they are not polled
            // during it, and a band just changed at the radio may not have been seen yet. The
            // HF amplifier must not stay keyed on 2 m.
            if is_tx && !prev_tx {
                vfo_check_due = rig_state.lock().unwrap().has_2m;
            }
            if vfo_check_due && !quiet {
                vfo_check_due = false;
                if is_tx {
                    cat_log("->", "FT;FB;FA;");
                    let _ = p.write_all(b"FT;FB;FA;");
                }
            }
            prev_tx = is_tx;

            let kx3 = kx3_active.load(Ordering::Relaxed);
            let (step_tx, step_rx) = if data_mode {
                (METER_STEP_DATA, METER_STEP_RX_DATA)
            } else {
                (METER_STEP, METER_STEP_RX)
            };
            let tx_poll: Option<(Duration, &[u8])> = if meters_active {
                match (kx3, is_tx) {
                    (false, true) => Some((step_tx, b"BG;SW;" as &[u8])),
                    (false, false) => Some((step_rx, b"BG;" as &[u8])),
                    // KX3: BG carries no TX flag, so TQ goes with every meter read
                    (true, true) => Some((step_tx, b"TQ;PO;SW;" as &[u8])),
                    (true, false) => Some((step_rx, b"TQ;BG;" as &[u8])),
                }
            } else if active {
                Some((ACTIVE_TX_STEP, b"TQ;" as &[u8]))
            } else {
                None
            };
            if let Some((interval, cmd)) = tx_poll {
                if !quiet && last_fast_poll.elapsed() >= interval {
                    last_fast_poll = Instant::now();
                    // The power and SWR meters read BG;, which gives RF power only in the K3's
                    // SWR/RF meter mode (in CMP/ALC mode it gives ALC). Select SWR/RF (TM0;)
                    // ahead of the first read after the meters go on, the port opens, or TX
                    // starts. TM0; is a SET, so the rig sends no reply.
                    // (The KX3 has no TM; its meter reads come from PO / SW instead.)
                    let tm0: &[u8] = if meters_active && !tm0_sent && !kx3 {
                        tm0_sent = true;
                        b"TM0;"
                    } else {
                        b""
                    };
                    cat_log("->", &String::from_utf8_lossy(&[tm0, cmd].concat()));
                    if p.write_all(&[tm0, cmd].concat()).is_err() {
                        port = None;
                        let mut st = rig_state.lock().unwrap();
                        st.connected = false;
                        st.status_msg = format!("CAT Lost ({})", target.label());
                        continue;
                    }
                }
            }

            // 2. Dedicated Fast CW/Data Text Decode Poll (110ms) — strictly gated by CW Decode button
            if !quiet && last_cw_poll.elapsed() >= Duration::from_millis(110) {
                last_cw_poll = Instant::now();
                if cw_decode_active.load(Ordering::Relaxed) {
                    cat_log("->", "TB;");
                    if p.write_all(b"TB;").is_err() {
                        port = None;
                        let mut st = rig_state.lock().unwrap();
                        st.connected = false;
                        st.status_msg = format!("CAT Lost ({})", target.label());
                        continue;
                    }
                }
            }

            // 3. Rig state poll.
            //    Active: 250 ms rotation incl. P3 #REF / #SCL (for slider and band changes).
            //    Idle:   one burst per second -- VFO A/B, band, mode (+ TX when meters are off),
            //            alternating VFO B band/mode with split/sub status. No #REF / #SCL.
            // Not while transmitting: nothing here changes then, and the radio has enough to do
            let state_step = if active { ACTIVE_STATE_STEP } else { IDLE_STATE_STEP };
            if !quiet && !is_tx && last_slow_poll.elapsed() >= state_step {
                last_slow_poll = Instant::now();
                let state_cmd: Vec<u8> = if active {
                    slow_step = (slow_step + 1) % 6;
                    match slow_step {
                        0 | 3 => b"FA;FB;".to_vec(),
                        // P3 reference / scale and / or the K3 LCD's front-panel status
                        1 | 2 => {
                            let mut c = Vec::new();
                            if p3 {
                                c.extend_from_slice(if slow_step == 1 { b"#REF;" as &[u8] } else { b"#SCL;" });
                            }
                            if lcd {
                                c.extend_from_slice(if slow_step == 1 { b"AN;PA;RA;VX;" as &[u8] } else { b"GT;BW;IS;CW;NB;IC;" });
                            } else if slow_step == 1 && !target.is_yaesu() {
                                c.extend_from_slice(b"PA;RA;"); // the PRE and ATT buttons
                            }
                            if slow_step == 2 {
                                if passband {
                                    c.extend_from_slice(PASSBAND_QUERY.as_bytes());
                                }
                                c.extend_from_slice(b"SB;");
                            }
                            if slow_step == 1 && target.is_yaesu() {
                                c.extend_from_slice(b"FE;");
                            }
                            c
                        }
                        4 if target.is_yaesu() => b"BN;BN$;FT;LK;LK$;KS;FE;PC;XS;TL;".to_vec(),
                        4 => [b"BN;BN$;FT;LK;LK$;KS;MG;CP;" as &[u8], power_ask.as_bytes()].concat(),
                        _ => b"MD;MD$;FR;".to_vec(),
                    }
                } else {
                    idle_step = (idle_step + 1) % 2;
                    let mut c = b"FA;FB;BN;MD;LK;LK$;KS;".to_vec();
                    if !meters_active {
                        c.extend_from_slice(b"TQ;");
                    }
                    c.extend_from_slice(if idle_step == 0 { b"BN$;MD$;" as &[u8] } else { b"FT;FR;SB;" });
                    if idle_step == 1 {
                        c.extend_from_slice(if target.is_yaesu() { b"TL;" as &[u8] } else { b"MG;CP;" });
                        c.extend_from_slice(power_ask.as_bytes());
                    }
                    if target.is_yaesu() {
                        c.extend_from_slice(b"FE;XS;");
                    }
                    if lcd {
                        c.extend_from_slice(if idle_step == 0 { b"AN;PA;RA;VX;" as &[u8] } else { b"GT;BW;IS;CW;NB;IC;" });
                    } else if passband && idle_step == 1 {
                        c.extend_from_slice(PASSBAND_QUERY.as_bytes());
                    }
                    if !lcd && !target.is_yaesu() && idle_step == 0 {
                        c.extend_from_slice(b"PA;RA;"); // the PRE and ATT buttons
                    }
                    c
                };
                cat_log("->", &String::from_utf8_lossy(&state_cmd));
                if p.write_all(&state_cmd).is_err() {
                    port = None;
                    let mut st = rig_state.lock().unwrap();
                    st.connected = false;
                    st.status_msg = format!("CAT Lost ({})", target.label());
                }
            }
        }

        if port.is_none() {
            port_was_open = false;
        }

        // (a command ends the wait: PTT must not lose time here)
        let since = Instant::now();
        early = rx.recv_timeout(Duration::from_millis(8)).ok();
        if early.is_none() {
            thread::sleep(Duration::from_millis(8).saturating_sub(since.elapsed()));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;

    #[test]
    fn split_across_bands() {
        let mut st = RigState { frequency: 7_105_000, frequency_b: 10_120_000, ..Default::default() };
        assert!(st.split_bands().is_none() && st.hold_tune("SWH16;").is_none()); // no SPLIT
        st.tx_vfo_b = true;
        assert_eq!(st.split_bands().unwrap(), "SPLIT is on with VFO B (transmit) on 30 M and VFO A on 40 M");
        assert_eq!(st.hold_tune("SWH16;").unwrap(), "");
        assert_eq!(st.hold_tune("PC010;SWH16;").unwrap(), "PC010;");
        assert!(st.hold_tune("RX;FA;").is_none());
        st.is_tx = true; // it ends TUNE then
        assert!(st.hold_tune("SWH16;").is_none());
        st.is_tx = false;
        st.frequency_b = 7_200_000;
        assert!(st.split_bands().is_none() && st.hold_tune("SWH16;").is_none());
    }

    #[test]
    fn vfo_reply_above_100_mhz() {
        assert_eq!(parse_vfo_hz("FA00014074000;"), Some(14_074_000));
        assert_eq!(parse_vfo_hz("FA00001840000;"), Some(1_840_000));
        assert_eq!(parse_vfo_hz("FB00144200000;"), Some(144_200_000));
        assert_eq!(parse_vfo_hz("FA00432100000;"), Some(432_100_000));
        assert_eq!(parse_vfo_hz("FA;"), None);
    }

    /// HF commands must stay exactly as they were ("FA000" and 8 digits)
    #[test]
    fn vfo_commands_are_11_digits() {
        for hz in [136_000_i64, 1_840_000, 14_074_000, 54_000_000] {
            assert_eq!(format!("FA{:011};", hz), format!("FA000{:08};", hz));
        }
        assert_eq!(format!("FA{:011};", 144_200_000_i64), "FA00144200000;");
    }

    #[test]
    fn transverter_band_is_told_by_frequency() {
        assert_eq!(band_from_report(16, 144_200_000), BAND_2M);
        assert_eq!(band_from_report(24, 146_520_000), BAND_2M);
        assert_eq!(band_from_report(16, 14_074_000), 16); // frequency not read yet
        assert_eq!(band_from_report(5, 144_200_000), 5); // just left 2 m
        assert_eq!(band_from_report(16, 222_100_000), 16);
        assert_eq!(band_name_of(Some(BAND_2M)), Some("2 M"));
        assert_eq!(band_id_of("2 M"), Some(BAND_2M));
    }

    #[test]
    fn vhf_only_when_ticked() {
        let mut st = RigState::default();
        assert!(st.can_tune(14_074_000) && st.can_tune(60_000_000));
        assert!(!st.can_tune(144_174_000) && !st.can_tune(60_000_001));
        st.has_2m = true;
        assert!(st.can_tune(144_174_000) && !st.can_tune(432_174_000));
        assert_eq!(st.vhf_start_hz(BAND_2M), 144_200_000);
        st.last_2m = Some(146_520_000);
        assert_eq!(st.vhf_start_hz(BAND_2M), 146_520_000);
    }

    /// A stand-in rigctld that answers the way Hamlib 4.7.2 does
    #[test]
    fn hamlib_link_unwraps_rigctld_replies() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let mut w = sock.try_clone().unwrap();
            let mut got = Vec::new();
            for line in std::io::BufReader::new(sock).split(b'\n') {
                let line = line.unwrap();
                let reply: Vec<u8> = match &line[..] {
                    b"+w FA;" => b"send_cmd: FA;\nReply: FA00014074000;\r\x00RPRT 0\n".to_vec(),
                    b"+w IC;" => b"send_cmd: IC;\nReply: \\0x49\\0x43\\0xC0\\0xC1\\0x80\\0x81\\0x82\\0x3B\\0x0D 9\nRPRT 0\n".to_vec(),
                    b"+T 1" => b"set_ptt: 1\nRPRT 0\n".to_vec(),
                    // a SET: the radio sends nothing back
                    b"+w SWT11;" => b"send_cmd: SWT11;\nReply: RPRT 0\n".to_vec(),
                    b"+w IS 9999;" => b"send_cmd: IS 9999;\nRPRT 0\n".to_vec(),
                    _ => b"RPRT -1\n".to_vec(),
                };
                got.push(String::from_utf8_lossy(&line).to_string());
                w.write_all(&reply).unwrap();
                if got.len() == 5 {
                    break;
                }
            }
            got
        });

        let mut link = HamlibLink::connect("127.0.0.1", port).unwrap();
        link.write_all(b"FA;IC;SWT11;IS 9999;").unwrap();
        link.write_all(b"TX;").unwrap();
        let mut out = Vec::new();
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(3) {
            let mut buf = [0u8; 256];
            if let Ok(n) = link.read(&mut buf) {
                out.extend_from_slice(&buf[..n]);
            }
            if link.backlog() == 0 && out.len() >= 22 {
                break;
            }
        }
        let sent = server.join().unwrap();
        // TX jumps ahead of what had not been sent yet (3 in flight before it)
        assert_eq!(sent, ["+w FA;", "+w IC;", "+w SWT11;", "+T 1", "+w IS 9999;"]);
        assert_eq!(
            out,
            b"FA00014074000;IC\xC0\xC1\x80\x81\x82;".to_vec()
        );
        assert_eq!(link.backlog(), 0);
    }
}
