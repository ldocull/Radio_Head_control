//! WR9R station accessories, each with its own checkbox in Setup and its own window:
//!   * WR9R remote antenna selector (TCP control channel, port 3628)
//!   * Elecraft KAT500 tuner remote (TCP)
//!
//! Ported from the standalone StationControl app. Each has its own network thread, started the
//! first time its window is opened (or the band table needs it). It lets its link go on a rig
//! that does not have the device, and stops when the main app exits.
//! One band table serves both, as an antenna goes with a KAT500 port and mode.

use eframe::egui;
use crate::{config::AppConfig, widgets::Dim};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    io::{BufRead, BufReader, Write},
    net::{TcpStream, ToSocketAddrs},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

// =====================================================================
// CONFIGURATION & CONSTANTS
// =====================================================================
// Same file name / format as the standalone StationControl app, so existing IPs carry over.
pub const CONFIG_FILE: &str = "station_config.json";

const DEFAULT_SWITCH_IP: &str = "192.168.1.201";
/// Switch outputs 1-5, by the names the switch's web pages use (ONE = output 1).
const ANTENNA_ENDPOINTS: [&str; 5] = ["ONE", "TWO", "THREE", "FOUR", "FIVE"];
/// WR9R Antenna Switch V2 control channel (firmware 2.1 and later), KAT500-style lines.
const SWITCH_PORT: u16 = 3628;
/// With nothing heard from the switch this long, ping it.
const SWITCH_PING_SEC: u64 = 5;
/// With nothing heard from the switch this long (pings unanswered), drop the link and reconnect.
const SWITCH_DEAD_SEC: u64 = 12;

const DEFAULT_KAT500_IP: &str = "192.168.1.67";
/// Elecraft's KAT500 remote server. KAT500 Server (github.com/ldocull/KAT500_Server)
/// uses 4628; give it as "host:4628" in the KAT500 address.
const KAT500_PORT: u16 = 4627;
const KAT500_USER: &str = "admin";
const KAT500_PASS: &str = "admin";

const TUNE_FAILSAFE_SEC: u64 = 6;
/// How often a link that is not used looks whether it is now
const UNUSED_SLEEP: Duration = Duration::from_millis(100);
const SWITCH_UNUSED: &str = "The rig in use has no antenna switch (Setup)";
const KAT_UNUSED: &str = "The rig in use has no KAT500 (Setup)";
/// Width of the two windows, and with the band table in one
const WINDOW_W: f32 = 640.0;
const TABLE_W: f32 = 720.0;
/// VFO A must sit still this long before its frequency is sent to the KAT500.
const FREQ_SETTLE: Duration = Duration::from_millis(400);
/// After a band change, the KAT500 antenna and mode are sent again this much later.
const KAT_REASSERT: Duration = Duration::from_millis(1500);
/// KAT500 traffic log, written next to station_config.json while logging is on.
const KAT_LOG_FILE: &str = "kat500_log.txt";

/// KAT500 antenna ports: (name the KAT500 uses, number shown here)
const KAT_PORTS: [(&str, u8); 3] = [("One", 1), ("Two", 2), ("Three", 3)];
/// KAT500 tuner modes: (name the KAT500 uses, label shown here)
const KAT_MODES: [(&str, &str); 3] = [("Auto", "AUTO"), ("Manual", "MAN"), ("Bypass", "BYPASS")];

// =====================================================================
// FROM ANOTHER PC
// =====================================================================

/// What a remote may ask of the station at the base. It only asks: the base carries it out
/// when the radio is receiving and a band change has settled, and shows what came of it.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ask {
    /// Switch output, 0-4
    Antenna(u8),
    /// KAT500 port (index in KAT_PORTS)
    KatAnt(u8),
    /// KAT500 mode (index in KAT_MODES)
    KatMode(u8),
}

impl Ask {
    fn is_real(self) -> bool {
        match self {
            Ask::Antenna(n) => (n as usize) < ANTENNA_ENDPOINTS.len(),
            Ask::KatAnt(n) => (n as usize) < KAT_PORTS.len(),
            Ask::KatMode(n) => (n as usize) < KAT_MODES.len(),
        }
    }

    fn same_thing(self, other: Ask) -> bool {
        std::mem::discriminant(&self) == std::mem::discriminant(&other)
    }
}

/// What the window shows of the station: at a remote it comes from the base.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
pub struct StationView {
    switch_title: String,
    /// Button names, outputs 1-5
    labels: Vec<String>,
    active: Option<u8>,
    switch_status: String,
    kat_title: String,
    vswr: String,
    vswr_num: Option<f64>,
    mode: String,
    antenna: String,
    is_tuning: bool,
    kat_status: String,
    kat_khz: Option<i64>,
    kat_fault: Option<String>,
    /// What has become of the remote's requests
    note: String,
    /// How the band is followed
    follow: String,
}

/// The radio as the base sees it, for deciding when a request may be carried out
#[derive(Clone, Copy, Default)]
pub struct RigNow {
    pub connected: bool,
    pub tx: bool,
    pub band: Option<u8>,
}

/// After a band change the K3's band lines (or the band table) set the switch and KAT500: a
/// request waits for that, or it would be undone.
const BAND_SETTLES: Duration = Duration::from_millis(2000);
/// The radio is asked whether it transmits when a request comes (with the meters hidden it may
/// not have been read for a while): the answer has this long to arrive.
const LOOK: Duration = Duration::from_millis(400);
/// A request held back longer than this is dropped: nobody expects it any more.
const ASK_LASTS: Duration = Duration::from_secs(30);
/// The switch and KAT500 report a change well within this.
const CONFIRMS: Duration = Duration::from_secs(3);
const NOTE_LASTS: Duration = Duration::from_secs(10);

/// The base's dealings with the remote's requests
#[derive(Default)]
struct Served {
    held: Vec<(Ask, Instant)>,
    /// Sent, and not yet seen in what the switch or KAT500 reports
    sent: Vec<(Ask, Instant)>,
    band: Option<u8>,
    band_at: Option<Instant>,
    note: Option<(String, Instant)>,
}

/// The remote's end
#[derive(Default)]
struct Far {
    view: Option<StationView>,
    connected: bool,
    may_tx: bool,
    asks: Vec<Ask>,
    /// TUNE (true) or stop (false) was clicked
    tune: Option<bool>,
}

/// The KAT500's TUNE, for the base's transmit watchdog
#[derive(Clone)]
pub struct Tuner(Arc<Mutex<SharedState>>);

impl Default for Tuner {
    fn default() -> Self {
        Tuner(Arc::new(Mutex::new(SharedState::new(&StationConfig::default()))))
    }
}

impl Tuner {
    pub fn tune(&self, on: bool) {
        let mut st = self.0.lock().unwrap();
        st.kat_tx_queue.retain(|c| !c.starts_with("tuner::button::Tune::"));
        st.kat_tx_queue.push(format!("tuner::button::Tune::{}", on as u8));
        if on {
            st.is_tuning = true;
            st.tune_started_at = Some(Instant::now());
        }
    }

    pub fn is_tuning(&self) -> bool {
        self.0.lock().unwrap().is_tuning
    }

    pub fn is_connected(&self) -> bool {
        self.0.lock().unwrap().kat_connected
    }

    #[cfg(test)]
    pub fn pretend(&self, connected: bool, tuning: bool) -> Vec<String> {
        let mut st = self.0.lock().unwrap();
        st.kat_connected = connected;
        st.is_tuning = tuning;
        std::mem::take(&mut st.kat_tx_queue)
    }
}

/// What one WR9R switch output is used for when following the band (IP connected only).
#[derive(Serialize, Deserialize, Clone)]
struct SwitchPlan {
    /// Bands (comms::band_list ids) that select this switch output.
    #[serde(default)]
    bands: Vec<u8>,
    /// KAT500 antenna port (1-3) to use with this output.
    #[serde(default = "default_kat_ant")]
    kat_ant: u8,
    /// KAT500 mode to use with this output ("Auto", "Manual" or "Bypass").
    #[serde(default = "default_kat_mode")]
    kat_mode: String,
}

fn default_kat_ant() -> u8 {
    1
}

fn default_kat_mode() -> String {
    "Auto".to_string()
}

