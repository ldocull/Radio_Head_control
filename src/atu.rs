//! ATU-100 antenna tuner with the ESP32 module, over Bluetooth LE.
//!
//! The same link as in WR9R's gpa100_server (https://github.com/ldocull/gpa100_server),
//! GPL-3.0-or-later. The module (https://github.com/ldocull/atu100-esp32) offers the same
//! serial bridge as the GPA100 (service 0xFFE0, characteristic 0xFFE1) and takes the same
//! CI-V frequency frames, so it can set the saved L/C before the radio transmits. Its own
//! commands (STATUS, TUNE, ...) share the characteristic as plain text lines. It advertises
//! as "ATU-100" plus an optional callsign.
//!
//! It has its own thread, scanner and link, so the amp and the tuner come and go without
//! waiting for each other. The module serves one client, and the newest one wins: another
//! program that connects to it (GPA100 Server, the ATU-100 Panel) takes the link from here.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use btleplug::api::{
    Central, CentralEvent, CharPropFlags, Characteristic, Peripheral as _, ScanFilter, WriteType,
};
use btleplug::platform::{Adapter, Peripheral};
use futures::{Stream, StreamExt};
use tokio::sync::{mpsc, watch};
use tokio::time::{interval, sleep, timeout, Instant, MissedTickBehavior};

use crate::amp::{clock, first_adapter, FoundDevice, CHAR_UUID, FREQ_MIN_GAP, SERVICE_UUID};
use crate::civ::{self, AmpRequest};

/// The tuner's link goes through the same states as the amp's
pub use crate::amp::AmpLink as AtuLink;

type Result<T> = std::result::Result<T, String>;

/// Every name the tuner advertises starts with this. The GPA100 advertises
/// the same service, so the name tells the two apart.
const NAME_PREFIX: &str = "ATU";

const SCAN_TIME: Duration = Duration::from_secs(6);
const FIND_TIMEOUT: Duration = Duration::from_secs(12);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Between tries while the tuner can't be found.
const RETRY_DELAY: Duration = Duration::from_secs(5);
/// After a working link drops. The tuner keeps advertising, so it can be had
/// back at once.
const QUICK_RETRY: Duration = Duration::from_millis(500);
/// A link shorter than this counts as a bad one...
const SHORT_LINK: Duration = Duration::from_secs(20);
/// ...and after this many in a row, stop hurrying: another program is
/// probably taking the tuner back each time.
const MAX_SHORT_LINKS: u32 = 3;
/// Ask for STATUS this often, on top of the lines sent on every change.
const REFRESH: Duration = Duration::from_secs(5);
/// With STATUS asked for every [`REFRESH`], silence this long means the link is dead.
const SILENCE: Duration = Duration::from_secs(20);
/// Largest write that fits before any MTU exchange (23 - 3).
const CHUNK: usize = 20;
const MAX_LINE: usize = 512;

/// The tuner's last STATUS line
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AtuStatus {
    /// The tuner itself is answering its ESP32 module
    pub online: bool,
    pub swr: Option<f32>,
    pub power_w: Option<f32>,
    pub l_uh: Option<f32>,
    pub c_pf: Option<f32>,
    pub auto: bool,
    pub bypass: bool,
    pub tuning: bool,
    pub overload: bool,
    pub band: Option<String>,
    /// Bands with a saved L/C setting
    pub saved_bands: Vec<String>,
}

#[derive(Default)]
struct State {
    link: AtuLink,
    status: Option<AtuStatus>,
    sent_hz: Option<u64>,
    devices: Vec<FoundDevice>,
    log: VecDeque<String>,
}

#[derive(Clone, Default)]
struct Shared(Arc<Mutex<State>>);

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn log(&self, msg: impl Into<String>) {
        let mut s = self.lock();
        s.log.push_back(format!("{}  {}", clock(), msg.into()));
        while s.log.len() > 300 {
            s.log.pop_front();
        }
    }
}

/// The buttons
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    /// Starts a tune; it needs a carrier
    Tune,
    Bypass(bool),
    Auto(bool),
}

