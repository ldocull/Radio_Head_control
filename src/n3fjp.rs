//! N3FJP logger link (N3FJP TCP API, default port 1100).
//!
//! N3FJP is the TCP server; this app connects to it as a client and acts as N3FJP's rig
//! interface. Leave N3FJP's own rig interface set to None: this app owns the K3 serial port.
//!
//!  * K3 -> N3FJP: SENDRIGPOLL with the VFO A frequency and mode whenever they change (plus a
//!    keep-alive every few seconds), so N3FJP shows and logs the right band / mode / frequency.
//!  * N3FJP -> K3: clicking a DX spot, or typing a frequency in the Call field, makes N3FJP send
//!    CHANGEFREQ (only once it has seen at least one SENDRIGPOLL); that tunes VFO A.
//!    CHANGEMODE is honoured too.
//!  * DX spots: on connect we send RELAYDXSPOTS, and every DXSPOT N3FJP relays is added to
//!    the spot list that the panadapter draws as flags (see spots.rs).
//!
//!  * QSO entry: on connect we send SETUPDATESTATE TRUE, so N3FJP reports every change to
//!    its text boxes (UPDATERESPONSE). The app's log line mirrors them and writes back
//!    with UPDATE; CALLTAB runs N3FJP's call lookup, whose CALLTABEVENT gives country,
//!    continent, bearing and distance.
//!
//! Every message is `<CMD>...</CMD>`, upper case; each one we send ends with CR+LF.
//! Reconnects automatically, so N3FJP can be started before or after this app.

use crate::comms::{RigState, SerialCmd};
use crate::rigctl::{band_of_hz, push_log};
use crate::needed::{Entity, Needed};
use crate::spots::{self, SpotList};
use std::{
    collections::{HashMap, VecDeque},
    io::{self, Read, Write},
    net::{TcpStream, ToSocketAddrs},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Re-send the rig state this often even when nothing changed.
const KEEPALIVE: Duration = Duration::from_secs(3);
/// Wait between connection attempts while N3FJP is not reachable.
const RETRY: Duration = Duration::from_secs(3);
const CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);

#[derive(Clone)]
struct Shared {
    rig: Arc<Mutex<RigState>>,
    tx: Sender<SerialCmd>,
    stop: Arc<AtomicBool>,
    app_running: Arc<AtomicBool>,
    connected: Arc<AtomicBool>,
    status: Arc<Mutex<String>>,
    log: Arc<Mutex<VecDeque<String>>>,
    spots: SpotList,
    // Commands from the UI waiting to go to N3FJP (complete `<CMD>..</CMD>` lines).
    outbox: Arc<Mutex<VecDeque<String>>>,
    log_mode: LogMode,
    n3: N3Input,
}

/// What N3FJP tells the app about its own window: F-keys pressed in it (when asked for),
/// and the Call field when read.
#[derive(Clone, Default)]
struct N3Input {
    // Report F-key presses in N3FJP (SETKEYBOARDSTATE 1)
    fkeys: Arc<AtomicBool>,
    keys: Arc<Mutex<VecDeque<String>>>,
    // N3FJP's text boxes as last read (control name in upper case -> value, when read)
    fields: Arc<Mutex<HashMap<String, (String, Instant)>>>,
    // Answer to the last ENTER (records added: 1 logged, 0 not), and when
    enter_result: Arc<Mutex<Option<(u32, Instant)>>>,
    // QSOs logged in N3FJP (ENTEREVENT) not yet taken by the app
    logged: Arc<Mutex<u32>>,
    // N3FJP's next serial number to send (contest programs), and when it said so
    next_serial: Arc<Mutex<Option<(u32, Instant)>>>,
    // N3FJP's last call lookup (CALLTABEVENT)
    lookup: Arc<Mutex<Option<CallLookup>>>,
    // Earlier QSOs with the call last searched for (SEARCH)
    history: Arc<Mutex<Option<CallHistory>>>,
    // Which countries N3FJP's log still needs
    needed: Needed,
}

/// One earlier QSO, as N3FJP's SEARCH gives it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PastQso {
    pub call: String,
    /// "2026/11/29"
    pub date: String,
    /// UTC, "03:03" or "19:59:40"
    pub time: String,
    /// Metres, e.g. "20"
    pub band: String,
    pub mode: String,
}

impl PastQso {
    fn parse(msg: &str) -> Option<PastQso> {
        let get = |t: &str| tag(msg, t).unwrap_or("").to_string();
        let call = get("CALL").to_ascii_uppercase();
        if call.is_empty() {
            return None;
        }
        Some(PastQso {
            call,
            date: get("DATE"),
            time: get("TIMEON"),
            band: get("BAND"),
            mode: get("MODE"),
        })
    }
}

/// The earlier QSOs with one call, newest first (N3FJP sends one SEARCHRESPONSE per QSO,
/// or an empty one when there are none).
#[derive(Clone, Debug, Default)]
pub struct CallHistory {
    pub call: String,
    pub qsos: Vec<PastQso>,
}