impl Default for SwitchPlan {
    fn default() -> Self {
        Self {
            bands: Vec::new(),
            kat_ant: default_kat_ant(),
            kat_mode: default_kat_mode(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
struct StationConfig {
    switch_ip: String,
    kat500_ip: String,
    /// KAT500 server TCP port: 4627 Elecraft's KAT500 remote server, 4628 KAT500 Server.
    #[serde(default = "default_kat_port")]
    kat500_port: u16,
    // Not used here (the theme follows the main app) but kept so the standalone
    // StationControl app can still read the file.
    #[serde(default = "default_theme")]
    theme: String,
    /// True: the switch and KAT500 are wired to the K3 and follow its band on their own.
    /// False: they are reached over IP only, so this app sets them on every band change.
    #[serde(default = "default_true")]
    direct_connect: bool,
    /// One entry per WR9R switch output (ANTENNA_ENDPOINTS order).
    #[serde(default)]
    band_plan: Vec<SwitchPlan>,
    /// Not used here since the two have their own windows (AppConfig has that), but kept for
    /// the standalone app
    #[serde(default)]
    stay_on_top: bool,
}

fn default_theme() -> String {
    "dark".to_string()
}

fn default_kat_port() -> u16 {
    KAT500_PORT
}

fn default_true() -> bool {
    true
}

impl Default for StationConfig {
    fn default() -> Self {
        Self {
            switch_ip: DEFAULT_SWITCH_IP.to_string(),
            kat500_ip: DEFAULT_KAT500_IP.to_string(),
            kat500_port: KAT500_PORT,
            theme: default_theme(),
            direct_connect: true,
            band_plan: vec![SwitchPlan::default(); ANTENNA_ENDPOINTS.len()],
            stay_on_top: false,
        }
    }
}

impl StationConfig {
    fn load() -> Self {
        if let Ok(content) = fs::read_to_string(crate::platform::config_read_path(CONFIG_FILE)) {
            if let Ok(mut cfg) = serde_json::from_str::<StationConfig>(&content) {
                cfg.switch_ip = cfg.switch_ip.trim().to_string();
                cfg.kat500_ip = cfg.kat500_ip.trim().to_string();
                // An address typed as "ip:port": move the port to its own setting
                if let Some((h, p)) = cfg.kat500_ip.clone().rsplit_once(':') {
                    if let Ok(port) = p.parse::<u16>() {
                        cfg.kat500_ip = h.to_string();
                        cfg.kat500_port = port;
                    }
                }
                if cfg.kat500_port == 0 {
                    cfg.kat500_port = KAT500_PORT;
                }
                if cfg.theme != "dark" && cfg.theme != "light" {
                    cfg.theme = default_theme();
                }
                cfg.band_plan
                    .resize(ANTENNA_ENDPOINTS.len(), SwitchPlan::default());
                for plan in &mut cfg.band_plan {
                    if !KAT_PORTS.iter().any(|&(_, n)| n == plan.kat_ant) {
                        plan.kat_ant = default_kat_ant();
                    }
                    if !KAT_MODES.iter().any(|&(m, _)| m == plan.kat_mode) {
                        plan.kat_mode = default_kat_mode();
                    }
                }
                return cfg;
            }
        }
        Self::default()
    }

    fn save(&self) {
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = fs::write(crate::platform::config_write_path(CONFIG_FILE), json);
        }
    }
}

// =====================================================================
// SHARED THREAD STATE
// =====================================================================
struct SharedState {
    /// The rig in use has it (Setup). Otherwise its link is let go and nothing is sent to it.
    switch_used: bool,
    kat_used: bool,

    // Switch state
    switch_ip: String,
    button_labels: HashMap<String, String>,
    active_endpoint: Option<String>,
    switch_status: String,
    /// Commands waiting to go to the switch.
    switch_tx_queue: Vec<String>,
    /// Set when the switch address changes: the link is dropped and made again.
    switch_reconnect_flag: bool,
    switch_connected: bool,
    /// Switch name and firmware, from its greeting.
    switch_name: Option<String>,
    switch_fw: Option<String>,
    /// What made the switch's last change (Panel, Web, K3, Yaesu, Tcp).
    switch_source: String,
    /// Last server::error from the switch, cleared by the next antenna report.
    switch_error: Option<String>,

    // KAT500 state
    kat500_ip: String,
    kat500_port: u16,
    kat_reconnect_flag: bool,
    kat_tx_queue: Vec<String>,
    /// Commands held back until a time (antenna / mode sent again after a band change)
    kat_delayed: Vec<(Instant, String)>,
    vswr: String,
    vswr_num: Option<f64>,
    mode: String,
    antenna: String,
    is_tuning: bool,
    tune_started_at: Option<Instant>,
    kat_conn_status: String,
    kat_connected: bool,
    /// Last VFO A frequency (kHz) sent to the KAT500; cleared on each new connection
    /// so it is sent again.
    kat_freq_khz: Option<i64>,
    /// Last band sent to the KAT500 ("40m"); cleared on each new connection.
    kat_band: Option<String>,
    /// True once the server has sent a server::link line, so it is KAT500 Server
    /// rather than Elecraft's remote server.
    kat_custom_server: bool,
    /// Fault reported by KAT500 Server (None when clear or not reported).
    kat_fault: Option<String>,
    /// Some while "Log KAT500 traffic" is on: when logging started (log times count from it).
    kat_log_start: Option<Instant>,
}

const SWITCH_ADDR_HELP: &str = "WR9R antenna switch IP address or host name\n\
    (e.g. 192.168.1.201 or wr9r-switch-bbcc.local). Controlled over its TCP channel,\n\
    port 3628 (switch firmware 2.1 or later); give \"host:port\" for another port.\n\
    Click Save to connect.";

const KAT_ADDR_HELP: &str = "KAT500 server IP address and TCP port.\n\
    Port 4627 (the default): Elecraft's KAT500 remote server.\n\
    Port 4628: KAT500 Server, which also recalls the KAT500's memory for the band and\n\
    frequency without RF (github.com/ldocull/KAT500_Server).\n\
    Click Save to connect.";

/// KAT500 address as "host:port". A port typed in the address wins over `port`.
fn kat_addr(addr: &str, port: u16) -> String {
    let a = addr.trim();
    match a.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && p.parse::<u16>().is_ok() => a.to_string(),
        _ => format!("{}:{}", a, port),
    }
}

/// K3 band as the KAT500 names it: "40 M" -> "40m". None for transverter bands.
fn kat_band_name(band: Option<u8>) -> Option<String> {
    let band = band.filter(|&b| !crate::comms::is_vhf(Some(b)));
    crate::comms::band_name_of(band).map(|n| n.replace(' ', "").to_lowercase())
}

/// Append one KAT500 line to the traffic log, if logging is on.
/// `dir` is "->" for sent, "<-" for received, "--" for link events.
fn kat_log(state: &Arc<Mutex<SharedState>>, dir: &str, line: &str) {
    let Some(start) = state.lock().ok().and_then(|st| st.kat_log_start) else {
        return;
    };
    let t = start.elapsed().as_secs_f64();
    if let Ok(mut f) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(crate::platform::config_write_path(KAT_LOG_FILE))
    {
        let _ = writeln!(f, "{:9.3} {} {}", t, dir, line);
    }
}

impl SharedState {
    fn new(cfg: &StationConfig) -> Self {
        let mut button_labels = HashMap::new();
        for (i, ep) in ANTENNA_ENDPOINTS.iter().enumerate() {
            button_labels.insert(ep.to_string(), format!("ANT {} ({})", i + 1, ep));
        }

        Self {
            switch_used: true,
            kat_used: true,
            switch_ip: cfg.switch_ip.clone(),
            button_labels,
            active_endpoint: None,
            switch_status: "Switch Status: Connecting...".to_string(),
            switch_tx_queue: Vec::new(),
            switch_reconnect_flag: false,
            switch_connected: false,
            switch_name: None,
            switch_fw: None,
            switch_source: String::new(),
            switch_error: None,

            kat500_ip: cfg.kat500_ip.clone(),
            kat500_port: cfg.kat500_port,
            kat_reconnect_flag: false,
            kat_tx_queue: Vec::new(),
            kat_delayed: Vec::new(),
            vswr: "--".to_string(),
            vswr_num: None,
            mode: "--".to_string(),
            antenna: "--".to_string(),
            is_tuning: false,
            tune_started_at: None,
            kat_conn_status: "KAT500 Link: Connecting...".to_string(),
            kat_connected: false,
            kat_freq_khz: None,
            kat_band: None,
            kat_fault: None,
            kat_custom_server: false,
            kat_log_start: None,
        }
    }

    /// Switch address as "host:port" for the TCP control channel.
    fn switch_addr(&self) -> String {
        switch_addr(&self.switch_ip)
    }

    /// Rebuild the switch status line from the current state.
    fn update_switch_status(&mut self) {
        if !self.switch_connected {
            return;
        }
        let src = match self.switch_source.as_str() {
            "" | "None" => String::new(),
            s => format!(", set by {}", s),
        };
        self.switch_status = match &self.active_endpoint {
            Some(ep) => {
                let name = self.button_labels.get(ep).cloned().unwrap_or(ep.clone());
                format!("Active Antenna: {} ({}){}", name, ep, src)
            }
            None => format!("Switch Status: Online, all outputs off{}", src),
        };
        if let Some(e) = &self.switch_error {
            self.switch_status.push_str(&format!("  [switch: {}]", e));
        }
    }

    /// Act on one line from the switch (group::kind::name::value).
    fn handle_switch_line(&mut self, line: &str) {
        let parts: Vec<&str> = line.trim().splitn(4, "::").collect();
        if parts.len() < 3 {
            return;
        }
        let group = parts[0].to_ascii_lowercase();
        let kind = parts[1].to_ascii_lowercase();
        let name = parts[2].to_ascii_lowercase();
        let value = parts.get(3).copied().unwrap_or("").trim();
        match (group.as_str(), kind.as_str(), name.as_str()) {
            ("switch", _, "antenna") => {
                self.switch_error = None;
                self.active_endpoint = switch_output(value)
                    .and_then(|n| ANTENNA_ENDPOINTS.get(n - 1))
                    .map(|ep| ep.to_string());
            }
            ("switch", _, "antennaname") => {
                if let Some(ep) = self.active_endpoint.clone() {
                    if !value.is_empty() {
                        self.button_labels.insert(ep, value.to_string());
                    }
                }
            }
            ("switch", _, "source") => self.switch_source = value.to_string(),
            ("config", "name", n) => {
                if let Some(i) = n.parse::<usize>().ok().filter(|i| (1..=5).contains(i)) {
                    let ep = ANTENNA_ENDPOINTS[i - 1];
                    let label = if value.is_empty() {
                        format!("ANT {} ({})", i, ep)
                    } else {
                        value.to_string()
                    };
                    self.button_labels.insert(ep.to_string(), label);
                }
            }
            ("config", "device", "name") => {
                if !value.is_empty() {
                    self.switch_name = Some(value.to_string());
                }
            }
            ("server", "hello", _) => {
                // server::hello::<model>::<firmware>::<switch name>
                let mut it = value.splitn(2, "::");
                self.switch_fw = it.next().map(|s| s.to_string()).filter(|s| !s.is_empty());
                self.switch_name = it.next().map(|s| s.to_string()).filter(|s| !s.is_empty());
            }
            ("server", "link", "accesspoint") => {
                self.switch_error = Some("in Wi-Fi setup mode".to_string());
            }
            ("server", "link", _) => {}
            ("server", "error", _) => {
                let what = parts[2];
                self.switch_error = Some(if value.is_empty() {
                    what.to_string()
                } else {
                    format!("{}: {}", what, value)
                });
            }
            _ => {}
        }
        self.update_switch_status();
    }
}

/// Switch address as "host:port". Accepts "host", "host:port", or an old
/// "http://host/" from the HTTP days (port 80 there means the web pages, so 3628 is used).
fn switch_addr(addr: &str) -> String {
    let mut a = addr.trim();
    for p in ["http://", "https://"] {
        if a.len() >= p.len() && a[..p.len()].eq_ignore_ascii_case(p) {
            a = &a[p.len()..];
        }
    }
    let a = a.split('/').next().unwrap_or("").trim();
    match a.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() => match p.parse::<u16>() {
            Ok(port) if port != 80 && port != 0 => format!("{}:{}", h, port),
            _ => format!("{}:{}", h, SWITCH_PORT),
        },
        _ => format!("{}:{}", a, SWITCH_PORT),
    }
}

/// Switch output number from an Antenna value: "1"-"5" or "One"-"Five". 0 / None -> None.
fn switch_output(value: &str) -> Option<usize> {
    let v = value.trim();
    if let Ok(n) = v.parse::<usize>() {
        return (1..=ANTENNA_ENDPOINTS.len()).contains(&n).then_some(n);
    }
    ANTENNA_ENDPOINTS
        .iter()
        .position(|ep| ep.eq_ignore_ascii_case(v))
        .map(|i| i + 1)
}

// =====================================================================
// FORMATTING HELPERS
// =====================================================================
fn parse_and_format_swr(raw_val: &str) -> (String, Option<f64>) {
    match raw_val.trim().parse::<f64>() {
        Ok(num) => {
            if num == 0.0 {
                ("0.00 (Idle)".to_string(), Some(0.0))
            } else if num >= 100.0 {
                let val = num / 100.0;
                (format!("{:.2}", val), Some(val))
            } else if num >= 10.0 {
                let val = num / 10.0;
                (format!("{:.2}", val), Some(val))
            } else {
                (format!("{:.2}", num), Some(num))
            }
        }
        Err(_) => (raw_val.to_string(), None),
    }
}

// =====================================================================
// BACKGROUND NETWORK WORKERS
// =====================================================================

/// Mark the switch link down and say why.
fn switch_offline(state: &Arc<Mutex<SharedState>>, why: String) {
    let mut st = state.lock().unwrap();
    st.switch_connected = false;
    st.active_endpoint = None;
    st.switch_status = why;
}

/// WR9R switch TCP control channel (port 3628, firmware 2.1 and later). The switch
/// sends its state on connect and again whenever it changes, so there is no polling;
/// a ping keeps an idle link checked.
fn spawn_switch_worker(state: Arc<Mutex<SharedState>>, running: Arc<AtomicBool>) {
    thread::spawn(move || {
        while running.load(Ordering::SeqCst) {
            let addr_str = {
                let mut st = state.lock().unwrap();
                if !st.switch_used {
                    st.switch_tx_queue.clear();
                    drop(st);
                    thread::sleep(UNUSED_SLEEP);
                    continue;
                }
                st.switch_reconnect_flag = false;
                st.switch_addr()
            };

            let Some(addr) = addr_str.to_socket_addrs().ok().and_then(|mut i| i.next()) else {
                switch_offline(&state, format!("Switch Offline: invalid host ({})", addr_str));
                thread::sleep(Duration::from_secs(2));
                continue;
            };

            match TcpStream::connect_timeout(&addr, Duration::from_secs(3)) {
                Ok(mut stream) => 'session: {
                    let _ = stream.set_nodelay(true);
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                    {
                        let mut st = state.lock().unwrap();
                        st.switch_connected = true;
                        st.switch_error = None;
                        st.switch_status = format!("Switch Status: Connected ({})", addr_str);
                    }
                    // Button names and the switch name (the state itself comes on connect)
                    if stream.write_all(b"config::get\n").is_err() {
                        break 'session;
                    }

                    let Ok(read_stream) = stream.try_clone() else {
                        break 'session;
                    };
                    let mut reader = BufReader::new(read_stream);
                    let mut line = String::new();
                    let mut last_rx = Instant::now();
                    let mut last_ping = Instant::now();

                    while running.load(Ordering::SeqCst) {
                        let (reconnect, cmds) = {
                            let mut st = state.lock().unwrap();
                            let cmds: Vec<String> = st.switch_tx_queue.drain(..).collect();
                            (st.switch_reconnect_flag || !st.switch_used, cmds)
                        };
                        if reconnect {
                            break;
                        }
                        for cmd in cmds {
                            if stream.write_all(format!("{}\n", cmd).as_bytes()).is_err() {
                                break 'session;
                            }
                        }

                        if last_rx.elapsed() >= Duration::from_secs(SWITCH_PING_SEC)
                            && last_ping.elapsed() >= Duration::from_secs(SWITCH_PING_SEC)
                        {
                            if stream.write_all(b"server::ping\n").is_err() {
                                break 'session;
                            }
                            last_ping = Instant::now();
                        }
                        if last_rx.elapsed() >= Duration::from_secs(SWITCH_DEAD_SEC) {
                            switch_offline(
                                &state,
                                format!("Switch Offline: no answer from {}", addr_str),
                            );
                            break 'session;
                        }

                        // A read that times out keeps what it got in `line`; the rest of
                        // the line comes with the next read.
                        match reader.read_line(&mut line) {
                            Ok(0) => break, // closed by the switch
                            Ok(_) => {
                                if line.ends_with('\n') {
                                    last_rx = Instant::now();
                                    state.lock().unwrap().handle_switch_line(&line);
                                    line.clear();
                                }
                            }
                            Err(ref e)
                                if e.kind() == std::io::ErrorKind::WouldBlock
                                    || e.kind() == std::io::ErrorKind::TimedOut => {}
                            Err(_) => break,
                        }
                    }
                }
                Err(e) => {
                    switch_offline(&state, format!("Switch Offline ({}): {}", addr_str, e));
                    thread::sleep(Duration::from_secs(2));
                    continue;
                }
            }

            if !running.load(Ordering::SeqCst) {
                break;
            }
            let (reconnect, used) = {
                let st = state.lock().unwrap();
                (st.switch_reconnect_flag, st.switch_used)
            };
            if !used {
                switch_offline(&state, SWITCH_UNUSED.to_string());
            } else if !reconnect {
                // Keep the reason a dead link gave; otherwise say the switch closed it
                let mut st = state.lock().unwrap();
                if st.switch_connected {
                    st.switch_connected = false;
                    st.active_endpoint = None;
                    st.switch_status =
                        format!("Switch Offline: {} closed the link, reconnecting...", addr_str);
                }
                drop(st);
                thread::sleep(Duration::from_secs(2));
            } else {
                let addr = state.lock().unwrap().switch_addr();
                switch_offline(&state, format!("Switch Status: Connecting to {}...", addr));
            }
        }
    });
}