impl Ask {
    fn line(self) -> &'static str {
        match self {
            Ask::Tune => "TUNE",
            Ask::Bypass(true) => "BYPASS ON",
            Ask::Bypass(false) => "BYPASS OFF",
            Ask::Auto(true) => "AUTO ON",
            Ask::Auto(false) => "AUTO OFF",
        }
    }
}

/// The ATU-100 link, owned by the GUI. The Bluetooth thread starts on first use.
pub struct Atu {
    shared: Shared,
    cmd_tx: Option<mpsc::UnboundedSender<AtuCommand>>,
    rig_tx: watch::Sender<Option<u64>>,
}

impl Default for Atu {
    fn default() -> Self {
        Atu { shared: Shared::default(), cmd_tx: None, rig_tx: watch::channel(None).0 }
    }
}

impl Atu {
    fn send(&mut self, cmd: AtuCommand) {
        // (the thread ends when there is no Bluetooth: a click on Scan or Connect tries again)
        if !self.is_running() {
            let (tx, rx) = mpsc::unbounded_channel();
            let shared = self.shared.clone();
            let rig_rx = self.rig_tx.subscribe();
            let started = std::thread::Builder::new().name("atu100-ble".into()).spawn(move || {
                match tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build() {
                    Ok(rt) => rt.block_on(run(shared, rig_rx, rx)),
                    Err(e) => shared.log(format!("Bluetooth thread failed to start: {}", e)),
                }
            });
            if started.is_err() {
                self.shared.log("Bluetooth thread failed to start");
                return;
            }
            self.cmd_tx = Some(tx);
        }
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(cmd);
        }
    }

    fn is_running(&self) -> bool {
        self.cmd_tx.as_ref().is_some_and(|tx| !tx.is_closed())
    }

    /// Look for tuners for about 6 s (see devices())
    pub fn scan(&mut self) {
        self.send(AtuCommand::Scan);
    }

    /// Connect to the tuner at this Bluetooth address, and keep reconnecting to it
    pub fn connect(&mut self, address: &str) {
        self.send(AtuCommand::Connect(address.to_string()));
    }

    pub fn disconnect(&mut self) {
        if self.is_running() {
            self.send(AtuCommand::Disconnect);
        }
    }

    pub fn ask(&mut self, ask: Ask) {
        if self.is_running() {
            self.send(AtuCommand::Send(ask.line()));
        }
    }

    /// Call every frame: the frequency the radio transmits on (None: not connected)
    pub fn feed(&self, tx_hz: Option<i64>) {
        let hz = tuner_hz(*self.rig_tx.borrow(), tx_hz);
        self.rig_tx.send_if_modified(|cur| std::mem::replace(cur, hz) != hz);
    }

    pub fn link(&self) -> AtuLink {
        self.shared.lock().link.clone()
    }

    pub fn status(&self) -> Option<AtuStatus> {
        self.shared.lock().status.clone()
    }

    /// Connected, and the tuner answers its module
    pub fn is_ready(&self) -> bool {
        let s = self.shared.lock();
        matches!(s.link, AtuLink::Connected(_)) && s.status.as_ref().is_some_and(|t| t.online)
    }

    pub fn devices(&self) -> Vec<FoundDevice> {
        self.shared.lock().devices.clone()
    }

    pub fn log_lines(&self) -> Vec<String> {
        self.shared.lock().log.iter().cloned().collect()
    }

    pub fn clear_log(&self) {
        self.shared.lock().log.clear();
    }

    /// One line for the status display
    pub fn status_text(&self) -> String {
        let s = self.shared.lock();
        match &s.link {
            AtuLink::Idle => "Not connected".to_string(),
            AtuLink::NoAdapter(e) => format!("No Bluetooth: {}", e),
            AtuLink::Scanning => "Scanning...".to_string(),
            AtuLink::Connecting(a) => format!("Connecting to {}...", a),
            AtuLink::Retrying(a) => format!("Lost {}, retrying...", a),
            AtuLink::Connected(a) => match (&s.status, s.sent_hz) {
                (None, _) => format!("Connected to {}, waiting for its status", a),
                (Some(t), _) if !t.online => "The module is connected, but the tuner itself does not answer it".to_string(),
                (_, Some(hz)) => format!("Linked to {}, sent {:.3} MHz", a, hz as f64 / 1e6),
                (_, None) => format!("Linked to {}", a),
            },
        }
    }
}