/// What N3FJP found for a call when tabbing out of the Call box (CALLTABEVENT).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CallLookup {
    pub call: String,
    pub country: String,
    /// Continent code, e.g. "EU"
    pub cont: String,
    /// Short-path bearing in degrees
    pub bearing: String,
    /// Long-path bearing in degrees
    pub long_path: String,
    /// Distance as N3FJP gives it (miles or km per its settings), e.g. "3,732"
    pub distance: String,
    pub cq_zone: String,
    pub itu_zone: String,
    /// The ADIF country number
    pub dxcc: String,
}

impl CallLookup {
    pub fn entity(&self) -> Option<Entity> {
        Entity::new(&self.country, &self.dxcc)
    }
}

impl CallLookup {
    fn parse(msg: &str) -> Option<CallLookup> {
        let get = |t: &str| tag(msg, t).unwrap_or("").to_string();
        let call = get("CALL").to_ascii_uppercase();
        if call.is_empty() {
            return None;
        }
        Some(CallLookup {
            call,
            country: get("COUNTRY"),
            cont: get("CONT").to_ascii_uppercase(),
            bearing: get("BEARING"),
            long_path: get("LONGPATH"),
            distance: get("DISTANCE"),
            cq_zone: get("CQZ"),
            itu_zone: get("ITUZ"),
            dxcc: get("DXCC"),
        })
    }
}

/// A mode name for N3FJP's log that is more specific than the K3 can say (e.g. "FT8" while
/// the K3 is in DATA), set by a double-clicked spot: (name, K3 mode id, when set). The rig
/// poll reports this name while the K3 stays in that mode.
type LogMode = Arc<Mutex<Option<(String, u8, Instant)>>>;

pub struct N3fjpLink {
    shared: Option<Shared>,
    worker: Option<JoinHandle<()>>,
    status: Arc<Mutex<String>>,
    // The log outlives start/stop so you can still read why something failed.
    log: Arc<Mutex<VecDeque<String>>>,
    connected: Arc<AtomicBool>,
    // DX spots relayed by N3FJP; kept across reconnects (old ones age out).
    spots: SpotList,
    outbox: Arc<Mutex<VecDeque<String>>>,
    log_mode: LogMode,
    n3: N3Input,
}

impl N3fjpLink {
    /// `spots` is the app's shared spot list; relayed DXSPOTs are added to it.
    pub fn new(spots: SpotList) -> Self {
        Self {
            shared: None,
            worker: None,
            status: Arc::new(Mutex::new("Stopped".to_string())),
            log: Arc::new(Mutex::new(VecDeque::new())),
            connected: Arc::new(AtomicBool::new(false)),
            spots,
            outbox: Arc::new(Mutex::new(VecDeque::new())),
            log_mode: Arc::new(Mutex::new(None)),
            n3: N3Input::default(),
        }
    }

    /// Enabled (connected, or trying to connect).
    pub fn is_running(&self) -> bool {
        self.shared.is_some()
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    pub fn status(&self) -> String {
        self.status.lock().unwrap().clone()
    }

    /// Put `call` in N3FJP's Call field and tab out of it (CALLTAB), so N3FJP runs its
    /// lookups (country, bearing, previous QSOs) as if it had been typed, then put `mode`
    /// (the spot's mode) in the Mode field. `k3_mode` is the mode the K3 was put in for it
    /// (e.g. USB or DATA for an FT8 spot); while the K3 stays there, the rig poll reports
    /// `mode` rather than the K3's own name. Ignored while not connected.
    pub fn send_call(&self, call: &str, mode: &str, k3_mode: Option<u8>) {
        let call: String = call
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '/')
            .collect::<String>()
            .to_uppercase();
        if call.is_empty() || !self.is_connected() {
            return;
        }
        let mode: String = mode
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_uppercase();
        // N3FJP's lookup adds to what is in Comments, so the last call's go first
        if self.field("TXTENTRYCALL").is_some_and(|(now, _)| is_another(&now, &call)) {
            self.update_field("TXTENTRYCOMMENTS", "");
        }
        let mut q = self.outbox.lock().unwrap();
        q.push_back(format!(
            "<CMD><UPDATE><CONTROL>TXTENTRYCALL</CONTROL><VALUE>{}</VALUE></CMD>\r\n",
            call
        ));
        q.push_back("<CMD><ACTION><VALUE>CALLTAB</VALUE></CMD>\r\n".to_string());
        // The mode last, so nothing the call lookup fills in can overwrite it.
        if let Some(k3) = k3_mode.filter(|_| !mode.is_empty()) {
            q.push_back(format!(
                "<CMD><UPDATE><CONTROL>TXTENTRYMODE</CONTROL><VALUE>{}</VALUE></CMD>\r\n",
                mode
            ));
            // Keep the rig poll from replacing e.g. "FT8" with the K3's plain "DIG".
            *self.log_mode.lock().unwrap() = Some((mode, k3, Instant::now()));
        }
    }