fn spawn_kat500_worker(state: Arc<Mutex<SharedState>>, running: Arc<AtomicBool>) {
    thread::spawn(move || {
        while running.load(Ordering::SeqCst) {
            let (host, port) = {
                let mut st = state.lock().unwrap();
                if !st.kat_used {
                    st.kat_tx_queue.clear();
                    st.kat_delayed.clear();
                    drop(st);
                    thread::sleep(UNUSED_SLEEP);
                    continue;
                }
                st.kat_reconnect_flag = false;
                (st.kat500_ip.clone(), st.kat500_port)
            };

            let addr_str = kat_addr(&host, port);
            let socket_addr = match addr_str.to_socket_addrs() {
                Ok(mut iter) => iter.next(),
                Err(_) => None,
            };

            let Some(addr) = socket_addr else {
                {
                    let mut st = state.lock().unwrap();
                    st.kat_conn_status = format!("KAT500 Link: Invalid host ({})", addr_str);
                }
                thread::sleep(Duration::from_secs(2));
                continue;
            };

            match TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
                Ok(mut stream) => 'session: {
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

                    {
                        let mut st = state.lock().unwrap();
                        st.kat_conn_status =
                            format!("WR9R V1.0 -- KAT500 Link: Connected ({})", addr_str);
                        st.kat_connected = true;
                        // A TUNE clicked while the link was down must not start by itself now
                        st.kat_tx_queue.retain(|c| c != "tuner::button::Tune::1");
                        st.kat_fault = None;
                        st.kat_custom_server = false;
                        // New session: send the VFO A frequency again
                        st.kat_freq_khz = None;
                        st.kat_band = None;
                    }
                    kat_log(&state, "--", &format!("connected to {}", addr_str));

                    let login_cmd = format!("server::login::{}::{}\n", KAT500_USER, KAT500_PASS);
                    if stream.write_all(login_cmd.as_bytes()).is_err() {
                        break 'session;
                    }

                    let read_stream = match stream.try_clone() {
                        Ok(s) => s,
                        Err(_) => break 'session,
                    };
                    let mut reader = BufReader::new(read_stream);
                    let mut line = String::new();

                    while running.load(Ordering::SeqCst) {
                        let (should_reconnect, cmds) = {
                            let mut st = state.lock().unwrap();
                            if !st.kat_used {
                                // (not left tuning with nobody to watch it)
                                if st.is_tuning {
                                    let _ = stream.write_all(b"tuner::button::Tune::0\n");
                                }
                                break;
                            }
                            if st.is_tuning {
                                if let Some(started) = st.tune_started_at {
                                    if started.elapsed() >= Duration::from_secs(TUNE_FAILSAFE_SEC) {
                                        st.is_tuning = false;
                                        st.tune_started_at = None;
                                    }
                                }
                            }
                            let now = Instant::now();
                            let (due, later): (Vec<_>, Vec<_>) =
                                st.kat_delayed.drain(..).partition(|(t, _)| *t <= now);
                            st.kat_delayed = later;
                            st.kat_tx_queue.extend(due.into_iter().map(|(_, c)| c));
                            let cmds: Vec<String> = st.kat_tx_queue.drain(..).collect();
                            (st.kat_reconnect_flag, cmds)
                        };

                        if should_reconnect {
                            break;
                        }

                        for cmd in cmds {
                            kat_log(&state, "->", &cmd);
                            let msg = format!("{}\n", cmd);
                            if stream.write_all(msg.as_bytes()).is_err() {
                                break;
                            }
                        }

                        line.clear();
                        match reader.read_line(&mut line) {
                            Ok(0) => break, // EOF
                            Ok(_) => {
                                let trimmed = line.trim();
                                kat_log(&state, "<-", trimmed);
                                let parts: Vec<&str> = trimmed.split("::").collect();
                                // KAT500 Server: login result and its serial link to the KAT500
                                if parts.len() >= 3 && parts[0] == "server" {
                                    let mut st = state.lock().unwrap();
                                    if parts[1] == "link" {
                                        st.kat_custom_server = true;
                                    }
                                    match (parts[1], parts[2]) {
                                        ("login", "Failed") => {
                                            st.kat_conn_status = format!(
                                                "KAT500 Link: login refused by {}",
                                                addr_str
                                            )
                                        }
                                        ("link", "Disconnected") => {
                                            st.kat_conn_status = format!(
                                                "KAT500 Link: server {} connected, KAT500 not answering",
                                                addr_str
                                            )
                                        }
                                        ("link", "Connected") => {
                                            st.kat_conn_status = format!(
                                                "WR9R V1.0 -- KAT500 Link: Connected ({})",
                                                addr_str
                                            )
                                        }
                                        _ => {}
                                    }
                                }
                                if parts.len() >= 4 && parts[0] == "tuner" {
                                    let mut st = state.lock().unwrap();
                                    match (parts[1], parts[2]) {
                                        ("meter", "VSWR") => {
                                            let (formatted, numeric) =
                                                parse_and_format_swr(parts[3]);
                                            st.vswr = formatted;
                                            st.vswr_num = numeric;
                                        }
                                        ("dropdown", "Mode") => st.mode = parts[3].to_string(),
                                        // KAT500 Server only
                                        ("meter", "Fault") => {
                                            let f = parts[3].trim();
                                            st.kat_fault = (!f.is_empty()
                                                && !f.eq_ignore_ascii_case("none"))
                                            .then(|| f.to_string());
                                        }
                                        ("dropdown", "Antenna") => {
                                            st.antenna = parts[3].to_string()
                                        }
                                        ("button", "Tune") | ("led", "Tune") => {
                                            let val = parts[3].trim();
                                            let active = val == "1"
                                                || val.eq_ignore_ascii_case("true")
                                                || val.eq_ignore_ascii_case("on");
                                            st.is_tuning = active;
                                            st.tune_started_at =
                                                if active { Some(Instant::now()) } else { None };
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            Err(ref e)
                                if e.kind() == std::io::ErrorKind::WouldBlock
                                    || e.kind() == std::io::ErrorKind::TimedOut =>
                            {
                                continue;
                            }
                            Err(_) => break,
                        }
                    }
                }
                Err(e) => {
                    kat_log(&state, "--", &format!("connect failed: {}", e));
                    let mut st = state.lock().unwrap();
                    st.is_tuning = false;
                    st.tune_started_at = None;
                    st.kat_conn_status = format!("KAT500 Link: Disconnected ({})", e);
                }
            }

            if !running.load(Ordering::SeqCst) {
                break;
            }
            {
                let mut st = state.lock().unwrap();
                st.kat_connected = false;
                if !st.kat_used {
                    st.is_tuning = false;
                    st.tune_started_at = None;
                    st.kat_conn_status = KAT_UNUSED.to_string();
                    continue;
                }
                st.kat_conn_status = format!("KAT500 Link: Reconnecting to {}...", kat_addr(&host, port));
            }
            thread::sleep(Duration::from_secs(2));
        }
    });
}

// =====================================================================
// STYLING HELPERS
// =====================================================================
fn swr_status_color(vswr_num: Option<f64>, is_dark: bool) -> egui::Color32 {
    match vswr_num {
        Some(val) if val >= 3.0 => {
            if is_dark {
                egui::Color32::from_rgb(244, 71, 71) // High SWR Red
            } else {
                egui::Color32::from_rgb(197, 15, 31)
            }
        }
        Some(val) if val >= 2.0 => {
            if is_dark {
                egui::Color32::from_rgb(229, 169, 59) // Elevated SWR Amber
            } else {
                egui::Color32::from_rgb(180, 83, 9)
            }
        }
        _ => {
            if is_dark {
                egui::Color32::from_rgb(78, 201, 176) // Normal / Idle Green
            } else {
                egui::Color32::from_rgb(16, 124, 16)
            }
        }
    }
}

fn styled_toggle_button(
    ui: &mut egui::Ui,
    text: &str,
    is_active: bool,
    is_dark: bool,
    width: f32,
) -> egui::Response {
    let (bg, fg, stroke_color) = if is_active {
        if is_dark {
            (
                egui::Color32::from_rgb(27, 58, 47),
                egui::Color32::from_rgb(78, 201, 176),
                egui::Color32::from_rgb(78, 201, 176),
            )
        } else {
            (
                egui::Color32::from_rgb(227, 242, 227),
                egui::Color32::from_rgb(16, 124, 16),
                egui::Color32::from_rgb(16, 124, 16),
            )
        }
    } else if is_dark {
        (
            egui::Color32::from_rgb(45, 45, 48),
            egui::Color32::from_rgb(224, 224, 224),
            egui::Color32::from_rgb(63, 63, 70),
        )
    } else {
        (
            egui::Color32::from_rgb(225, 225, 225),
            egui::Color32::from_rgb(17, 17, 17),
            egui::Color32::from_rgb(204, 204, 204),
        )
    };

    let display_text = if is_active {
        format!("[ {} ]", text)
    } else {
        text.to_string()
    };

    let rich = if is_active {
        egui::RichText::new(display_text).color(fg).strong()
    } else {
        egui::RichText::new(display_text).color(fg)
    };

    let btn = egui::Button::new(rich)
        .fill(bg)
        .stroke(egui::Stroke::new(1.0_f32, stroke_color))
        .min_size(egui::vec2(width, 30.0));

    ui.add(btn)
}

fn styled_tune_button(ui: &mut egui::Ui, is_tuning: bool, is_dark: bool) -> egui::Response {
    let (bg, fg, stroke_color, label) = if is_tuning {
        if is_dark {
            (
                egui::Color32::from_rgb(74, 52, 16),
                egui::Color32::from_rgb(255, 204, 92),
                egui::Color32::from_rgb(255, 204, 92),
                "[ TUNING... ]",
            )
        } else {
            (
                egui::Color32::from_rgb(254, 243, 199),
                egui::Color32::from_rgb(146, 64, 14),
                egui::Color32::from_rgb(180, 83, 9),
                "[ TUNING... ]",
            )
        }
    } else if is_dark {
        (
            egui::Color32::from_rgb(56, 44, 24),
            egui::Color32::from_rgb(229, 169, 59),
            egui::Color32::from_rgb(229, 169, 59),
            "TUNE",
        )
    } else {
        (
            egui::Color32::from_rgb(253, 236, 200),
            egui::Color32::from_rgb(180, 83, 9),
            egui::Color32::from_rgb(180, 83, 9),
            "TUNE",
        )
    };

    let btn = egui::Button::new(egui::RichText::new(label).color(fg).strong())
        .fill(bg)
        .stroke(egui::Stroke::new(1.0_f32, stroke_color))
        .min_size(egui::vec2(96.0, 28.0));

    ui.add(btn)
}

// =====================================================================
// PANEL (the pop-out window)
// =====================================================================

/// The two windows
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Device {
    Switch,
    Kat500,
}

impl Device {
    pub fn window_id(self) -> egui::ViewportId {
        egui::ViewportId::from_hash_of(match self {
            Device::Switch => "wr9r_station_window",
            Device::Kat500 => "kat500_window",
        })
    }
}

/// One of them on the screen (its place and "Stay on top" are in AppConfig)
struct Win {
    open: bool,
    height: f32,
    settle: u8,
}

impl Win {
    fn new(height: f32) -> Self {
        Win { open: false, height, settle: crate::KPA_SETTLE }
    }
}

pub struct StationPanel {
    /// SPLIT has the VFOs on different bands: no TUNE
    pub split_bands: bool,
    switch_win: Win,
    kat_win: Win,
    switch_started: bool,
    kat_started: bool,
    /// The rig in use has it
    switch_used: bool,
    kat_used: bool,
    config: StationConfig,
    switch_ip_input: String,
    kat500_ip_input: String,
    kat500_port_input: String,
    state: Arc<Mutex<SharedState>>,
    running: Arc<AtomicBool>,
    /// K3 band the switch / KAT500 were last set for (IP connected only).
    last_band: Option<u8>,
    /// What band following last did, shown under the band table.
    follow_status: String,
    /// VFO A frequency (kHz) waiting to settle before it goes to the KAT500.
    freq_pending: Option<(i64, Instant)>,
    /// The K3's current band (VFO A), as last given to follow_band.
    cur_band: Option<u8>,
    served: Served,
    /// Some at a remote: the switch and KAT500 are the base's
    far: Option<Far>,
}

impl StationPanel {
    /// `running` is the main app's shutdown flag; the network threads stop when it clears.
    pub fn new(running: Arc<AtomicBool>) -> Self {
        let config = StationConfig::load();
        let state = Arc::new(Mutex::new(SharedState::new(&config)));
        Self {
            switch_win: Win::new(180.0),
            kat_win: Win::new(330.0),
            switch_started: false,
            kat_started: false,
            switch_used: true,
            kat_used: true,
            switch_ip_input: config.switch_ip.clone(),
            kat500_ip_input: config.kat500_ip.clone(),
            kat500_port_input: config.kat500_port.to_string(),
            config,
            state,
            running,
            last_band: None,
            follow_status: "Band follow: waiting for the K3 band".to_string(),
            freq_pending: None,
            cur_band: None,
            served: Served::default(),
            far: None,
            split_bands: false,
        }
    }

    /// Every frame: which of the two the rig in use has (neither at a remote: they are the base's)
    pub fn set_used(&mut self, switch: bool, kat: bool) {
        if (switch, kat) == (self.switch_used, self.kat_used) {
            return;
        }
        if (switch && !self.switch_used) || (kat && !self.kat_used) {
            // It may have been left on another band
            self.last_band = None;
        }
        (self.switch_used, self.kat_used) = (switch, kat);
        let mut st = self.state.lock().unwrap();
        (st.switch_used, st.kat_used) = (switch, kat);
    }

    fn win(&mut self, device: Device) -> &mut Win {
        match device {
            Device::Switch => &mut self.switch_win,
            Device::Kat500 => &mut self.kat_win,
        }
    }

    pub fn tuner(&self) -> Tuner {
        Tuner(Arc::clone(&self.state))
    }

    /// At a remote, every frame: what the base last said. Returns what was clicked: requests,
    /// and the KAT500's TUNE (true) or its end (false).
    pub fn at_remote(&mut self, view: Option<StationView>, connected: bool, may_tx: bool) -> (Vec<Ask>, Option<bool>) {
        let far = self.far.get_or_insert_with(Far::default);
        (far.view, far.connected, far.may_tx) = (view, connected, may_tx);
        (std::mem::take(&mut far.asks), far.tune.take())
    }

    /// The radio is at this PC
    pub fn at_home(&mut self) {
        self.far = None;
    }

    /// At the base, every frame while a remote is connected: carry out what it asks for, and
    /// say how things stand. `may_switch` is asked last, and from then on nothing is keyed by
    /// the remote for a moment.
    pub fn serve(&mut self, shown: bool, asks: Vec<Ask>, rig: RigNow, may_switch: impl Fn() -> bool) -> Option<StationView> {
        let now = Instant::now();
        if rig.band != self.served.band {
            if self.served.band.is_some() && rig.band.is_some() {
                self.served.band_at = Some(now);
                if !self.served.held.is_empty() {
                    self.served.held.clear();
                    self.served.note = Some(("The band changed: the request was dropped".into(), now));
                }
            }
            self.served.band = rig.band;
        }
        if !shown && asks.is_empty() && self.served.held.is_empty() {
            return None;
        }
        self.start(self.switch_used, self.kat_used);
        for ask in asks.into_iter().filter(|a| a.is_real()) {
            self.served.held.retain(|h| !h.0.same_thing(ask));
            self.served.sent.retain(|s| !s.0.same_thing(ask));
            self.served.held.push((ask, now));
            self.served.note = None;
        }
        let mut waits = String::new();
        for (ask, at) in std::mem::take(&mut self.served.held) {
            let (switch_up, kat_up, tuning) = {
                let st = self.state.lock().unwrap();
                (st.switch_connected, st.kat_connected, st.is_tuning)
            };
            let what = self.ask_name(ask);
            let up = if matches!(ask, Ask::Antenna(_)) { switch_up } else { kat_up };
            let settling = self.served.band_at.is_some_and(|t| t.elapsed() < BAND_SETTLES);
            let has = if matches!(ask, Ask::Antenna(_)) { self.switch_used } else { self.kat_used };
            let drop_it = if !has {
                Some("the rig in use at the base has none")
            } else if !up {
                Some("no connection to it at the base")
            } else if !rig.connected {
                Some("the radio does not answer the base")
            } else if at.elapsed() >= ASK_LASTS {
                Some("the radio kept transmitting")
            } else {
                None
            };
            if let Some(why) = drop_it {
                self.served.note = Some((format!("{} not done: {}", what, why), now));
            } else if settling {
                waits = format!("{}: waits for the band change to settle", what);
                self.served.held.push((ask, at));
            } else if at.elapsed() < LOOK {
                waits = format!("{}: asked for", what);
                self.served.held.push((ask, at));
            } else if rig.tx || tuning || !may_switch() {
                waits = format!("{}: waits for the end of the transmission", what);
                self.served.held.push((ask, at));
            } else {
                self.send_ask(ask);
                self.served.sent.push((ask, now));
            }
        }
        let mut view = self.view();
        for (ask, at) in std::mem::take(&mut self.served.sent) {
            let done = match ask {
                Ask::Antenna(n) => view.active == Some(n),
                Ask::KatAnt(n) => {
                    let (name, num) = KAT_PORTS[n as usize];
                    let cur = view.antenna.trim();
                    cur.eq_ignore_ascii_case(name) || cur == num.to_string()
                }
                Ask::KatMode(n) => view.mode.trim().eq_ignore_ascii_case(KAT_MODES[n as usize].0),
            };
            if done {
                continue;
            }
            if at.elapsed() < CONFIRMS {
                waits = format!("{}: asked for", self.ask_name(ask));
                self.served.sent.push((ask, at));
            } else {
                let who = if matches!(ask, Ask::Antenna(_)) { "switch" } else { "KAT500" };
                self.served.note = Some((format!("{}: the {} has not confirmed it", self.ask_name(ask), who), now));
            }
        }
        self.served.note.take_if(|n| n.1.elapsed() >= NOTE_LASTS);
        view.note = if waits.is_empty() {
            self.served.note.as_ref().map_or(String::new(), |n| n.0.clone())
        } else {
            waits
        };
        Some(view)
    }

    /// A request waits for the radio to be in receive: its state must be read afresh
    pub fn is_holding(&self) -> bool {
        !self.served.held.is_empty()
    }

    /// Something a remote asked for is still under way
    pub fn is_serving(&self) -> bool {
        !self.served.held.is_empty() || !self.served.sent.is_empty() || self.served.note.is_some()
    }

    fn ask_name(&self, ask: Ask) -> String {
        match ask {
            Ask::Antenna(n) => {
                let ep = ANTENNA_ENDPOINTS[n as usize];
                self.state.lock().unwrap().button_labels.get(ep).cloned().unwrap_or(ep.into())
            }
            Ask::KatAnt(n) => format!("KAT500 port {}", KAT_PORTS[n as usize].1),
            Ask::KatMode(n) => format!("KAT500 {}", KAT_MODES[n as usize].1),
        }
    }

    /// Give it to the switch or KAT500. What is shown changes when they report it.
    fn send_ask(&self, ask: Ask) {
        let cmd = match ask {
            Ask::Antenna(n) => return self.select_antenna_switch(ANTENNA_ENDPOINTS[n as usize]),
            Ask::KatAnt(n) => format!("tuner::dropdown::Antenna::{}", KAT_PORTS[n as usize].0),
            Ask::KatMode(n) => format!("tuner::dropdown::Mode::{}", KAT_MODES[n as usize].0),
        };
        let mut st = self.state.lock().unwrap();
        st.kat_delayed.clear();
        st.kat_tx_queue.push(cmd);
    }

    /// A click in the window: carried out here, or asked of the base
    /// For the antenna analyzer: the KAT500's mode as it reports it, while it is linked
    pub fn kat_mode(&mut self) -> Option<String> {
        self.start(false, self.kat_used);
        let st = self.state.lock().unwrap();
        (self.kat_used && st.kat_connected).then(|| st.mode.trim().to_string()).filter(|m| KAT_MODES.iter().any(|k| k.0.eq_ignore_ascii_case(m)))
    }

    /// Ask the KAT500 for a mode by its name; what `kat_mode` tells changes once it has done so
    pub fn set_kat_mode(&mut self, name: &str) {
        if let Some(i) = KAT_MODES.iter().position(|k| k.0.eq_ignore_ascii_case(name)) {
            self.send_ask(Ask::KatMode(i as u8));
        }
    }

    fn click(&mut self, ask: Ask) {
        if let Some(far) = &mut self.far {
            far.asks.push(ask);
            return;
        }
        self.send_ask(ask);
        let mut st = self.state.lock().unwrap();
        match ask {
            Ask::Antenna(_) => {}
            Ask::KatAnt(n) => st.antenna = KAT_PORTS[n as usize].0.to_string(),
            Ask::KatMode(n) => st.mode = KAT_MODES[n as usize].0.to_string(),
        }
    }

    /// What there is to show here
    fn view(&self) -> StationView {
        let st = self.state.lock().unwrap();
        StationView {
            switch_title: match &st.switch_name {
                Some(n) => format!("WR9R Antenna Selector: {} ({})", n, st.switch_addr()),
                None => format!("WR9R Antenna Selector ({})", st.switch_addr()),
            },
            labels: ANTENNA_ENDPOINTS.iter().map(|&ep| st.button_labels.get(ep).cloned().unwrap_or(ep.into())).collect(),
            active: st
                .active_endpoint
                .as_deref()
                .and_then(|a| ANTENNA_ENDPOINTS.iter().position(|&ep| ep == a))
                .map(|i| i as u8),
            switch_status: if st.switch_used { st.switch_status.clone() } else { SWITCH_UNUSED.into() },
            kat_title: format!(
                "{} ({})",
                if st.kat_custom_server { "KAT500 Server" } else { "Elecraft KAT500 Remote" },
                kat_addr(&st.kat500_ip, st.kat500_port)
            ),
            vswr: st.vswr.clone(),
            vswr_num: st.vswr_num,
            mode: st.mode.clone(),
            antenna: st.antenna.clone(),
            is_tuning: st.is_tuning,
            kat_status: if st.kat_used { st.kat_conn_status.clone() } else { KAT_UNUSED.into() },
            kat_khz: st.kat_freq_khz.filter(|_| !self.config.direct_connect),
            kat_fault: st.kat_fault.clone(),
            note: String::new(),
            follow: if self.config.direct_connect {
                format!("Band changes: the radio sets the {} itself (direct connect)", self.both())
            } else {
                self.follow_status.clone()
            },
        }
    }

    /// What there is of the two
    fn both(&self) -> &'static str {
        match (self.switch_used, self.kat_used) {
            (true, false) => "switch",
            (false, true) => "KAT500",
            _ => "switch and KAT500",
        }
    }

    /// Call every frame with the K3's current band and VFO A (Hz). When the switch
    /// and KAT500 are IP connected only, a band change sets them to what the band
    /// table says, sending the KAT500 the new frequency first.
    pub fn follow_band(&mut self, band: Option<u8>, freq_hz: Option<i64>) {
        self.cur_band = band;
        if self.config.direct_connect || !(self.switch_used || self.kat_used) {
            return;
        }
        let Some(b) = band else { return };
        if self.last_band == Some(b) {
            return;
        }
        self.last_band = Some(b);
        self.apply_band(b, freq_hz);
    }

    /// Call every frame with VFO A in Hz. When the KAT500 is IP connected only, its
    /// frequency is sent as tuner::meter::Frequency::<kHz> once VFO A has settled, so
    /// the KAT500 recalls its tuning memory for that frequency.
    pub fn follow_freq(&mut self, freq_hz: Option<i64>) {
        if self.config.direct_connect || !self.kat_started || !self.kat_used {
            self.freq_pending = None;
            return;
        }
        let Some(hz) = freq_hz.filter(|&f| f > 0) else {
            self.freq_pending = None;
            return;
        };
        let khz = hz / 1000;
        let sent = self.state.lock().map(|st| st.kat_freq_khz).unwrap_or(None);
        if sent == Some(khz) {
            self.freq_pending = None;
            return;
        }
        match self.freq_pending {
            Some((k, since)) if k == khz => {
                if since.elapsed() >= FREQ_SETTLE {
                    self.send_freq(khz);
                }
            }
            _ => self.freq_pending = Some((khz, Instant::now())),
        }
    }

    /// Queue the KAT500 band (when it changed) and frequency commands, replacing
    /// ones not yet sent.
    fn send_freq(&mut self, khz: i64) {
        self.freq_pending = None;
        let band = kat_band_name(self.cur_band);
        let mut st = self.state.lock().unwrap();
        if band.is_some() && st.kat_band != band {
            let band = band.unwrap();
            st.kat_tx_queue
                .retain(|c| !c.starts_with("tuner::meter::Band::"));
            st.kat_tx_queue
                .push(format!("tuner::meter::Band::{}", band));
            st.kat_band = Some(band);
        }
        st.kat_tx_queue
            .retain(|c| !c.starts_with("tuner::meter::Frequency::"));
        st.kat_tx_queue
            .push(format!("tuner::meter::Frequency::{}", khz));
        st.kat_freq_khz = Some(khz);
    }

    /// Select the switch output, KAT500 antenna and KAT500 mode set for this band.
    fn apply_band(&mut self, band: u8, freq_hz: Option<i64>) {
        let band_name = crate::comms::band_name_of(Some(band)).unwrap_or("?");
        // The KAT500 keeps antenna and mode per band: give it the new frequency
        // (so it changes band) first, without waiting for VFO A to settle.
        self.start(self.switch_used, self.kat_used);
        if let Some(hz) = freq_hz.filter(|&f| f > 0 && self.kat_used) {
            self.send_freq(hz / 1000);
        }
        let Some(col) = self
            .config
            .band_plan
            .iter()
            .position(|p| p.bands.contains(&band))
        else {
            let what = if self.switch_used { "no switch" } else { "nothing" };
            self.follow_status = format!("Band follow: {} is set for {}", what, band_name);
            return;
        };

        let plan = self.config.band_plan[col].clone();
        let port = KAT_PORTS
            .iter()
            .find(|&&(_, n)| n == plan.kat_ant)
            .map(|&(name, _)| name)
            .unwrap_or("One");

        if self.switch_used {
            self.select_antenna_switch(ANTENNA_ENDPOINTS[col]);
        }
        if self.kat_used {
            let mut st = self.state.lock().unwrap();
            st.antenna = port.to_string();
            st.mode = plan.kat_mode.clone();
            let ant_cmd = format!("tuner::dropdown::Antenna::{}", port);
            let mode_cmd = format!("tuner::dropdown::Mode::{}", plan.kat_mode);
            st.kat_tx_queue.push(ant_cmd.clone());
            st.kat_tx_queue.push(mode_cmd.clone());
            // The KAT500 recalls its own antenna and mode for a band once it has changed
            // band, which can come after the commands above: send them again when the band
            // change is done. A newer band change replaces these.
            let at = Instant::now() + KAT_REASSERT;
            st.kat_delayed = vec![(at, ant_cmd), (at, mode_cmd)];
        }

        let mode_label = KAT_MODES
            .iter()
            .find(|&&(m, _)| m == plan.kat_mode)
            .map(|&(_, l)| l)
            .unwrap_or("?");
        let ep = ANTENNA_ENDPOINTS[col];
        let ant_name = self
            .state
            .lock()
            .ok()
            .and_then(|st| st.button_labels.get(ep).cloned())
            .unwrap_or_else(|| ep.to_string());
        let kat = format!("KAT500 ANT {}, {}", plan.kat_ant, mode_label);
        self.follow_status = match (self.switch_used, self.kat_used) {
            (true, false) => format!("Band follow: {} -> {}", band_name, ant_name),
            (false, _) => format!("Band follow: {} -> {}", band_name, kat),
            _ => format!("Band follow: {} -> {}, {}", band_name, ant_name, kat),
        };
    }

    pub fn is_open(&self, device: Device) -> bool {
        match device {
            Device::Switch => self.switch_win.open,
            Device::Kat500 => self.kat_win.open,
        }
    }

    pub fn any_open(&self) -> bool {
        self.switch_win.open || self.kat_win.open
    }

    /// True while a KAT500 tune is in progress.
    pub fn is_tuning(&self) -> bool {
        self.state.lock().map(|st| st.is_tuning).unwrap_or(false)
    }

    pub fn toggle(&mut self, device: Device) {
        let win = self.win(device);
        win.open = !win.open;
        // (the next time it is put where it was)
        win.settle = crate::KPA_SETTLE;
    }

    /// Start the links that are asked for, once.
    fn start(&mut self, switch: bool, kat: bool) {
        if switch && !self.switch_started {
            self.switch_started = true;
            spawn_switch_worker(Arc::clone(&self.state), Arc::clone(&self.running));
        }
        if kat && !self.kat_started {
            self.kat_started = true;
            spawn_kat500_worker(Arc::clone(&self.state), Arc::clone(&self.running));
        }
    }

    /// Draw one of the windows (call every frame; does nothing while closed). `shown`: there is
    /// such a device, here or at the base. Returns whether AppConfig is to be saved.
    pub fn show(&mut self, device: Device, shown: bool, ctx: &egui::Context, app: &mut AppConfig) -> bool {
        self.win(device).open &= shown;
        if !self.is_open(device) {
            return false;
        }
        if self.far.is_none() {
            self.start(device == Device::Switch, device == Device::Kat500);
        }
        let dark = app.dark_mode;
        let forced = app.stay_on_top;
        let far = self.far.is_some();
        let (title, px, was_on_top) = match device {
            Device::Switch if far => ("WR9R Antenna Switch in the shack", app.switch_window_px, app.switch_on_top),
            Device::Switch => ("WR9R Antenna Switch", app.switch_window_px, app.switch_on_top),
            Device::Kat500 if far => ("KAT500 in the shack", app.kat_window_px, app.kat_on_top),
            Device::Kat500 => ("KAT500", app.kat_window_px, app.kat_on_top),
        };
        let width = if self.has_table(device) && self.kat_used { TABLE_W } else { WINDOW_W };
        let (was_height, settle) = {
            let win = self.win(device);
            (win.height, win.settle)
        };
        let mut open = true;
        let mut on_top = was_on_top;
        let mut height = was_height;
        // Placed as the KPA500's window is (see kpa_window in main.rs)
        let mut builder = egui::ViewportBuilder::default()
            .with_title(title)
            .with_inner_size([width, was_height])
            .with_resizable(false)
            .with_window_level(if forced || was_on_top {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            });
        let put = px.filter(|p| settle > 0 && crate::platform::window_place_visible(p[0], p[1]));
        if let Some([x, y]) = put {
            let k = ctx.pixels_per_point();
            builder = builder.with_position([x / k, y / k]);
        }
        let mut place: Option<[f32; 2]> = None;
        ctx.show_viewport_immediate(device.window_id(), builder, |ctx, class| {
            if ctx.input(|i| i.viewport().close_requested()) {
                open = false;
            }
            let k = ctx.pixels_per_point();
            place = ctx.input(|i| {
                let v = i.viewport();
                (v.minimized != Some(true)).then_some(v.outer_rect).flatten().map(|r| [(r.min.x * k).round(), (r.min.y * k).round()])
            });
            if let (Some(want), Some(is)) = (put, place) {
                if want != is {
                    ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(want[0] / k, want[1] / k)));
                }
            }
            let body = |ui: &mut egui::Ui| {
                ui.set_width(width - 16.0);
                self.ui(device, ui, dark, &mut on_top, forced);
                height = ui.cursor().top() - ui.max_rect().top() - ui.spacing().item_spacing.y;
            };
            if class == egui::ViewportClass::Immediate {
                egui::CentralPanel::default().show(ctx, body);
            } else {
                // Backend without multi-window support: a panel in the main window
                egui::Window::new(title).id(egui::Id::new(device.window_id())).open(&mut open).collapsible(false).resizable(false).show(ctx, body);
            }
        });
        // As tall as what is in it (the band table comes and goes, and a fault adds a line)
        let height = (height + 16.0).ceil();
        let win = self.win(device);
        if (height - win.height).abs() > 1.0 {
            win.height = height;
            ctx.request_repaint();
        }
        let mut px = px;
        if win.settle > 0 {
            win.settle -= 1;
            ctx.request_repaint();
        } else if place.is_some() {
            px = place;
        }
        if !open {
            win.open = false;
            win.settle = crate::KPA_SETTLE;
        }
        match device {
            Device::Switch => (app.switch_window_px, app.switch_on_top) = (px, on_top),
            Device::Kat500 => (app.kat_window_px, app.kat_on_top) = (px, on_top),
        }
        !open || on_top != was_on_top
    }

    /// The band table is in the switch's window, or the KAT500's where there is no switch
    fn has_table(&self, device: Device) -> bool {
        let home = if self.switch_used { Device::Switch } else { Device::Kat500 };
        self.far.is_none() && !self.config.direct_connect && device == home
    }

    /// Select a switch output (ANTENNA_ENDPOINTS name). The switch's own report confirms it.
    fn select_antenna_switch(&self, endpoint: &str) {
        let Some(n) = ANTENNA_ENDPOINTS.iter().position(|&e| e == endpoint) else {
            return;
        };
        let mut st = self.state.lock().unwrap();
        // A newer selection replaces one not yet sent
        st.switch_tx_queue
            .retain(|c| !c.starts_with("switch::dropdown::Antenna::"));
        st.switch_tx_queue
            .push(format!("switch::dropdown::Antenna::{}", n + 1));
    }

    fn ui(&mut self, device: Device, ui: &mut egui::Ui, is_dark: bool, on_top: &mut bool, forced: bool) {
        let accent_blue = if is_dark {
            egui::Color32::from_rgb(86, 156, 214)
        } else {
            egui::Color32::from_rgb(0, 90, 158)
        };

        ui.spacing_mut().item_spacing.x = 6.0;

        // inner_margin(10.0) works across egui versions (f32 -> Margin)
        let section_frame = |ui: &egui::Ui| egui::Frame::group(ui.style()).inner_margin(10.0);
        let mut stay_on_top = |ui: &mut egui::Ui| {
            // (over a main window that stays on top it has to as well)
            let mut shown = *on_top || forced;
            let r = ui.add_enabled(!forced, egui::Checkbox::new(&mut shown, "Stay on top"));
            let r = r
                .on_hover_text("Keep this window above other windows while it is open")
                .on_disabled_hover_text("The main window's Stay on Top is on, so this one is too");
            if r.changed() {
                *on_top = shown;
            }
        };

        // ---------------------------------------------------------
        // TOP BAR: NETWORK ADDRESS
        // ---------------------------------------------------------
        if let Some((connected, has_view)) = self.far.as_ref().map(|f| (f.connected, f.view.is_some())) {
            section_frame(ui).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("At the shack PC").strong());
                    ui.add_space(16.0);
                    stay_on_top(ui);
                });
                let text = match device {
                    Device::Switch => {
                        "What you click is a request. The shack PC carries it out while the radio is receiving. \
                         It lasts until the band changes: then the radio there has its say again."
                    }
                    Device::Kat500 => {
                        "What you click is a request. The shack PC carries it out while the radio is receiving. \
                         It lasts until the band changes: then the radio there has its say again. (The KAT500 \
                         keeps its port and mode for each band.)"
                    }
                };
                ui.label(egui::RichText::new(text).small().dim());
            });
            if !connected || !has_view {
                ui.add_space(8.0);
                ui.label(if connected { "Waiting for the shack PC..." } else { "Not connected to the shack PC" });
                return;
            }
        } else {
            section_frame(ui).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    match device {
                        Device::Switch => self.switch_address(ui),
                        Device::Kat500 => self.kat_address(ui),
                    }
                    ui.add_space(16.0);
                    stay_on_top(ui);
                });
                ui.add_space(4.0);
                let mut direct = self.config.direct_connect;
                let (what, them) = match (self.switch_used, self.kat_used) {
                    (true, true) => ("switch and KAT500 are", "them"),
                    (false, _) => ("KAT500 is", "it"),
                    _ => ("switch is", "it"),
                };
                let one = if self.switch_used && self.kat_used { "\nOne setting for both windows." } else { "" };
                if ui
                    .checkbox(&mut direct, "Direct connect to the K3")
                    .on_hover_text(format!(
                        "Ticked: the {what} wired to the K3, and the radio's band changes set {them}.\n\
                         Unticked: the {what} IP connected only, so this app sets {them} from the \
                         band table whenever the band changes.{one}",
                    ))
                    .changed()
                {
                    self.config.direct_connect = direct;
                    self.config.save();
                    // Going to IP connected: set the switch / KAT500 for the current band
                    self.last_band = None;
                    self.follow_status = "Band follow: waiting for the K3 band".to_string();
                }
            });
        }

        ui.add_space(8.0);

        // What to show: ours, or the base's
        let view = match &self.far {
            Some(far) => far.view.clone().unwrap_or_default(),
            None => self.view(),
        };
        match device {
            Device::Switch => self.switch_ui(ui, &view, is_dark, accent_blue),
            Device::Kat500 => self.kat_ui(ui, &view, is_dark),
        }

        // ---------------------------------------------------------
        // BAND FOLLOW (the table: IP connected only)
        // ---------------------------------------------------------
        if self.far.is_some() {
            ui.add_space(8.0);
            if !view.note.is_empty() {
                let amber = if is_dark { egui::Color32::from_rgb(229, 169, 59) } else { egui::Color32::from_rgb(180, 83, 9) };
                ui.label(egui::RichText::new(&view.note).color(crate::widgets::readable(amber)).strong());
            }
            ui.label(egui::RichText::new(&view.follow).small().dim());
        } else if self.has_table(device) {
            let labels = self.state.lock().unwrap().button_labels.clone();
            ui.add_space(8.0);
            section_frame(ui).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(egui::RichText::new("Band Follow (IP connected)").strong());
                let text = match (self.switch_used, self.kat_used) {
                    (true, false) => "Click cells to choose each antenna's bands. A band can belong to one antenna only.",
                    (false, _) => {
                        "Each row is a group of bands with the KAT500 port and mode they use: click cells to \
                         choose. A band can belong to one row only."
                    }
                    _ => {
                        "Click cells to choose each antenna's bands and its KAT500 port and mode. \
                         A band can belong to one antenna only."
                    }
                };
                ui.label(egui::RichText::new(text).small().dim());
                ui.add_space(6.0);
                self.band_table(ui, &labels, is_dark, accent_blue);
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(&self.follow_status)
                        .color(crate::widgets::readable(accent_blue))
                        .strong(),
                );
            });
        } else if !self.config.direct_connect {
            // The KAT500's window beside the switch's
            ui.add_space(8.0);
            ui.label(
                egui::RichText::new(&self.follow_status)
                    .color(crate::widgets::readable(accent_blue))
                    .strong(),
            );
            ui.label(egui::RichText::new("The band table is in the Antenna Switch window.").small().dim());
        }
    }

    fn switch_address(&mut self, ui: &mut egui::Ui) {
        ui.label(egui::RichText::new("Switch IP:").strong())
            .on_hover_text(SWITCH_ADDR_HELP);
        ui.add(egui::TextEdit::singleline(&mut self.switch_ip_input).desired_width(140.0))
            .on_hover_text(SWITCH_ADDR_HELP);
        if ui.button("Save").clicked() {
            let new_sw = self.switch_ip_input.trim().to_string();
            if !new_sw.is_empty() {
                self.config.switch_ip = new_sw.clone();
                let mut st = self.state.lock().unwrap();
                if st.switch_ip != new_sw {
                    st.switch_ip = new_sw;
                    st.switch_reconnect_flag = true;
                }
            }
            self.config.save();
        }
    }

    fn kat_address(&mut self, ui: &mut egui::Ui) {
        ui.label(egui::RichText::new("KAT500:").strong())
            .on_hover_text(KAT_ADDR_HELP);
        ui.add(egui::TextEdit::singleline(&mut self.kat500_ip_input).desired_width(140.0))
            .on_hover_text(KAT_ADDR_HELP);
        ui.label(egui::RichText::new("Port:").strong())
            .on_hover_text(KAT_ADDR_HELP);
        ui.add(egui::TextEdit::singleline(&mut self.kat500_port_input).desired_width(40.0))
            .on_hover_text(KAT_ADDR_HELP);
        if ui.button("Save").clicked() {
            let new_kat = self.kat500_ip_input.trim().to_string();
            let new_port = match self.kat500_port_input.trim().parse::<u16>() {
                Ok(p) if p > 0 => p,
                _ => self.config.kat500_port,
            };
            self.kat500_port_input = new_port.to_string();
            if !new_kat.is_empty() {
                self.config.kat500_ip = new_kat.clone();
                self.config.kat500_port = new_port;
                let mut st = self.state.lock().unwrap();
                if st.kat500_ip != new_kat || st.kat500_port != new_port {
                    st.kat500_ip = new_kat;
                    st.kat500_port = new_port;
                    st.kat_reconnect_flag = true;
                }
            }
            self.config.save();
        }
    }

    /// The WR9R switch: its five buttons and what it reports
    fn switch_ui(&mut self, ui: &mut egui::Ui, view: &StationView, is_dark: bool, accent_blue: egui::Color32) {
        egui::Frame::group(ui.style()).inner_margin(10.0).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(egui::RichText::new(&view.switch_title).strong());
            ui.add_space(6.0);

            let spacing = ui.spacing().item_spacing.x;
            let btn_width = ((ui.available_width() - (4.0 * spacing)) / 5.0).max(40.0);
            ui.horizontal(|ui| {
                for (i, label) in view.labels.iter().enumerate() {
                    let is_active = view.active == Some(i as u8);
                    if styled_toggle_button(ui, label, is_active, is_dark, btn_width).clicked() {
                        self.click(Ask::Antenna(i as u8));
                    }
                }
            });

            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(&view.switch_status)
                    .color(crate::widgets::readable(accent_blue))
                    .strong(),
            );
        });
    }

    /// The KAT500: mode, port, SWR and TUNE
    fn kat_ui(&mut self, ui: &mut egui::Ui, view: &StationView, is_dark: bool) {
        let StationView { vswr, vswr_num, mode, antenna, is_tuning, kat_fault, .. } = view.clone();
        let kat_logging = self.state.lock().unwrap().kat_log_start.is_some();
        egui::Frame::group(ui.style()).inner_margin(10.0).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                egui::RichText::new(&view.kat_title).strong(),
            );
            ui.add_space(6.0);

            // Mode Buttons: Auto, Manual, Bypass
            ui.label(egui::RichText::new("Tuner Mode:").strong());
            let spacing = ui.spacing().item_spacing.x;
            let mode_btn_width = ((ui.available_width() - (2.0 * spacing)) / 3.0).max(60.0);
            ui.horizontal(|ui| {
                for (i, (m, _)) in KAT_MODES.iter().enumerate() {
                    let is_active = mode.trim().eq_ignore_ascii_case(m);
                    if styled_toggle_button(
                        ui,
                        &m.to_uppercase(),
                        is_active,
                        is_dark,
                        mode_btn_width,
                    )
                    .clicked()
                    {
                        self.click(Ask::KatMode(i as u8));
                    }
                }
            });

            ui.add_space(6.0);

            // Antenna Port Buttons: One, Two, Three
            ui.label(egui::RichText::new("KAT500 Antenna Port:").strong());
            ui.horizontal(|ui| {
                let ports = [("One", "1"), ("Two", "2"), ("Three", "3")];
                for (i, (name, num)) in ports.into_iter().enumerate() {
                    let cur = antenna.trim();
                    let is_active = cur.eq_ignore_ascii_case(name) || cur == num;
                    let label = format!("PORT {}", name.to_uppercase());
                    if styled_toggle_button(ui, &label, is_active, is_dark, mode_btn_width)
                        .clicked()
                    {
                        self.click(Ask::KatAnt(i as u8));
                    }
                }
            });

            ui.add_space(8.0);

            // Telemetry Box with SWR Threshold Colors & TUNE Button
            let swr_color = swr_status_color(vswr_num, is_dark);
            egui::Frame::group(ui.style())
                .inner_margin(10.0)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(format!("SWR: {}", vswr))
                                .font(egui::FontId::monospace(20.0))
                                .color(crate::widgets::readable(swr_color))
                                .strong(),
                        );

                        ui.add_space(10.0);

                        let split = self.split_bands && !is_tuning;
                        let may_tune = !split && self.far.as_ref().is_none_or(|f| f.may_tx);
                        let tune = ui.add_enabled_ui(may_tune, |ui| styled_tune_button(ui, is_tuning, is_dark)).inner;
                        let tune = match &self.far {
                            _ if split => tune.on_disabled_hover_text("SPLIT is on with the VFOs on different bands"),
                            None => tune,
                            Some(_) => tune
                                .on_hover_text("Click again to stop. The shack PC stops it if it hears nothing from here")
                                .on_disabled_hover_text("The shack PC does not let the remote transmit (its Setup)"),
                        };
                        if let Some(far) = self.far.as_mut().filter(|_| tune.clicked()) {
                            far.tune = Some(!is_tuning);
                        } else if tune.clicked() {
                            // A frequency still settling goes out before the tune
                            if let Some((khz, _)) = self.freq_pending {
                                self.send_freq(khz);
                            }
                            let mut st = self.state.lock().unwrap();
                            st.is_tuning = true;
                            st.tune_started_at = Some(Instant::now());
                            st.kat_tx_queue.push("tuner::button::Tune::1".to_string());
                        }

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let freq = view.kat_khz.map_or(String::new(), |k| format!("  |  Freq: {} kHz", k));
                            ui.label(format!("Mode: {}  |  Ant: {}{}", mode, antenna, freq));
                        });
                    });
                });

            ui.add_space(4.0);
            if let Some(f) = &kat_fault {
                ui.label(
                    egui::RichText::new(format!("KAT500 FAULT: {}", f))
                        .color(crate::widgets::readable(egui::Color32::from_rgb(220, 60, 60)))
                        .strong(),
                );
            }
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(&view.kat_status).small().dim());
                if self.far.is_some() {
                    return;
                }
                let mut logging = kat_logging;
                if ui
                    .checkbox(&mut logging, egui::RichText::new("Log KAT500 traffic").small())
                    .on_hover_text(format!(
                        "Write every line sent to and received from the KAT500 to {} \
                         (next to station_config.json). Starts a new log each time.",
                        KAT_LOG_FILE
                    ))
                    .changed()
                {
                    let path = crate::platform::config_write_path(KAT_LOG_FILE);
                    if logging {
                        let _ = fs::write(&path, "");
                    }
                    if let Ok(mut st) = self.state.lock() {
                        st.kat_log_start = if logging { Some(Instant::now()) } else { None };
                    }
                    if logging {
                        kat_log(&self.state, "--", "log started");
                    }
                }
            });
        });
    }

    /// One row per antenna (named like the switch buttons), with the bands that select it,
    /// then the KAT500 port and mode it uses. Click a cell to set it.
    fn band_table(
        &mut self,
        ui: &mut egui::Ui,
        labels: &HashMap<String, String>,
        is_dark: bool,
        highlight: egui::Color32,
    ) {
        #[derive(Clone, Copy, PartialEq)]
        enum Col {
            Band(u8),
            Ant(u8),
            Mode(&'static str),
        }

        const NAME_W: f32 = 130.0;
        const BAND_W: f32 = 28.0;
        const ANT_W: f32 = 26.0;
        const MODE_W: f32 = 54.0;
        const HEAD_H: f32 = 18.0;
        const ROW_H: f32 = 26.0;

        // Columns after the antenna name: (kind, header text, width)
        let mut cols: Vec<(Col, String, f32)> = Vec::new();
        for &(name, id) in crate::comms::band_list() {
            cols.push((Col::Band(id), name.trim_end_matches(" M").to_string(), BAND_W));
        }
        // (nothing but the bands without a KAT500)
        for &(_, n) in KAT_PORTS.iter().filter(|_| self.kat_used) {
            cols.push((Col::Ant(n), n.to_string(), ANT_W));
        }
        for &(m, label) in KAT_MODES.iter().filter(|_| self.kat_used) {
            cols.push((Col::Mode(m), label.to_string(), MODE_W));
        }

        let n_rows = self.config.band_plan.len();
        let total_w = NAME_W + cols.iter().map(|c| c.2).sum::<f32>();
        let total_h = HEAD_H * 2.0 + ROW_H * n_rows as f32;
        let (rect, _) =
            ui.allocate_exact_size(egui::vec2(total_w, total_h), egui::Sense::hover());
        let painter = ui.painter_at(rect.expand(1.0));

        let visuals = ui.visuals().clone();
        let text_color = visuals.text_color();
        let weak_color = crate::widgets::dim();
        let grid_stroke = egui::Stroke::new(1.0_f32, visuals.widgets.noninteractive.bg_stroke.color);
        let group_stroke = egui::Stroke::new(1.5_f32, text_color.gamma_multiply(0.45));
        let hover_fill = visuals.widgets.hovered.weak_bg_fill;
        let (on_fill, on_fg) = if is_dark {
            (egui::Color32::from_rgb(27, 58, 47), egui::Color32::from_rgb(78, 201, 176))
        } else {
            (egui::Color32::from_rgb(227, 242, 227), egui::Color32::from_rgb(16, 124, 16))
        };
        let band_tint = highlight.gamma_multiply(0.18);
        let font = egui::FontId::proportional(13.0);
        let small = egui::FontId::proportional(11.5);

        let current_band = self.last_band;
        let active_row = current_band
            .and_then(|b| self.config.band_plan.iter().position(|p| p.bands.contains(&b)));

        // x position of each column (after the name column)
        let mut xs = Vec::with_capacity(cols.len());
        let mut x = rect.left() + NAME_W;
        for c in &cols {
            xs.push(x);
            x += c.2;
        }
        let rows_top = rect.top() + HEAD_H * 2.0;
        let row_rect = |r: usize| {
            egui::Rect::from_min_size(
                egui::pos2(rect.left(), rows_top + ROW_H * r as f32),
                egui::vec2(total_w, ROW_H),
            )
        };

        // Striped rows, then the current band's column
        for r in 0..n_rows {
            if r % 2 == 1 {
                painter.rect_filled(row_rect(r), 0.0, visuals.faint_bg_color);
            }
        }
        for (ci, c) in cols.iter().enumerate() {
            if let Col::Band(id) = c.0 {
                if current_band == Some(id) {
                    let col_rect = egui::Rect::from_min_max(
                        egui::pos2(xs[ci], rect.top() + HEAD_H),
                        egui::pos2(xs[ci] + c.2, rect.bottom()),
                    );
                    painter.rect_filled(col_rect, 0.0, band_tint);
                }
            }
        }

        // Group headings over the column groups
        let group_span = |pred: &dyn Fn(Col) -> bool| {
            let idx: Vec<usize> = (0..cols.len()).filter(|&i| pred(cols[i].0)).collect();
            let (first, last) = (*idx.first()?, *idx.last()?);
            Some(egui::Rect::from_min_max(
                egui::pos2(xs[first], rect.top()),
                egui::pos2(xs[last] + cols[last].2, rect.top() + HEAD_H),
            ))
        };
        for (title, span) in [
            ("Bands (m)", group_span(&|c| matches!(c, Col::Band(_)))),
            ("KAT500 Ant", group_span(&|c| matches!(c, Col::Ant(_)))),
            ("KAT500 Mode", group_span(&|c| matches!(c, Col::Mode(_)))),
        ] {
            let Some(span) = span else { continue };
            painter.text(span.center(), egui::Align2::CENTER_CENTER, title, small.clone(), weak_color);
        }
        painter.text(
            egui::pos2(rect.left() + 6.0, rect.top() + HEAD_H * 1.5),
            egui::Align2::LEFT_CENTER,
            if self.switch_used { "Antenna" } else { "Bands" },
            font.clone(),
            text_color,
        );

        // Column headings
        for (ci, c) in cols.iter().enumerate() {
            let cell = egui::Rect::from_min_size(
                egui::pos2(xs[ci], rect.top() + HEAD_H),
                egui::vec2(c.2, HEAD_H),
            );
            let is_current = matches!(c.0, Col::Band(id) if current_band == Some(id));
            let (f, color) = if is_current {
                (egui::FontId::proportional(13.0), highlight)
            } else {
                (small.clone(), text_color)
            };
            painter.text(cell.center(), egui::Align2::CENTER_CENTER, &c.1, f, color);
        }

        // Body: antenna names and clickable cells
        let mut clicked: Option<(usize, Col)> = None;
        for r in 0..n_rows {
            let top = rows_top + ROW_H * r as f32;
            let ep = ANTENNA_ENDPOINTS[r];
            let group = format!("Group {}", r + 1);
            let name = if self.switch_used { labels.get(ep).map(|s| s.as_str()).unwrap_or(ep) } else { &group };

            let name_rect =
                egui::Rect::from_min_size(egui::pos2(rect.left(), top), egui::vec2(NAME_W, ROW_H));
            ui.interact(name_rect, ui.id().with(("wr9r_bp_name", r)), egui::Sense::hover())
                .on_hover_text(name);
            let name_color = if active_row == Some(r) { highlight } else { text_color };
            painter.with_clip_rect(name_rect.shrink(2.0)).text(
                egui::pos2(name_rect.left() + 6.0, name_rect.center().y),
                egui::Align2::LEFT_CENTER,
                name,
                font.clone(),
                name_color,
            );

            let plan = &self.config.band_plan[r];
            for (ci, c) in cols.iter().enumerate() {
                let cell = egui::Rect::from_min_size(egui::pos2(xs[ci], top), egui::vec2(c.2, ROW_H));
                let resp = ui.interact(
                    cell,
                    ui.id().with(("wr9r_bp_cell", r, ci)),
                    egui::Sense::click(),
                );
                let on = match c.0 {
                    Col::Band(id) => plan.bands.contains(&id),
                    Col::Ant(n) => plan.kat_ant == n,
                    Col::Mode(m) => plan.kat_mode == m,
                };
                let inner = cell.shrink(3.0);
                if on {
                    painter.rect_filled(inner, 3.0, on_fill);
                    painter.rect_stroke(inner, 3.0, egui::Stroke::new(1.0_f32, on_fg));
                } else if resp.hovered() {
                    painter.rect_filled(inner, 3.0, hover_fill);
                }
                // Bands are shown by the fill alone; port / mode cells carry their label
                if !matches!(c.0, Col::Band(_)) {
                    let color = if on { on_fg } else { weak_color };
                    painter.text(cell.center(), egui::Align2::CENTER_CENTER, &c.1, small.clone(), color);
                }
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    clicked = Some((r, c.0));
                }
            }
        }

        // Grid lines: every row and column, heavier between groups
        for r in 0..=n_rows {
            let y = rows_top + ROW_H * r as f32;
            let stroke = if r == 0 { group_stroke } else { grid_stroke };
            painter.hline(rect.left()..=rect.right(), y, stroke);
        }
        painter.hline(xs[0]..=rect.right(), rect.top() + HEAD_H, grid_stroke);
        for (ci, c) in cols.iter().enumerate() {
            let group_start = ci == 0 || std::mem::discriminant(&cols[ci - 1].0) != std::mem::discriminant(&c.0);
            if group_start {
                painter.vline(xs[ci], rect.top()..=rect.bottom(), group_stroke);
            } else {
                painter.vline(xs[ci], (rect.top() + HEAD_H)..=rect.bottom(), grid_stroke);
            }
        }
        painter.rect_stroke(rect, 0.0, group_stroke);

        // Apply a click: a band selects only one antenna
        if let Some((r, col)) = clicked {
            let plan = &mut self.config.band_plan;
            match col {
                Col::Band(id) => {
                    let was_on = plan[r].bands.contains(&id);
                    for p in plan.iter_mut() {
                        p.bands.retain(|&b| b != id);
                    }
                    if !was_on {
                        plan[r].bands.push(id);
                        plan[r].bands.sort_unstable();
                    }
                }
                Col::Ant(n) => plan[r].kat_ant = n,
                Col::Mode(m) => plan[r].kat_mode = m.to_string(),
            }
            self.config.save();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kat500_address() {
        assert_eq!(kat_addr("192.168.1.67", 4627), "192.168.1.67:4627");
        assert_eq!(kat_addr("192.168.1.67", 4628), "192.168.1.67:4628");
        assert_eq!(kat_addr(" 192.168.1.67:4628 ", 4627), "192.168.1.67:4628");
        assert_eq!(kat_addr("shack-pc", 4628), "shack-pc:4628");
        assert_eq!(kat_band_name(Some(3)).as_deref(), Some("40m"));
        assert_eq!(kat_band_name(Some(0)).as_deref(), Some("160m"));
        assert_eq!(kat_band_name(Some(crate::comms::BAND_2M)), None);
    }

    #[test]
    fn switch_address() {
        assert_eq!(switch_addr("192.168.1.201"), "192.168.1.201:3628");
        assert_eq!(switch_addr(" http://192.168.1.201/ "), "192.168.1.201:3628");
        assert_eq!(switch_addr("HTTP://192.168.1.201:80/ONE"), "192.168.1.201:3628");
        assert_eq!(switch_addr("shack-switch.local:3700"), "shack-switch.local:3700");
        assert_eq!(switch_output("3"), Some(3));
        assert_eq!(switch_output("Five"), Some(5));
        assert_eq!(switch_output("0"), None);
        assert_eq!(switch_output("None"), None);
        assert_eq!(switch_output("6"), None);
    }

    /// The worker against a stand-in switch on a local port: names fetched on connect,
    /// pushed state shown, and a button press sent as an Antenna command.
    #[test]
    fn switch_link() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let cfg = StationConfig {
            switch_ip: format!("127.0.0.1:{}", port),
            ..StationConfig::default()
        };
        let state = Arc::new(Mutex::new(SharedState::new(&cfg)));
        let running = Arc::new(AtomicBool::new(true));
        spawn_switch_worker(Arc::clone(&state), Arc::clone(&running));

        let (mut sock, _) = listener.accept().unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        sock.write_all(
            b"server::hello::WR9R Antenna Switch V2::2.1::Test Switch\n\
              switch::dropdown::Antenna::1\nswitch::meter::Source::Panel\n",
        )
        .unwrap();
        let mut rd = BufReader::new(sock.try_clone().unwrap());
        let mut line = String::new();
        rd.read_line(&mut line).unwrap();
        assert_eq!(line, "config::get\n");
        sock.write_all(b"config::name::1::Vertical\nconfig::name::4::Loop\nconfig::end\n")
            .unwrap();

        let wait = |f: &dyn Fn(&SharedState) -> bool| {
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(5) {
                if f(&state.lock().unwrap()) {
                    return true;
                }
                thread::sleep(Duration::from_millis(20));
            }
            false
        };
        assert!(wait(&|st| st.button_labels["FOUR"] == "Loop"
            && st.active_endpoint.as_deref() == Some("ONE")));
        assert_eq!(state.lock().unwrap().switch_name.as_deref(), Some("Test Switch"));

        let mut panel = StationPanel::new(Arc::clone(&running));
        panel.state = Arc::clone(&state);
        panel.select_antenna_switch("FOUR");
        line.clear();
        rd.read_line(&mut line).unwrap();
        assert_eq!(line, "switch::dropdown::Antenna::4\n");
        sock.write_all(b"switch::dropdown::Antenna::4\nswitch::meter::Source::Tcp\n")
            .unwrap();
        assert!(wait(&|st| st.switch_status == "Active Antenna: Loop (FOUR), set by Tcp"));
        running.store(false, Ordering::SeqCst);
    }

    #[test]
    fn a_remotes_requests() {
        let running = Arc::new(AtomicBool::new(true));
        let mut p = StationPanel::new(running);
        (p.switch_started, p.kat_started) = (true, true); // (no links)
        p.config.direct_connect = true;
        let rx = RigNow { connected: true, tx: false, band: Some(5) };
        let tx = RigNow { tx: true, ..rx };
        let sent = |p: &StationPanel| {
            let mut st = p.state.lock().unwrap();
            let mut v = std::mem::take(&mut st.switch_tx_queue);
            v.append(&mut st.kat_tx_queue);
            v
        };
        let later = |p: &mut StationPanel| p.served.held.iter_mut().for_each(|h| h.1 -= LOOK);
        // Nothing is open at the remote: the links are not even looked at
        assert!(p.serve(false, vec![], rx, || true).is_none());
        // No switch there
        let v = p.serve(true, vec![Ask::Antenna(2)], rx, || true).unwrap();
        assert!(v.note.contains("not done") && sent(&p).is_empty());
        {
            let mut st = p.state.lock().unwrap();
            (st.switch_connected, st.kat_connected) = (true, true);
            st.handle_switch_line("switch::dropdown::Antenna::1");
        }
        // Not while transmitting, nor when the remote has something keyed; the newest one counts
        let v = p.serve(true, vec![Ask::Antenna(2), Ask::KatAnt(1), Ask::Antenna(99)], tx, || true).unwrap();
        assert!(!v.note.is_empty() && v.active == Some(0) && sent(&p).is_empty() && p.is_holding());
        later(&mut p);
        assert!(p.serve(true, vec![], tx, || true).unwrap().note.contains("waits") && sent(&p).is_empty());
        p.serve(true, vec![Ask::Antenna(3)], rx, || true).unwrap();
        assert!(!sent(&p).contains(&"switch::dropdown::Antenna::4".to_string()), "asked the radio first");
        later(&mut p);
        p.serve(true, vec![], rx, || false).unwrap();
        assert!(sent(&p).is_empty());
        let v = p.serve(true, vec![], rx, || true).unwrap();
        assert_eq!(sent(&p), ["switch::dropdown::Antenna::4"]);
        // Shown only once reported
        assert!(v.active == Some(0) && v.antenna != "Three" && v.note.contains("asked for"));
        {
            let mut st = p.state.lock().unwrap();
            st.handle_switch_line("switch::dropdown::Antenna::4");
            st.antenna = "Two".into();
        }
        let v = p.serve(true, vec![], rx, || true).unwrap();
        assert!(v.active == Some(3) && v.note.is_empty() && !p.is_serving());
        // The KAT500 says nothing
        p.serve(true, vec![Ask::KatMode(2)], rx, || true).unwrap();
        later(&mut p);
        p.serve(true, vec![], rx, || true).unwrap();
        assert!(!p.is_holding());
        p.served.sent[0].1 -= CONFIRMS;
        assert!(p.serve(true, vec![], rx, || true).unwrap().note.contains("not confirmed"));
        sent(&p);
        // A band change: what was held back for the old band is dropped, and the K3 goes first
        p.serve(true, vec![Ask::Antenna(0)], tx, || true);
        let b40 = RigNow { band: Some(3), ..rx };
        assert!(p.serve(true, vec![], b40, || true).unwrap().note.contains("dropped"));
        let v = p.serve(true, vec![Ask::Antenna(1)], b40, || true).unwrap();
        assert!(v.note.contains("band change") && sent(&p).is_empty());
        p.served.band_at = Some(Instant::now() - BAND_SETTLES);
        later(&mut p);
        p.serve(true, vec![], b40, || true);
        assert_eq!(sent(&p), ["switch::dropdown::Antenna::2"]);
        p.state.lock().unwrap().handle_switch_line("switch::dropdown::Antenna::2");
        // It transmits on and on
        p.serve(true, vec![Ask::KatMode(0)], RigNow { tx: true, ..b40 }, || true);
        p.served.held[0].1 -= ASK_LASTS;
        assert!(p.serve(true, vec![], RigNow { tx: true, ..b40 }, || true).unwrap().note.contains("kept transmitting"));
        // At the remote itself a click only asks
        let mut far = StationPanel::new(Arc::new(AtomicBool::new(true)));
        far.at_remote(None, true, true);
        far.click(Ask::KatAnt(2));
        assert_eq!(far.at_remote(None, true, true).0, [Ask::KatAnt(2)]);
        assert!(sent(&far).is_empty());
    }

    /// Either one alone: the other gets nothing, and its queue does not fill
    #[test]
    fn one_without_the_other() {
        let mut p = StationPanel::new(Arc::new(AtomicBool::new(true)));
        (p.switch_started, p.kat_started) = (true, true); // (no links)
        p.config.direct_connect = false;
        p.config.band_plan = vec![SwitchPlan::default(); ANTENNA_ENDPOINTS.len()];
        p.config.band_plan[1] = SwitchPlan { bands: vec![3, 5], kat_ant: 2, kat_mode: "Bypass".into() };
        let sent = |p: &StationPanel| {
            let mut st = p.state.lock().unwrap();
            let kat = st.kat_tx_queue.len() + st.kat_delayed.len();
            st.kat_delayed.clear();
            st.kat_tx_queue.clear();
            (std::mem::take(&mut st.switch_tx_queue).len(), kat)
        };
        // Both: the band, the frequency, the port and the mode, and the last two again later
        p.follow_band(Some(3), Some(7_100_000));
        assert_eq!(sent(&p), (1, 6));
        assert!(p.follow_status.contains("KAT500 ANT 2, BYPASS") && p.has_table(Device::Switch));
        // The switch alone
        p.set_used(true, false);
        p.follow_band(Some(3), Some(7_100_000));
        assert_eq!(sent(&p), (0, 0), "nothing new, so nothing is sent again");
        p.follow_band(Some(5), Some(14_100_000));
        p.freq_pending = Some((14_200, Instant::now() - FREQ_SETTLE));
        p.follow_freq(Some(14_200_000));
        assert_eq!(sent(&p), (1, 0));
        assert!(!p.follow_status.contains("KAT500") && p.has_table(Device::Switch));
        // The KAT500 alone: set at once for the band it finds
        p.set_used(false, true);
        p.follow_band(Some(5), Some(14_100_000));
        assert_eq!(sent(&p), (0, 6));
        assert!(p.has_table(Device::Kat500) && !p.has_table(Device::Switch));
        // Neither, as on a rig without them
        p.set_used(false, false);
        p.follow_band(Some(3), Some(7_100_000));
        assert_eq!(sent(&p), (0, 0));
        // A remote asks for one that is not there
        p.set_used(true, false);
        let rx = RigNow { connected: true, tx: false, band: Some(3) };
        assert!(p.serve(true, vec![Ask::KatMode(1)], rx, || true).unwrap().note.contains("has none"));
        assert_eq!(sent(&p), (0, 0));
    }

    /// Unticked, the KAT500's link closes, stopping a tune, and nothing connects until it is ticked
    #[test]
    fn an_unused_link_is_let_go() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let cfg = StationConfig {
            kat500_ip: "127.0.0.1".into(),
            kat500_port: listener.local_addr().unwrap().port(),
            ..StationConfig::default()
        };
        let state = Arc::new(Mutex::new(SharedState::new(&cfg)));
        let running = Arc::new(AtomicBool::new(true));
        spawn_kat500_worker(Arc::clone(&state), Arc::clone(&running));
        let (sock, _) = listener.accept().unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut rd = BufReader::new(sock);
        let mut line = String::new();
        rd.read_line(&mut line).unwrap();
        assert!(line.starts_with("server::login"));
        {
            let mut st = state.lock().unwrap();
            (st.is_tuning, st.tune_started_at) = (true, Some(Instant::now()));
            st.kat_used = false;
        }
        line.clear();
        rd.read_line(&mut line).unwrap();
        assert_eq!(line, "tuner::button::Tune::0\n");
        line.clear();
        assert_eq!(rd.read_line(&mut line).unwrap(), 0);
        listener.set_nonblocking(true).unwrap();
        thread::sleep(Duration::from_millis(500));
        assert!(listener.accept().is_err());
        {
            let mut st = state.lock().unwrap();
            assert!(!st.kat_connected && !st.is_tuning && st.kat_conn_status == KAT_UNUSED);
            st.kat_used = true;
        }
        let t = Instant::now();
        while listener.accept().is_err() {
            assert!(t.elapsed() < Duration::from_secs(5), "it does not come back");
            thread::sleep(Duration::from_millis(20));
        }
        running.store(false, Ordering::SeqCst);
    }

    #[test]
    fn switch_reports() {
        let mut st = SharedState::new(&StationConfig::default());
        st.switch_connected = true;
        st.handle_switch_line("server::hello::WR9R Antenna Switch V2::2.1::Shack Switch\n");
        assert_eq!(st.switch_name.as_deref(), Some("Shack Switch"));
        assert_eq!(st.switch_fw.as_deref(), Some("2.1"));
        st.handle_switch_line("config::name::2::Beam\r\n");
        st.handle_switch_line("config::name::3::\n");
        assert_eq!(st.button_labels["TWO"], "Beam");
        assert_eq!(st.button_labels["THREE"], "ANT 3 (THREE)");
        st.handle_switch_line("switch::dropdown::Antenna::2\n");
        st.handle_switch_line("switch::meter::Source::K3\n");
        assert_eq!(st.active_endpoint.as_deref(), Some("TWO"));
        assert_eq!(st.switch_status, "Active Antenna: Beam (TWO), set by K3");
        st.handle_switch_line("server::error::Band::no output is set for 50 MHz\n");
        assert!(st.switch_status.ends_with("[switch: Band: no output is set for 50 MHz]"));
        st.handle_switch_line("switch::dropdown::Antenna::0\n");
        assert_eq!(st.active_endpoint, None);
        assert_eq!(st.switch_status, "Switch Status: Online, all outputs off, set by K3");
    }
}