impl Drop for Atu {
    fn drop(&mut self) {
        // Closing the channel ends the Bluetooth thread (and its connection)
        self.cmd_tx = None;
    }
}

/// What the tuner is told. It covers 160 to 6 m: above that it stays where it was.
fn tuner_hz(last: Option<u64>, tx_hz: Option<i64>) -> Option<u64> {
    if tx_hz.is_some_and(|f| f > crate::comms::TOP_OF_6M_HZ) {
        last
    } else {
        tx_hz.filter(|&f| f > 0).map(|f| f as u64)
    }
}

enum AtuCommand {
    Scan,
    Connect(String),
    Disconnect,
    /// A text command for the tuner, e.g. `TUNE`.
    Send(&'static str),
}

/// Whether an advertised name is the tuner's (and so not the amp's).
pub fn is_tuner_name(name: Option<&str>) -> bool {
    name.is_some_and(|n| n.get(..NAME_PREFIX.len()).is_some_and(|p| p.eq_ignore_ascii_case(NAME_PREFIX)))
}

/// What the tuner sends: CI-V frames (`FE ... FD`) and text lines, mixed.
#[derive(Debug, PartialEq, Eq)]
enum Item {
    Frame(Vec<u8>),
    Line(String),
}

/// Splits the notification byte stream into frames and lines, either of which
/// may be spread over several notifications.
#[derive(Default)]
struct Splitter {
    buf: Vec<u8>,
}

impl Splitter {
    fn push(&mut self, data: &[u8]) -> Vec<Item> {
        let mut out = Vec::new();
        for &b in data {
            let in_frame = self.buf.first() == Some(&civ::PREAMBLE);
            if in_frame {
                self.buf.push(b);
                if b == civ::EOM {
                    out.push(Item::Frame(std::mem::take(&mut self.buf)));
                }
            } else if b == civ::PREAMBLE {
                // Text never contains this byte: an unfinished line is lost.
                self.buf.clear();
                self.buf.push(b);
            } else if b == b'\n' || b == b'\r' {
                let line = std::mem::take(&mut self.buf);
                if !line.is_empty() {
                    out.push(Item::Line(String::from_utf8_lossy(&line).trim().to_owned()));
                }
            } else {
                self.buf.push(b);
            }
            if self.buf.len() > MAX_LINE {
                self.buf.clear();
            }
        }
        out
    }
}

/// Reads a `STATUS key=value ...` line; unknown keys are ignored.
fn parse_status(line: &str) -> Option<AtuStatus> {
    let rest = line.strip_prefix("STATUS ")?;
    let mut st = AtuStatus::default();
    for (key, value) in rest.split_whitespace().filter_map(|kv| kv.split_once('=')) {
        let on = value == "1";
        match key {
            "tuner" => st.online = on,
            "swr" => st.swr = value.parse().ok(),
            "power" => st.power_w = value.parse().ok(),
            "l_uh" => st.l_uh = value.parse().ok(),
            "c_pf" => st.c_pf = value.parse().ok(),
            "auto" => st.auto = on,
            "bypass" => st.bypass = on,
            "tuning" => st.tuning = on,
            "overload" => st.overload = on,
            "band" => st.band = (value != "none").then(|| value.to_owned()),
            "saved" => {
                st.saved_bands =
                    value.split(',').filter(|b| !b.is_empty() && *b != "none").map(str::to_owned).collect();
            }
            _ => {}
        }
    }
    Some(st)
}

fn err(e: btleplug::Error) -> String {
    e.to_string()
}

enum LinkEvent {
    Data(Vec<u8>),
    Down(&'static str),
}

/// The open link, as far as [`session`] is concerned. A trait so the tests can
/// stand in for the tuner.
trait Port {
    fn write(&self, data: &[u8]) -> impl Future<Output = Result<()>> + Send;
    fn is_connected(&self) -> impl Future<Output = bool> + Send;
}

struct BlePort {
    peripheral: Peripheral,
    ch: Characteristic,
}

impl Port for BlePort {
    async fn write(&self, data: &[u8]) -> Result<()> {
        let kind = if self.ch.properties.contains(CharPropFlags::WRITE_WITHOUT_RESPONSE) {
            WriteType::WithoutResponse
        } else {
            WriteType::WithResponse
        };
        for part in data.chunks(CHUNK) {
            timeout(WRITE_TIMEOUT, self.peripheral.write(&self.ch, part, kind))
                .await
                .map_err(|_| "write timed out")?
                .map_err(err)?;
        }
        Ok(())
    }