    /// Add a contact to the log from one ADIF record (N3FJP's API 2.0 and later), and have
    /// N3FJP show it.
    pub fn add_adif(&self, record: &str) {
        if record.is_empty() || !self.is_connected() {
            return;
        }
        let mut q = self.outbox.lock().unwrap();
        q.push_back(format!("<CMD><ADDADIFRECORD><VALUE>{}</VALUE></CMD>\r\n", record));
        q.push_back("<CMD><CHECKLOG></CMD>\r\n".to_string());
    }

    /// Have N3FJP report F-key presses made in its window (see `take_keys`).
    pub fn set_fkeys(&self, on: bool) {
        self.n3.fkeys.store(on, Ordering::SeqCst);
        if self.is_connected() {
            self.outbox
                .lock()
                .unwrap()
                .push_back(keyboard_state_cmd(on));
        }
    }

    /// F-keys pressed in N3FJP since the last call ("F1" .. "F12").
    pub fn take_keys(&self) -> Vec<String> {
        self.n3.keys.lock().unwrap().drain(..).collect()
    }

    /// Ask N3FJP for the contents of these text boxes (e.g. "TXTENTRYCALL"); the answers
    /// show up in `field`.
    pub fn request_fields(&self, controls: &[&str]) {
        if self.is_connected() {
            let mut q = self.outbox.lock().unwrap();
            for c in controls {
                q.push_back(format!(
                    "<CMD><READ><CONTROL>{}</CONTROL></CMD>\r\n",
                    c.to_ascii_uppercase()
                ));
            }
        }
    }

    /// A text box as last read, and when.
    pub fn field(&self, control: &str) -> Option<(String, Instant)> {
        self.n3
            .fields
            .lock()
            .unwrap()
            .get(&control.to_ascii_uppercase())
            .cloned()
    }

    /// Write a text box in N3FJP (an empty value clears it). Ignored while not connected.
    pub fn update_field(&self, control: &str, value: &str) {
        if !self.is_connected() {
            return;
        }
        // No markup inside a value
        let v: String = value.chars().filter(|c| *c != '<' && *c != '>').collect();
        let control = control.to_ascii_uppercase();
        let line = if v.is_empty() {
            format!("<CMD><UPDATE><CONTROL>{}</CONTROL></CMD>\r\n", control)
        } else {
            format!(
                "<CMD><UPDATE><CONTROL>{}</CONTROL><VALUE>{}</VALUE></CMD>\r\n",
                control, v
            )
        };
        // Our own value, so a stale read of the box does not overwrite it
        self.n3
            .fields
            .lock()
            .unwrap()
            .insert(control, (v, Instant::now()));
        self.outbox.lock().unwrap().push_back(line);
    }

    /// Run N3FJP's tab-out-of-Call logic (dupe check, history, callbook lookup). The
    /// result comes back as box updates and a CALLTABEVENT (see `lookup`).
    pub fn call_tab(&self) {
        if self.is_connected() {
            self.outbox
                .lock()
                .unwrap()
                .push_back("<CMD><ACTION><VALUE>CALLTAB</VALUE></CMD>\r\n".to_string());
        }
    }

    /// Which countries N3FJP's log still needs (empty while not connected)
    pub fn needed(&self) -> &Needed {
        &self.n3.needed
    }

    /// N3FJP's last call lookup, if any.
    pub fn lookup(&self) -> Option<CallLookup> {
        self.n3.lookup.lock().unwrap().clone()
    }

    pub fn clear_lookup(&self) {
        *self.n3.lookup.lock().unwrap() = None;
    }