    async fn is_connected(&self) -> bool {
        self.peripheral.is_connected().await.unwrap_or(false)
    }
}

enum SessionEnd {
    Lost(String),
    UserDisconnect,
    Switch(String),
    Shutdown,
}

async fn send_line(port: &impl Port, line: &str) -> Result<()> {
    port.write(format!("{line}\n").as_bytes()).await
}

async fn send_freq(port: &impl Port, shared: &Shared, hz: u64) -> Result<()> {
    port.write(&civ::frequency_frame(civ::CONTROLLER_ADDR, hz)).await?;
    shared.lock().sent_hz = Some(hz);
    Ok(())
}

fn on_line(line: &str, shared: &Shared) {
    if let Some(status) = parse_status(line) {
        let was_online = {
            let mut s = shared.lock();
            let was = s.status.as_ref().map(|t| t.online);
            s.status = Some(status.clone());
            was
        };
        if was_online != Some(status.online) {
            shared.log(if status.online {
                "the tuner is talking to its Bluetooth module"
            } else {
                "the Bluetooth module is up, but the tuner itself is not answering it"
            });
        }
    } else if line != "OK" && !line.starts_with("OK ") {
        // Errors, and the greeting that says how the module last restarted.
        shared.log(format!("tuner: {line}"));
    }
}

/// One open link, until it drops or the GUI ends it.
async fn session<P: Port>(
    port: &P,
    events: impl Stream<Item = LinkEvent>,
    shared: &Shared,
    rig: &mut watch::Receiver<Option<u64>>,
    cmds: &mut mpsc::UnboundedReceiver<AtuCommand>,
) -> Result<SessionEnd> {
    let mut events = std::pin::pin!(events);
    let mut splitter = Splitter::default();
    let mut refresh = interval(REFRESH);
    refresh.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut health = interval(Duration::from_secs(1));
    health.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // Windows now and then says "not connected" for a moment: count seconds.
    let mut not_connected = 0;
    let mut last_heard = Instant::now();

    send_line(port, "WATCH ON").await?;
    // Tell it where the radio is straight away.
    let mut last_hz = *rig.borrow_and_update();
    let mut last_sent_at = Instant::now();
    if let Some(hz) = last_hz {
        send_freq(port, shared, hz).await?;
    }
    // Catches the last frequency of a tune that was held back by FREQ_MIN_GAP
    let mut freq_tick = interval(FREQ_MIN_GAP);
    freq_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            ev = events.next() => {
                let data = match ev {
                    None => return Ok(SessionEnd::Lost("notifications stopped".into())),
                    Some(LinkEvent::Down(why)) => return Ok(SessionEnd::Lost(why.into())),
                    Some(LinkEvent::Data(data)) => data,
                };
                last_heard = Instant::now();
                for item in splitter.push(&data) {
                    match item {
                        Item::Line(line) => on_line(&line, shared),
                        // The tuner asks every few seconds. It saves new tunes only
                        // while it keeps hearing the frequency.
                        Item::Frame(frame) => {
                            let hz = *rig.borrow();
                            if let (AmpRequest::ReadFrequency { .. }, Some(hz)) = (civ::parse_request(&frame), hz) {
                                send_freq(port, shared, hz).await?;
                                (last_hz, last_sent_at) = (Some(hz), Instant::now());
                            }
                        }
                    }
                }
            }
            changed = rig.changed() => {
                if changed.is_err() {
                    return Ok(SessionEnd::Shutdown);
                }
                let hz = *rig.borrow_and_update();
                if let Some(hz) = crate::amp::send_freq(hz, &mut last_hz, &mut last_sent_at) {
                    send_freq(port, shared, hz).await?;
                }
            }
            _ = freq_tick.tick() => {
                let hz = *rig.borrow();
                if let Some(hz) = crate::amp::send_freq(hz, &mut last_hz, &mut last_sent_at) {
                    send_freq(port, shared, hz).await?;
                }
            }
            _ = refresh.tick() => send_line(port, "STATUS").await?,
            _ = health.tick() => {
                not_connected = if port.is_connected().await { 0 } else { not_connected + 1 };
                if not_connected >= 3 {
                    return Ok(SessionEnd::Lost("not connected for 3 s".into()));
                }
                if last_heard.elapsed() > SILENCE {
                    return Ok(SessionEnd::Lost(format!("nothing heard for {} s", SILENCE.as_secs())));
                }
            }
            cmd = cmds.recv() => match cmd {
                None => return Ok(SessionEnd::Shutdown),
                Some(AtuCommand::Disconnect) => return Ok(SessionEnd::UserDisconnect),
                Some(AtuCommand::Connect(addr)) => return Ok(SessionEnd::Switch(addr)),
                Some(AtuCommand::Send(line)) => {
                    shared.log(format!("sent to the tuner: {line}"));
                    send_line(port, line).await?;
                }
                Some(AtuCommand::Scan) => shared.log("disconnect the tuner before scanning"),
            },
        }
    }
}

async fn scan(central: &Adapter, shared: &Shared) -> Result<()> {
    shared.lock().link = AtuLink::Scanning;
    central.start_scan(ScanFilter::default()).await.map_err(err)?;
    sleep(SCAN_TIME).await;
    let _ = central.stop_scan().await;
    let mut found = Vec::new();
    for p in central.peripherals().await.map_err(err)? {
        if let Ok(Some(props)) = p.properties().await {
            if is_tuner_name(props.local_name.as_deref()) {
                found.push(FoundDevice {
                    address: props.address.to_string(),
                    name: props.local_name,
                    rssi: props.rssi,
                    likely_amp: false,
                });
            }
        }
    }
    found.sort_by_key(|d| -i32::from(d.rssi.unwrap_or(-127)));
    shared.log(match found.len() {
        0 => "no ATU-100 found over Bluetooth (is it on, with the Bluetooth firmware?)".to_owned(),
        n => format!("scan found {n} ATU-100 tuner(s)"),
    });
    shared.lock().devices = found;
    Ok(())
}

async fn find(central: &Adapter, address: &str) -> Result<Peripheral> {
    central.start_scan(ScanFilter::default()).await.map_err(err)?;
    let deadline = Instant::now() + FIND_TIMEOUT;
    loop {
        for p in central.peripherals().await.map_err(err)? {
            if p.address().to_string().eq_ignore_ascii_case(address) {
                return Ok(p);
            }
        }
        if Instant::now() >= deadline {
            return Err(format!("{} not seen (is the tuner on, with the Bluetooth firmware?)", address));
        }
        sleep(Duration::from_millis(500)).await;
    }
}

async fn open(p: &Peripheral) -> Result<Characteristic> {
    timeout(CONNECT_TIMEOUT, async {
        p.connect().await.map_err(err)?;
        p.discover_services().await.map_err(err)?;
        let ch = p
            .characteristics()
            .into_iter()
            .find(|c| c.uuid == CHAR_UUID && c.service_uuid == SERVICE_UUID)
            .ok_or("FFE0/FFE1 serial service not found: is this an ATU-100?")?;
        Ok(ch)
    })
    .await
    .map_err(|_| "connect timed out")?
}