    /// Ask N3FJP for the latest `max` QSOs with `call` (see `history`).
    pub fn search_history(&self, call: &str, max: usize) {
        let call: String = call
            .trim()
            .to_ascii_uppercase()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '/')
            .collect();
        if call.is_empty() || !self.is_connected() {
            return;
        }
        *self.n3.history.lock().unwrap() = Some(CallHistory { call: call.clone(), qsos: Vec::new() });
        self.outbox.lock().unwrap().push_back(format!(
            "<CMD><SEARCH><CALL>{}</CALL><MAXRECORDS>{}</MAXRECORDS></CMD>\r\n",
            call, max
        ));
    }

    /// The earlier QSOs found for the call last searched for, newest first.
    pub fn history(&self) -> Option<CallHistory> {
        self.n3.history.lock().unwrap().clone()
    }

    /// Log the QSO in N3FJP, as if Enter were pressed there. The outcome comes back
    /// through `take_enter_result`.
    pub fn enter_qso(&self) -> bool {
        if !self.is_connected() {
            return false;
        }
        self.outbox
            .lock()
            .unwrap()
            .push_back("<CMD><ACTION><VALUE>ENTER</VALUE></CMD>\r\n".to_string());
        true
    }

    /// A call was picked (a spot, a decoded call): unless it is the one in the Call box already,
    /// clear the whole entry for it as Esc does. N3FJP only fills in what its lookup finds, so
    /// the last station's name or country could stay. True if cleared.
    pub fn clear_for(&self, call: &str) -> bool {
        let same = self.field("TXTENTRYCALL").is_some_and(|(now, _)| now.trim().eq_ignore_ascii_case(call.trim()));
        if same || !self.clear_qso() {
            return false;
        }
        self.clear_lookup();
        // What the boxes held is gone, whether or not N3FJP reports each one
        let mut fields = self.n3.fields.lock().unwrap();
        fields.clear();
        fields.insert("TXTENTRYCALL".to_string(), (call.trim().to_ascii_uppercase(), Instant::now()));
        true
    }

    /// Clear N3FJP's entry fields without logging, as if Esc were pressed there.
    pub fn clear_qso(&self) -> bool {
        if !self.is_connected() {
            return false;
        }
        self.outbox
            .lock()
            .unwrap()
            .push_back("<CMD><ACTION><VALUE>CLEAR</VALUE></CMD>\r\n".to_string());
        true
    }

    /// N3FJP's answer to the last ENTER, once: records added (1 logged, 0 not).
    pub fn take_enter_result(&self) -> Option<u32> {
        self.n3.enter_result.lock().unwrap().take().map(|(n, _)| n)
    }

    /// QSOs logged in N3FJP since the last call.
    pub fn take_logged(&self) -> u32 {
        std::mem::take(&mut *self.n3.logged.lock().unwrap())
    }

    /// N3FJP's next serial number, as it last reported it on this connection (contest
    /// programs only; None for programs without one, e.g. AC Log).
    pub fn next_serial(&self) -> Option<(u32, Instant)> {
        *self.n3.next_serial.lock().unwrap()
    }

    /// Set N3FJP's next serial number (does nothing in programs without one).
    pub fn set_serial(&self, nr: u32) {
        if self.is_connected() {
            self.outbox.lock().unwrap().push_back(format!(
                "<CMD><SETSERIALNUMBER><VALUE>{}</VALUE></CMD>\r\n",
                nr
            ));
        }
    }

    pub fn log_lines(&self) -> Vec<String> {
        self.log.lock().unwrap().iter().cloned().collect()
    }

    pub fn clear_log(&self) {
        self.log.lock().unwrap().clear();
    }

    /// Start (or restart) the link to N3FJP at `host:port`.
    pub fn start(
        &mut self,
        host: &str,
        port: u16,
        rig: Arc<Mutex<RigState>>,
        tx: Sender<SerialCmd>,
        app_running: Arc<AtomicBool>,
    ) {
        self.stop();
        let target = format!("{}:{}", host.trim(), port);
        let shared = Shared {
            rig,
            tx,
            stop: Arc::new(AtomicBool::new(false)),
            app_running,
            connected: Arc::clone(&self.connected),
            status: Arc::clone(&self.status),
            log: Arc::clone(&self.log),
            spots: self.spots.clone(),
            outbox: Arc::clone(&self.outbox),
            log_mode: Arc::clone(&self.log_mode),
            n3: self.n3.clone(),
        };
        *self.status.lock().unwrap() = format!("Connecting to {}", target);
        push_log(&self.log, format!("link started ({})", target));
        let sh = shared.clone();
        self.worker = Some(thread::spawn(move || worker(target, sh)));
        self.shared = Some(shared);
    }

    pub fn stop(&mut self) {
        if let Some(sh) = self.shared.take() {
            sh.stop.store(true, Ordering::SeqCst);
            push_log(&self.log, "link stopped".to_string());
        }
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
        self.connected.store(false, Ordering::SeqCst);
        *self.status.lock().unwrap() = "Stopped".to_string();
    }
}

fn running(sh: &Shared) -> bool {
    !sh.stop.load(Ordering::SeqCst) && sh.app_running.load(Ordering::SeqCst)
}

fn set_status(sh: &Shared, s: String) {
    *sh.status.lock().unwrap() = s;
}

/// Sleep, but wake up promptly when the link is stopped.
fn sleep_while_running(sh: &Shared, d: Duration) {
    let end = Instant::now() + d;
    while running(sh) && Instant::now() < end {
        thread::sleep(Duration::from_millis(50));
    }
}

/// The port at this end of our own connection, to tell it from other programs' at the remote
pub static OWN_PORT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);

fn connect(target: &str) -> io::Result<TcpStream> {
    let mut last = io::Error::new(io::ErrorKind::NotFound, "host not found");
    for addr in target.to_socket_addrs()? {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(s) => return Ok(s),
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn worker(target: String, sh: Shared) {
    // Only log a connect error when it changes, so a closed N3FJP doesn't flood the log.
    let mut last_err = String::new();
    while running(&sh) {
        match connect(&target) {
            Ok(stream) => {
                last_err.clear();
                OWN_PORT.store(stream.local_addr().map_or(0, |a| a.port()), Ordering::SeqCst);
                sh.connected.store(true, Ordering::SeqCst);
                set_status(&sh, format!("Connected to N3FJP at {}", target));
                push_log(&sh.log, format!("connected to {}", target));
                let why = session(stream, &sh);
                sh.connected.store(false, Ordering::SeqCst);
                if running(&sh) {
                    push_log(&sh.log, format!("disconnected: {}", why));
                    set_status(&sh, format!("Disconnected from {} ({})", target, why));
                }
            }
            Err(e) => {
                let msg = e.to_string();
                if msg != last_err {
                    push_log(&sh.log, format!("cannot connect to {}: {}", target, msg));
                    last_err = msg;
                }
                set_status(&sh, format!("Waiting for N3FJP at {} ({})", target, last_err));
            }
        }
        sleep_while_running(&sh, RETRY);
    }
}

/// One connected session. Returns why it ended.
fn session(mut stream: TcpStream, sh: &Shared) -> String {
    let _ = stream.set_nodelay(true);
    if let Err(e) = stream.set_read_timeout(Some(Duration::from_millis(100))) {
        return e.to_string();
    }

    let mut buf = String::new();
    let mut tmp = [0u8; 2048];
    let mut last_sent: Option<(i64, u8)> = None;
    let mut last_sent_at = Instant::now();

    // Ask N3FJP to forward DX spots (those that pass its DX Spotting filters).
    if let Err(e) = stream.write_all(b"<CMD><RELAYDXSPOTS><VALUE>TRUE</VALUE></CMD>\r\n") {
        return e.to_string();
    }
    push_log(&sh.log, "-> RELAYDXSPOTS TRUE".to_string());
    // Anything queued while disconnected is stale.
    sh.outbox.lock().unwrap().clear();
    // The contest serial number, if this N3FJP program keeps one. Forget the last
    // program's answer: this one may not keep a serial at all.
    *sh.n3.next_serial.lock().unwrap() = None;
    if let Err(e) = stream.write_all(b"<CMD><NEXTSERIALNUMBER></CMD>\r\n") {
        return e.to_string();
    }
    // Have N3FJP report every change to its text boxes (the app's log line mirrors them).
    // The last program's boxes and lookup do not apply to this one.
    sh.n3.fields.lock().unwrap().clear();
    *sh.n3.lookup.lock().unwrap() = None;
    *sh.n3.history.lock().unwrap() = None;
    sh.n3.needed.restart();
    if let Err(e) = stream.write_all(b"<CMD><SETUPDATESTATE><VALUE>TRUE</VALUE></CMD>\r\n") {
        return e.to_string();
    }
    push_log(&sh.log, "-> SETUPDATESTATE TRUE (entry box updates)".to_string());
    if sh.n3.fkeys.load(Ordering::SeqCst) {
        if let Err(e) = stream.write_all(keyboard_state_cmd(true).as_bytes()) {
            return e.to_string();
        }
        push_log(&sh.log, "-> SETKEYBOARDSTATE 1 (F-keys)".to_string());
    }

    while running(sh) {
        // ---- UI -> N3FJP ----
        let queued: Vec<String> = sh.outbox.lock().unwrap().drain(..).collect();
        for line in queued {
            if let Err(e) = stream.write_all(line.as_bytes()) {
                return e.to_string();
            }
            if !line.starts_with("<CMD><READ>") {
                push_log(&sh.log, format!("-> {}", line.trim_end()));
            }
            // The API asks for at least 5 ms after an ACTION before the next command.
            thread::sleep(Duration::from_millis(10));
        }
        // A needed country? One question at a time
        if let Some(line) = sh.n3.needed.next() {
            if let Err(e) = stream.write_all(line.as_bytes()) {
                return e.to_string();
            }
        }

        // ---- N3FJP -> K3 ----
        match stream.read(&mut tmp) {
            Ok(0) => return "N3FJP closed the connection".to_string(),
            Ok(n) => {
                buf.push_str(&String::from_utf8_lossy(&tmp[..n]));
                while let Some(msg) = next_message(&mut buf) {
                    handle_message(&msg, sh);
                }
                if buf.len() > 65536 {
                    buf.clear();
                }
            }
            Err(ref e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {}
            Err(e) => return e.to_string(),
        }

        // ---- K3 -> N3FJP ----
        // Nothing is sent until the K3 is connected and has reported its mode.
        let snap = {
            let st = sh.rig.lock().unwrap();
            if st.connected {
                st.mode_a.map(|m| (st.frequency, m))
            } else {
                None
            }
        };
        if let Some((hz, mode)) = snap {
            if last_sent != Some((hz, mode)) || last_sent_at.elapsed() >= KEEPALIVE {
                let line = format!(
                    "<CMD><SENDRIGPOLL><FREQ>{}</FREQ><MODE>{}</MODE></CMD>\r\n",
                    mhz(hz),
                    log_mode_name(&sh.log_mode, mode)
                );
                if let Err(e) = stream.write_all(line.as_bytes()) {
                    return e.to_string();
                }
                // Log band / mode changes only; every VFO step would flood the log.
                let prev = last_sent.map(|(f, m)| (band_of_hz(f), m));
                if prev != Some((band_of_hz(hz), mode)) {
                    push_log(
                        &sh.log,
                        format!("-> rig poll {} MHz {}", mhz(hz), n3fjp_mode(mode)),
                    );
                }
                last_sent = Some((hz, mode));
                last_sent_at = Instant::now();
            }
        }
    }
    // A lone CR+LF tells N3FJP we are disconnecting.
    let _ = stream.write_all(b"\r\n");
    "stopped".to_string()
}

/// Take the next complete `<CMD>...</CMD>` message out of `buf` (returns what is inside).
fn next_message(buf: &mut String) -> Option<String> {
    let Some(start) = buf.find("<CMD>") else {
        // No message start: drop the junk but keep a possible partial "<CMD" at the end.
        let mut keep = buf.len().saturating_sub(4);
        while !buf.is_char_boundary(keep) {
            keep += 1;
        }
        buf.drain(..keep);
        return None;
    };
    let body = start + "<CMD>".len();
    let end = body + buf[body..].find("</CMD>")?;
    let msg = buf[body..end].to_string();
    buf.drain(..end + "</CMD>".len());
    Some(msg)
}

/// N3FJP's Call box holds `now` and `call` is to take its place: is that another contact? (Not
/// with an empty box: N3FJP can carry comments forward from the contact just logged)
fn is_another(now: &str, call: &str) -> bool {
    let now = now.trim();
    !now.is_empty() && !now.eq_ignore_ascii_case(call)
}

/// Value of `<NAME>value</NAME>` inside a message.
fn tag<'a>(msg: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{}>", name);
    let close = format!("</{}>", name);
    let i = msg.find(&open)? + open.len();
    let j = i + msg[i..].find(&close)?;
    Some(msg[i..j].trim())
}

fn handle_message(msg: &str, sh: &Shared) {
    let id = msg
        .trim_start()
        .strip_prefix('<')
        .and_then(|s| s.split('>').next())
        .unwrap_or("");
    match id {
        "CHANGEFREQ" => {
            let Some(v) = tag(msg, "VALUE") else { return };
            let hz = v.parse::<f64>().map(|mhz| (mhz * 1_000_000.0).round() as i64);
            match hz {
                Ok(hz) if sh.rig.lock().unwrap().can_tune(hz) => {
                    tune_vfo_a(sh, hz);
                    push_log(&sh.log, format!("<- CHANGEFREQ {} : VFO A -> {} Hz", v, hz));
                }
                _ => push_log(&sh.log, format!("<- CHANGEFREQ {} : ignored (out of range)", v)),
            }
        }
        "CHANGEMODE" => {
            let Some(v) = tag(msg, "VALUE") else { return };
            let freq = sh.rig.lock().unwrap().frequency;
            match k3_mode(v, freq) {
                Some(id) => {
                    sh.rig.lock().unwrap().mode_a = Some(id);
                    let _ = sh.tx.send(SerialCmd::Write(format!("MD{};MD;", id)));
                    push_log(&sh.log, format!("<- CHANGEMODE {} : MD{}", v, id));
                }
                None => push_log(&sh.log, format!("<- CHANGEMODE {} : ignored (unknown mode)", v)),
            }
        }
        "DXSPOT" => {
            if let Some(spot) = spots::parse_spot(msg) {
                push_log(&sh.log, format!("<- DXSPOT {} {} Hz", spot.call, spot.freq_hz));
                sh.spots.add(spot);
            }
        }
        "KEYDOWN" => {
            // F-key pressed in N3FJP's window (SETKEYBOARDSTATE 1); plain keys only
            let key = tag(msg, "KEYCODE").unwrap_or("").to_ascii_uppercase();
            let mods = tag(msg, "MODIFIERKEYS").unwrap_or("None");
            if key.starts_with('F') && mods.eq_ignore_ascii_case("none") {
                push_log(&sh.log, format!("<- KEYDOWN {}", key));
                sh.n3.keys.lock().unwrap().push_back(key);
            }
        }
        "ENTEREVENT" => {
            // A QSO was logged
            push_log(
                &sh.log,
                format!("<- ENTEREVENT {}", tag(msg, "CALL").unwrap_or("")),
            );
            *sh.n3.logged.lock().unwrap() += 1;
            sh.n3.needed.log_changed(tag(msg, "COUNTRY").unwrap_or(""));
        }
        "EDITDELETEEVENT" => sh.n3.needed.log_changed(""),
        "COUNTRYLISTLOOKUPRESPONSE" => {
            let get = |t: &str| tag(msg, t).unwrap_or("");
            sh.n3.needed.got_call(get("CALL"), get("COUNTRY"), get("DXCC"));
        }
        "ATNORESPONSE" => {
            let get = |t: &str| tag(msg, t).unwrap_or("");
            if let Some(new) = sh.n3.needed.got_status(get("COUNTRYWORKED"), get("DXCC"), get("BAND"), get("VALUE")) {
                push_log(&sh.log, format!("<- new country: {new}"));
            }
        }
        "CMD_NOT_FOUND" => {
            if sh.n3.needed.not_found() {
                push_log(&sh.log, "This N3FJP program does not tell which countries are needed".to_string());
            }
        }
        "NEXTSERIALNUMBERRESPONSE" => {
            // Sent on request and after every enter / edit / delete (contest programs)
            if let Some(nr) = tag(msg, "VALUE").and_then(|v| v.trim().parse::<u32>().ok()) {
                push_log(&sh.log, format!("<- next serial {}", nr));
                *sh.n3.next_serial.lock().unwrap() = Some((nr, Instant::now()));
            }
        }
        // A text box changed in N3FJP (SETUPDATESTATE TRUE), or was read
        "UPDATERESPONSE" | "READRESPONSE" => {
            if let Some(control) = tag(msg, "CONTROL") {
                let value = tag(msg, "VALUE").unwrap_or("").trim().to_string();
                sh.n3
                    .fields
                    .lock()
                    .unwrap()
                    .insert(control.to_ascii_uppercase(), (value, Instant::now()));
            }
        }
        "ENTERRESPONSE" => {
            let n = tag(msg, "VALUE")
                .and_then(|v| v.trim().parse::<u32>().ok())
                .unwrap_or(0);
            push_log(&sh.log, format!("<- ENTERRESPONSE {}", n));
            *sh.n3.enter_result.lock().unwrap() = Some((n, Instant::now()));
        }
        // One earlier QSO with the call searched for (none: an empty one); not logged
        "SEARCHRESPONSE" => {
            if let Some(q) = PastQso::parse(msg) {
                if let Some(h) = sh.n3.history.lock().unwrap().as_mut() {
                    if h.call == q.call && !h.qsos.contains(&q) {
                        h.qsos.push(q);
                    }
                }
            }
        }
        "CALLTABEVENT" => {
            let call = tag(msg, "CALL").unwrap_or("?");
            match tag(msg, "BEARING") {
                Some(b) => push_log(&sh.log, format!("<- CALLTABEVENT {} bearing {}", call, b)),
                None => push_log(&sh.log, format!("<- CALLTABEVENT {}", call)),
            }
            *sh.n3.lookup.lock().unwrap() = CallLookup::parse(msg);
        }
        // READBMFRESPONSE (sent on every band / mode / frequency change) and the logging
        // events are not needed here.
        _ => {}
    }
}

/// Tune VFO A. Updates the cached state at once and gives the K3 time to settle if the band changed.
fn tune_vfo_a(sh: &Shared, hz: i64) {
    let old = {
        let mut st = sh.rig.lock().unwrap();
        std::mem::replace(&mut st.frequency, hz)
    };
    let _ = sh.tx.send(SerialCmd::Write(format!("FA{:011};FA;", hz)));
    if band_of_hz(old) != band_of_hz(hz) {
        let _ = sh.tx.send(SerialCmd::Pause(500));
    }
}

/// Hz -> "14.074000" (N3FJP uses MHz).
fn mhz(hz: i64) -> String {
    let hz = hz.max(0);
    format!("{}.{:06}", hz / 1_000_000, hz % 1_000_000)
}

/// K3 mode id -> N3FJP mode name.
fn n3fjp_mode(id: u8) -> &'static str {
    match id {
        1 => "LSB",
        2 => "USB",
        3 | 7 => "CW",
        4 => "FM",
        5 => "AM",
        6 | 9 => "DIG",
        _ => "USB",
    }
}

fn keyboard_state_cmd(on: bool) -> String {
    format!(
        "<CMD><SETKEYBOARDSTATE><VALUE>{}</VALUE></CMD>\r\n",
        if on { 1 } else { 0 }
    )
}

/// The mode name to report for K3 mode `mode`: a double-clicked spot's own name while the
/// K3 is still in that mode, else the plain name. The spot's name is dropped once the K3
/// is in another mode (allowing a few seconds for the K3 to change to it in the first place).
fn log_mode_name(log_mode: &LogMode, mode: u8) -> String {
    let mut lm = log_mode.lock().unwrap();
    if let Some((name, k3, set)) = lm.as_ref() {
        if *k3 == mode {
            return name.clone();
        }
        if set.elapsed() > Duration::from_secs(5) {
            *lm = None;
        }
    }
    n3fjp_mode(mode).to_string()
}

/// Mode name (N3FJP, a spot) -> K3 mode id. "SSB" / "PH" / "SSTV" pick the usual sideband
/// for the frequency (LSB below 10 MHz, but USB on 60 m).
pub fn k3_mode(name: &str, freq_hz: i64) -> Option<u8> {
    let lsb = freq_hz < 10_000_000 && !(5_250_000..=5_450_000).contains(&freq_hz);
    match name.trim().to_ascii_uppercase().as_str() {
        "LSB" => Some(1),
        "USB" => Some(2),
        "SSB" | "PH" | "PHONE" | "SSTV" => Some(if lsb { 1 } else { 2 }),
        "CW" => Some(3),
        "FM" => Some(4),
        "AM" => Some(5),
        "DIG" | "DATA" | "DIGI" | "RTTY" | "FT8" | "FT4" | "PSK" | "PSK31" | "JT65" | "JT9"
        | "JS8" | "OLIVIA" | "MFSK" | "Q65" | "WSPR" | "MSK144" | "FST4" => Some(6),
        _ => None,
    }
}

/// K3 DATA sub-mode (`DTn;`) for a digital mode name: 0 DATA A (sound-card modes such as
/// FT8), 2 FSK D (RTTY), 3 PSK D (PSK31). None: leave the sub-mode alone.
pub fn k3_data_submode(name: &str) -> Option<u8> {
    match name.trim().to_ascii_uppercase().as_str() {
        "FT8" | "FT4" | "JT65" | "JT9" | "JS8" | "Q65" | "WSPR" | "MSK144" | "FST4" | "OLIVIA"
        | "MFSK" => Some(0),
        "RTTY" => Some(2),
        "PSK" | "PSK31" => Some(3),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picked_call_gets_a_clean_entry() {
        let n3 = super::N3fjpLink::new(Default::default());
        assert!(!n3.clear_for("W1AW")); // not connected
        n3.connected.store(true, std::sync::atomic::Ordering::SeqCst);
        n3.update_field("TXTENTRYCALL", "W1AW");
        n3.update_field("TXTENTRYNAMER", "Hiram");
        n3.outbox.lock().unwrap().clear();
        // The same one again: what was typed for it stays
        assert!(!n3.clear_for("w1aw"));
        assert_eq!(n3.field("TXTENTRYNAMER").unwrap().0, "Hiram");
        assert!(n3.outbox.lock().unwrap().is_empty());
        // Another one
        assert!(n3.clear_for("WR9R"));
        assert!(n3.field("TXTENTRYNAMER").is_none());
        n3.send_call("WR9R", "CW", None);
        let sent: Vec<String> = n3.outbox.lock().unwrap().iter().cloned().collect();
        assert!(sent[0].contains("CLEAR") && sent[1].contains("WR9R") && sent[2].contains("CALLTAB"));
    }

    #[test]
    fn comments_go_with_another_call() {
        assert!(super::is_another("W1AW", "WR9R"));
        assert!(!super::is_another("w1aw ", "W1AW"));
        assert!(!super::is_another("", "W1AW"));
    }

    #[test]
    fn splits_messages_including_partial_and_junk() {
        let mut buf = String::from(
            "\r\n<CMD><CHANGEFREQ><VALUE>14.07</VALUE></CMD><CMD><READBMFRESPONSE><BAND>20",
        );
        assert_eq!(next_message(&mut buf).unwrap(), "<CHANGEFREQ><VALUE>14.07</VALUE>");
        assert!(next_message(&mut buf).is_none()); // second one is incomplete
        buf.push_str("</BAND></CMD>");
        assert_eq!(next_message(&mut buf).unwrap(), "<READBMFRESPONSE><BAND>20</BAND>");
        assert!(buf.is_empty());

        let mut junk = String::from("garbage<CM");
        assert!(next_message(&mut junk).is_none());
        junk.push_str("D><CHANGEMODE><VALUE>CW</VALUE></CMD>");
        assert_eq!(next_message(&mut junk).unwrap(), "<CHANGEMODE><VALUE>CW</VALUE>");
    }

    #[test]
    fn reads_past_qso() {
        let msg = "<SEARCHRESPONSE><CALL>F6KOP</CALL><DATE>2026/11/29</DATE>\
            <TIMEON>03:03</TIMEON><BAND>40</BAND><MODE>CW</MODE><MODETEST>CW</MODETEST>";
        let q = PastQso::parse(msg).unwrap();
        assert_eq!(q.call, "F6KOP");
        assert_eq!(q.date, "2026/11/29");
        assert_eq!(q.time, "03:03");
        assert_eq!(q.band, "40");
        assert_eq!(q.mode, "CW");
        // None worked: an empty response
        assert!(PastQso::parse("<SEARCHRESPONSE></SEARCHRESPONSE>").is_none());
    }

    #[test]
    fn reads_call_lookup() {
        let msg = "<CALLTABEVENT><CALL>LA9A</CALL><BAND>10</BAND><MODE>CW</MODE>\
            <MODETEST>CW</MODETEST><COUNTRY>Norway</COUNTRY><DXCC>266</DXCC><PFX>LA9</PFX>\
            <CONT>EU</CONT><CQZ>14</CQZ><ITUZ>18</ITUZ><LAT>61</LAT><LON>9</LON>\
            <BEARING>37</BEARING><LONGPATH>217</LONGPATH><DISTANCE>3,732</DISTANCE>";
        let l = CallLookup::parse(msg).unwrap();
        assert_eq!(l.call, "LA9A");
        assert_eq!(l.country, "Norway");
        assert_eq!(l.cont, "EU");
        assert_eq!(l.bearing, "37");
        assert_eq!(l.long_path, "217");
        assert_eq!(l.distance, "3,732");
        assert_eq!(l.cq_zone, "14");
        assert!(CallLookup::parse("<CALLTABEVENT><BAND>10</BAND>").is_none());
    }

    #[test]
    fn reads_tags_and_formats_mhz() {
        assert_eq!(tag("<CHANGEFREQ><VALUE> 21.446 </VALUE>", "VALUE"), Some("21.446"));
        assert_eq!(tag("<CHANGEFREQ>", "VALUE"), None);
        assert_eq!(mhz(14_074_000), "14.074000");
        assert_eq!(mhz(7_228_020), "7.228020");
        assert_eq!(k3_mode("ssb", 7_200_000), Some(1));
        assert_eq!(k3_mode("PH", 14_200_000), Some(2));
    }
}