/// Connects and runs one session. `known` is the tuner found last time: it is
/// tried first, without a scan, and kept for the next time.
/// Also returns how long the link was up, if it came up.
async fn link(
    central: &Adapter,
    address: &str,
    known: &mut Option<Peripheral>,
    shared: &Shared,
    rig: &mut watch::Receiver<Option<u64>>,
    cmds: &mut mpsc::UnboundedReceiver<AtuCommand>,
) -> (SessionEnd, Option<Duration>) {
    let connecting = async {
        if let Some(p) = known.as_ref() {
            if let Ok(ch) = open(p).await {
                return Ok((p.clone(), ch));
            }
        }
        *known = None;
        let found = find(central, address).await;
        let _ = central.stop_scan().await;
        let p = known.insert(found?);
        let ch = open(p).await?;
        Ok::<_, String>((p.clone(), ch))
    };
    // Finding it can take a while; don't make the Disconnect button wait.
    let connected = tokio::select! {
        r = connecting => r.map_err(SessionEnd::Lost),
        end = interrupted(shared, cmds) => Err(end),
    };
    let (peripheral, ch) = match connected {
        Ok(c) => c,
        Err(end) => {
            let _ = central.stop_scan().await;
            if let Some(p) = known.as_ref() {
                let _ = p.disconnect().await;
            }
            return (end, None);
        }
    };

    let since = Instant::now();
    let port = BlePort { peripheral, ch };
    let result = async {
        let p = &port.peripheral;
        // Listen before subscribing, so the greeting isn't missed.
        let notes = p.notifications().await.map_err(err)?;
        let central_events = central.events().await.map_err(err)?;
        timeout(CONNECT_TIMEOUT, p.subscribe(&port.ch))
            .await
            .map_err(|_| "subscribe timed out")?
            .map_err(err)?;
        let id = p.id();
        let notes = notes.filter_map(|n| async move { (n.uuid == CHAR_UUID).then_some(LinkEvent::Data(n.value)) });
        let drops = central_events.filter_map(move |ev| {
            let ours = matches!(ev, CentralEvent::DeviceDisconnected(d) if d == id);
            async move { ours.then_some(LinkEvent::Down("the system reported a disconnect")) }
        });
        // The merged stream ends only when both do, so mark the end of the notes.
        let notes = notes.chain(futures::stream::iter([LinkEvent::Down("notifications stopped")]));
        shared.log(format!("connected to tuner {address}"));
        shared.lock().link = AtuLink::Connected(address.to_owned());
        session(&port, futures::stream::select(notes, drops), shared, rig, cmds).await
    }
    .await;
    let _ = timeout(WRITE_TIMEOUT, port.peripheral.disconnect()).await;
    (result.unwrap_or_else(SessionEnd::Lost), Some(since.elapsed()))
}

/// Handles GUI commands while there is no link; returns when one ends the attempt.
async fn interrupted(shared: &Shared, cmds: &mut mpsc::UnboundedReceiver<AtuCommand>) -> SessionEnd {
    loop {
        match cmds.recv().await {
            None => return SessionEnd::Shutdown,
            Some(AtuCommand::Disconnect) => return SessionEnd::UserDisconnect,
            Some(AtuCommand::Connect(addr)) => return SessionEnd::Switch(addr),
            Some(AtuCommand::Send(line)) => shared.log(format!("{line} not sent: the tuner is not connected")),
            Some(AtuCommand::Scan) => shared.log("disconnect the tuner before scanning"),
        }
    }
}

/// How long to wait before the next try, and the new count of short links in a row.
fn retry_delay(up: Option<Duration>, short_links: u32) -> (Duration, u32) {
    match up {
        None => (RETRY_DELAY, short_links),
        Some(up) if up >= SHORT_LINK => (QUICK_RETRY, 0),
        Some(_) if short_links + 1 < MAX_SHORT_LINKS => (QUICK_RETRY, short_links + 1),
        Some(_) => (RETRY_DELAY, short_links + 1),
    }
}

/// Owns the tuner's Bluetooth link until the command channel closes.
async fn run(
    shared: Shared,
    mut rig: watch::Receiver<Option<u64>>,
    mut cmds: mpsc::UnboundedReceiver<AtuCommand>,
) {
    let central = match first_adapter().await {
        Ok(c) => c,
        Err(e) => {
            shared.log(e.clone());
            shared.lock().link = AtuLink::NoAdapter(e);
            return;
        }
    };
    let mut target = None::<String>;
    let mut known: Option<Peripheral> = None;
    let mut short_links = 0;
    // The last failure, so a tuner that is switched off is logged once.
    let mut last_error = String::new();

    loop {
        let Some(addr) = target.clone() else {
            shared.lock().link = AtuLink::Idle;
            match cmds.recv().await {
                None => return,
                Some(AtuCommand::Scan) => {
                    if let Err(e) = scan(&central, &shared).await {
                        shared.log(format!("scan failed: {}", e));
                    }
                }
                Some(AtuCommand::Connect(a)) => target = Some(a),
                Some(AtuCommand::Disconnect | AtuCommand::Send(_)) => {}
            }
            continue;
        };

        shared.lock().link = AtuLink::Connecting(addr.clone());
        let (end, up) = link(&central, &addr, &mut known, &shared, &mut rig, &mut cmds).await;
        {
            let mut s = shared.lock();
            s.status = None;
            s.sent_hz = None;
        }
        let end = match end {
            SessionEnd::Lost(why) => {
                match up {
                    Some(up) => {
                        shared.log(format!("tuner link lost after {} s ({why})", up.as_secs()));
                        last_error.clear();
                    }
                    None if why != last_error => {
                        shared.log(format!("tuner connect failed: {why}; still trying"));
                        last_error = why;
                    }
                    None => {}
                }
                let delay;
                (delay, short_links) = retry_delay(up, short_links);
                if up.is_some() && short_links == MAX_SHORT_LINKS {
                    shared.log(
                        "the tuner link keeps dropping: the signal is weak, or another program \
                         (the ATU-100 Panel over Bluetooth) is also connecting to the tuner",
                    );
                }
                shared.lock().link = AtuLink::Retrying(addr.clone());
                tokio::select! {
                    _ = sleep(delay) => continue,
                    end = interrupted(&shared, &mut cmds) => end,
                }
            }
            end => end,
        };
        short_links = 0;
        last_error.clear();
        match end {
            SessionEnd::Shutdown => return,
            SessionEnd::UserDisconnect => {
                shared.log("tuner disconnected");
                target = None;
            }
            SessionEnd::Switch(a) => {
                if !a.eq_ignore_ascii_case(&addr) {
                    known = None;
                }
                target = Some(a);
            }
            SessionEnd::Lost(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const POLL: [u8; 6] = [0xFE, 0xFE, 0xA4, 0xE0, 0x03, 0xFD];

    #[test]
    fn stays_on_hf_when_the_radio_goes_to_2m() {
        assert_eq!(tuner_hz(None, Some(7_074_000)), Some(7_074_000));
        assert_eq!(tuner_hz(Some(50_125_000), Some(144_200_000)), Some(50_125_000));
        assert_eq!(tuner_hz(Some(7_074_000), None), None);
    }

    #[test]
    fn tuner_names() {
        assert!(is_tuner_name(Some("ATU-100 WR9R")));
        assert!(is_tuner_name(Some("ATU-100")));
        assert!(!is_tuner_name(Some("XG_GPA100")));
        assert!(!is_tuner_name(Some("AT")));
        assert!(!is_tuner_name(None)); // the amp may advertise no name
    }

    #[test]
    fn splits_text_and_frames() {
        let mut s = Splitter::default();
        assert_eq!(s.push(b"STATUS modu"), []);
        assert_eq!(s.push(b"le=1\r\n"), [Item::Line("STATUS module=1".into())]);
        let mut data = POLL.to_vec();
        data.extend_from_slice(b"OK\r\n");
        assert_eq!(s.push(&data[..3]), []);
        assert_eq!(s.push(&data[3..]), [Item::Frame(POLL.to_vec()), Item::Line("OK".into())]);
        assert_eq!(s.push(&[b'x'; MAX_LINE + 1]), []);
        assert!(s.buf.is_empty());
    }

    #[test]
    fn status_lines() {
        let s = parse_status(
            "STATUS module=1 tuner=1 swr=1.25 power=12.3 l_uh=1.20 c_pf=100 ind=5 cap=12 sw=1 auto=1 bypass=0 \
             tuning=0 overload=0 freq=14074000 band=20m saved=40m,20m tx=0",
        )
        .unwrap();
        assert!(s.online && s.auto && !s.bypass && !s.overload);
        assert_eq!((s.swr, s.power_w, s.l_uh, s.c_pf), (Some(1.25), Some(12.3), Some(1.2), Some(100.0)));
        assert_eq!(s.band.as_deref(), Some("20m"));
        assert_eq!(s.saved_bands, ["40m", "20m"]);

        let s = parse_status("STATUS module=1 tuner=0 freq=0 band=none saved=none tx=0").unwrap();
        assert_eq!(s, AtuStatus::default());
        assert_eq!(parse_status("OK"), None);
    }

    #[test]
    fn hurries_back_unless_the_link_keeps_dropping() {
        let short = Some(Duration::from_secs(2));
        assert_eq!(retry_delay(None, 0), (RETRY_DELAY, 0));
        assert_eq!(retry_delay(short, 0), (QUICK_RETRY, 1));
        assert_eq!(retry_delay(short, 1), (QUICK_RETRY, 2));
        assert_eq!(retry_delay(short, 2), (RETRY_DELAY, 3));
        assert_eq!(retry_delay(Some(Duration::from_secs(90)), 5), (QUICK_RETRY, 0));
    }

    /// Records what is written, in place of the tuner.
    #[derive(Default)]
    struct FakeTuner(Mutex<Vec<Vec<u8>>>);

    impl FakeTuner {
        /// Everything written since the last call, STATUS requests aside.
        fn take(&self) -> Vec<Vec<u8>> {
            let mut w = std::mem::take(&mut *self.0.lock().unwrap());
            w.retain(|d| d != b"STATUS\n");
            w
        }
    }

    impl Port for FakeTuner {
        async fn write(&self, data: &[u8]) -> Result<()> {
            self.0.lock().unwrap().push(data.to_vec());
            Ok(())
        }
        async fn is_connected(&self) -> bool {
            true
        }
    }

    fn frame(hz: u64) -> Vec<u8> {
        civ::frequency_frame(0xE0, hz)
    }

    #[tokio::test(start_paused = true)]
    async fn follows_the_radio_and_carries_commands() {
        let port = FakeTuner::default();
        let shared = Shared::default();
        let (rig_tx, mut rig) = watch::channel(Some(7_074_000));
        let (cmd_tx, mut cmds) = mpsc::unbounded_channel();
        let (ev_tx, ev_rx) = futures::channel::mpsc::unbounded();
        let pause = || sleep(Duration::from_millis(10));

        let script = async {
            pause().await;
            assert_eq!(port.take(), [b"WATCH ON\n".to_vec(), frame(7_074_000)]);
            // A band change goes out at once
            rig_tx.send_replace(Some(14_074_000));
            pause().await;
            assert_eq!(port.take(), [frame(14_074_000)]);
            // ...but tuning within the band is paced, and ends on the last frequency.
            rig_tx.send_replace(Some(14_075_000));
            pause().await;
            rig_tx.send_replace(Some(14_076_000));
            pause().await;
            assert!(port.take().is_empty());
            sleep(FREQ_MIN_GAP * 2).await;
            assert_eq!(port.take(), [frame(14_076_000)]);
            // The tuner's own poll is answered, except while the radio is unknown.
            ev_tx.unbounded_send(LinkEvent::Data(POLL.to_vec())).unwrap();
            pause().await;
            assert_eq!(port.take(), [frame(14_076_000)]);
            rig_tx.send_replace(None);
            ev_tx.unbounded_send(LinkEvent::Data(POLL.to_vec())).unwrap();
            pause().await;
            assert!(port.take().is_empty());
            // Status reaches the panel, commands reach the tuner.
            ev_tx.unbounded_send(LinkEvent::Data(b"STATUS module=1 tuner=1 swr=1.10\r\n".to_vec())).unwrap();
            cmd_tx.send(AtuCommand::Send(Ask::Tune.line())).unwrap();
            pause().await;
            assert_eq!(shared.lock().status.as_ref().unwrap().swr, Some(1.1));
            assert_eq!(port.take(), [b"TUNE\n".to_vec()]);
            ev_tx.unbounded_send(LinkEvent::Down("gone")).unwrap();
        };
        let (end, ()) = tokio::join!(session(&port, ev_rx, &shared, &mut rig, &mut cmds), script);
        assert!(matches!(end.unwrap(), SessionEnd::Lost(why) if why == "gone"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_link_is_given_up() {
        let shared = Shared::default();
        let (_rig_tx, mut rig) = watch::channel(None);
        let (_cmd_tx, mut cmds) = mpsc::unbounded_channel();
        let started = Instant::now();
        let end = session(&FakeTuner::default(), futures::stream::pending(), &shared, &mut rig, &mut cmds).await;
        assert!(matches!(end.unwrap(), SessionEnd::Lost(_)));
        assert!(started.elapsed() < SILENCE + Duration::from_secs(3));
    }
}
