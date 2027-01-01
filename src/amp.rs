//! Xiegu GPA100 amplifier over Bluetooth LE.
//!
//! Adapted from WR9R's gpa100_server (https://github.com/ldocull/gpa100_server),
//! GPL-3.0-or-later. The amp is a BLE peripheral with a serial bridge (service 0xFFE0,
//! characteristic 0xFFE1, notify + write). This app connects to it as the central,
//! answers as an Icom IC-705 on CI-V (see civ.rs), and sends VFO A's frequency so the
//! amp follows the band. Optionally it also sends the TX state (PTT over Bluetooth).
//!
//! The amp takes one Bluetooth connection at a time and stops advertising while
//! connected: GPA100-Server, an IC-705 or a phone app must let go of it first.

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use btleplug::api::bleuuid::uuid_from_u16;
use btleplug::api::{
    Central, CentralEvent, CharPropFlags, Characteristic, Manager as _, Peripheral as _,
    ScanFilter, ValueNotification, WriteType,
};
use btleplug::platform::{Adapter, Manager, Peripheral};
use futures::{Stream, StreamExt};
use tokio::sync::{mpsc, watch};
use tokio::time::{interval, sleep, timeout, Instant};
use uuid::Uuid;

use crate::civ::{self, AmpRequest, FrameParser};

pub(crate) const SERVICE_UUID: Uuid = uuid_from_u16(0xFFE0);
pub(crate) const CHAR_UUID: Uuid = uuid_from_u16(0xFFE1);

const SCAN_TIME: Duration = Duration::from_secs(6);
const FIND_TIMEOUT: Duration = Duration::from_secs(12);
const RETRY_DELAY: Duration = Duration::from_secs(5);
/// While tuning within a band, the frequency goes to the amp at most this often (a new
/// band goes at once)
pub(crate) const FREQ_MIN_GAP: Duration = Duration::from_millis(500);

/// What the radio is doing: VFO A (Hz) and whether it is transmitting.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct RigFeed {
    freq_hz: Option<u64>,
    ptt: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum AmpLink {
    #[default]
    Idle,
    NoAdapter(String),
    Scanning,
    Connecting(String),
    Connected(String),
    Retrying(String),
}

#[derive(Debug, Clone)]
pub struct FoundDevice {
    pub address: String,
    pub name: Option<String>,
    pub rssi: Option<i16>,
    /// Advertises the FFE0 serial service, or is named like a GPA100
    pub likely_amp: bool,
}

#[derive(Default)]
struct Status {
    link: AmpLink,
    /// The amp has sent something since it was connected: the link works both ways
    heard: bool,
    last_sent_hz: Option<u64>,
    devices: Vec<FoundDevice>,
    log: VecDeque<String>,
}

#[derive(Clone, Default)]
struct Shared(Arc<Mutex<Status>>);

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Status> {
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

/// UTC wall-clock time as HH:MM:SSZ
pub(crate) fn clock() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{:02}:{:02}:{:02}Z", (secs / 3600) % 24, (secs / 60) % 60, secs % 60)
}

enum AmpCommand {
    Scan,
    Connect(String),
    Disconnect,
    ReportPtt(bool),
}

enum SessionEnd {
    Lost,
    UserDisconnect,
    Switch(String),
    Shutdown,
}

/// The GPA100 link, owned by the GUI. The Bluetooth thread starts on first use.
pub struct Amp {
    shared: Shared,
    cmd_tx: Option<mpsc::UnboundedSender<AmpCommand>>,
    rig_tx: watch::Sender<RigFeed>,
    report_ptt: bool,
}

impl Amp {
    pub fn new(report_ptt: bool) -> Self {
        let (rig_tx, _) = watch::channel(RigFeed::default());
        Amp {
            shared: Shared::default(),
            cmd_tx: None,
            rig_tx,
            report_ptt,
        }
    }

    fn send(&mut self, cmd: AmpCommand) {
        if self.cmd_tx.is_none() {
            let (tx, rx) = mpsc::unbounded_channel();
            let shared = self.shared.clone();
            let rig_rx = self.rig_tx.subscribe();
            let report_ptt = self.report_ptt;
            let started = std::thread::Builder::new()
                .name("gpa100-ble".into())
                .spawn(move || {
                    let rt = match tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(1)
                        .enable_all()
                        .build()
                    {
                        Ok(rt) => rt,
                        Err(e) => {
                            shared.log(format!("Bluetooth thread failed to start: {}", e));
                            return;
                        }
                    };
                    rt.block_on(run(report_ptt, shared, rig_rx, rx));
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

    /// Look for Bluetooth devices for about 6 s (see devices())
    pub fn scan(&mut self) {
        self.send(AmpCommand::Scan);
    }

    /// Connect to the amp at this Bluetooth address, and keep reconnecting to it
    pub fn connect(&mut self, address: &str) {
        self.send(AmpCommand::Connect(address.to_string()));
    }

    pub fn disconnect(&mut self) {
        if self.cmd_tx.is_some() {
            self.send(AmpCommand::Disconnect);
        }
    }

    /// Send the TX state to the amp (PTT over Bluetooth)
    pub fn set_report_ptt(&mut self, on: bool) {
        self.report_ptt = on;
        if self.cmd_tx.is_some() {
            self.send(AmpCommand::ReportPtt(on));
        }
    }

    /// Call every frame: VFO A (Hz, None when the radio is not connected), the frequency of
    /// the VFO that transmits, and TX
    pub fn feed(&self, freq_hz: Option<i64>, tx_hz: Option<i64>, tx: bool) {
        let feed = rig_feed(*self.rig_tx.borrow(), freq_hz, tx_hz, tx);
        self.rig_tx.send_if_modified(|cur| {
            if *cur == feed {
                false
            } else {
                *cur = feed;
                true
            }
        });
    }

    pub fn link(&self) -> AmpLink {
        self.shared.lock().link.clone()
    }

    /// Connected, and the amp has been heard from. (Not only its pairing handshake counts: it
    /// was seen to follow the band without ever completing that.)
    pub fn is_ready(&self) -> bool {
        let s = self.shared.lock();
        matches!(s.link, AmpLink::Connected(_)) && s.heard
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
            AmpLink::Idle => "Not connected".to_string(),
            AmpLink::NoAdapter(e) => format!("No Bluetooth: {}", e),
            AmpLink::Scanning => "Scanning...".to_string(),
            AmpLink::Connecting(a) => format!("Connecting to {}...", a),
            AmpLink::Retrying(a) => format!("Lost {}, retrying...", a),
            AmpLink::Connected(a) => {
                let band = s
                    .last_sent_hz
                    .and_then(|hz| crate::rigctl::band_of_hz(hz as i64))
                    .and_then(|b| crate::comms::band_name_of(Some(b)));
                match (s.heard, band) {
                    (false, Some(b)) => format!("Connected to {}, sending band {} (the amp has not answered yet)", a, b),
                    (false, None) => format!("Connected to {} (the amp has not answered yet)", a),
                    (true, Some(b)) => format!("Linked to {}, band {}", a, b),
                    (true, None) => format!("Linked to {}", a),
                }
            }
        }
    }
}

impl Drop for Amp {
    fn drop(&mut self) {
        // Closing the channel ends the Bluetooth thread (and its connection)
        self.cmd_tx = None;
    }
}

pub(crate) async fn first_adapter() -> Result<Adapter, String> {
    let manager = Manager::new()
        .await
        .map_err(|e| format!("Bluetooth is unavailable ({})", e))?;
    manager
        .adapters()
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .next()
        .ok_or_else(|| "no Bluetooth adapter found".to_string())
}

async fn describe(p: &Peripheral) -> Option<FoundDevice> {
    let props = p.properties().await.ok().flatten()?;
    let name = props.local_name.clone();
    // The ATU-100 offers the same service, but it has its own link (atu.rs)
    if crate::atu::is_tuner_name(name.as_deref()) {
        return None;
    }
    let named_like_amp = name
        .as_deref()
        .map_or(false, |n| n.to_ascii_uppercase().contains("GPA") || n.starts_with("XG"));
    Some(FoundDevice {
        address: props.address.to_string(),
        likely_amp: props.services.contains(&SERVICE_UUID) || named_like_amp,
        name,
        rssi: props.rssi,
    })
}

async fn scan(central: &Adapter, shared: &Shared) -> Result<(), String> {
    shared.lock().link = AmpLink::Scanning;
    central
        .start_scan(ScanFilter::default())
        .await
        .map_err(|e| e.to_string())?;
    sleep(SCAN_TIME).await;
    let _ = central.stop_scan().await;
    let mut found = Vec::new();
    for p in central.peripherals().await.map_err(|e| e.to_string())? {
        if let Some(d) = describe(&p).await {
            if d.likely_amp || d.name.is_some() {
                found.push(d);
            }
        }
    }
    found.sort_by_key(|d| (!d.likely_amp, -i32::from(d.rssi.unwrap_or(-127))));
    let likely = found.iter().filter(|d| d.likely_amp).count();
    shared.log(format!(
        "scan found {} named devices, {} likely GPA100",
        found.len(),
        likely
    ));
    let mut s = shared.lock();
    s.devices = found;
    s.link = AmpLink::Idle;
    Ok(())
}

/// What the amp sends
type Notes = Pin<Box<dyn Stream<Item = ValueNotification> + Send>>;

async fn find_and_connect(
    central: &Adapter,
    address: &str,
) -> Result<(Peripheral, Characteristic, Notes), String> {
    central
        .start_scan(ScanFilter::default())
        .await
        .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + FIND_TIMEOUT;
    let peripheral = loop {
        let mut hit = None;
        for p in central.peripherals().await.map_err(|e| e.to_string())? {
            if p.address().to_string().eq_ignore_ascii_case(address) {
                hit = Some(p);
                break;
            }
        }
        if let Some(p) = hit {
            break p;
        }
        if Instant::now() >= deadline {
            let _ = central.stop_scan().await;
            return Err(format!(
                "{} not seen (is the amp on, with Bluetooth on, and not connected to something else?)",
                address
            ));
        }
        sleep(Duration::from_millis(500)).await;
    };
    let _ = central.stop_scan().await;

    timeout(Duration::from_secs(15), peripheral.connect())
        .await
        .map_err(|_| "connect timed out".to_string())?
        .map_err(|e| e.to_string())?;
    peripheral
        .discover_services()
        .await
        .map_err(|e| e.to_string())?;
    let ch = peripheral
        .characteristics()
        .into_iter()
        .find(|c| c.uuid == CHAR_UUID && c.service_uuid == SERVICE_UUID)
        .ok_or_else(|| "FFE0/FFE1 serial service not found: is this a GPA100?".to_string())?;
    // Listening before it may speak: what comes before that is lost, and the amp may well send
    // its handshake at once
    let notes = peripheral.notifications().await.map_err(|e| e.to_string())?;
    if ch.properties.contains(CharPropFlags::NOTIFY)
        || ch.properties.contains(CharPropFlags::INDICATE)
    {
        peripheral.subscribe(&ch).await.map_err(|e| e.to_string())?;
    }
    Ok((peripheral, ch, notes))
}

async fn write(p: &Peripheral, ch: &Characteristic, frame: &[u8]) -> Result<(), String> {
    let kind = if ch.properties.contains(CharPropFlags::WRITE_WITHOUT_RESPONSE) {
        WriteType::WithoutResponse
    } else {
        WriteType::WithResponse
    };
    p.write(ch, frame, kind).await.map_err(|e| e.to_string())
}

/// What the amplifier is told about the radio. It covers 160 to 6 m, so above 6 m it is never
/// keyed, whichever VFO is up there, and it stays on the last band it was given.
fn rig_feed(last: RigFeed, freq_hz: Option<i64>, tx_hz: Option<i64>, tx: bool) -> RigFeed {
    let above = |hz: Option<i64>| hz.is_some_and(|f| f > crate::comms::TOP_OF_6M_HZ);
    RigFeed {
        freq_hz: if above(freq_hz) {
            last.freq_hz
        } else {
            freq_hz.filter(|&f| f > 0).map(|f| f as u64)
        },
        ptt: tx && !above(freq_hz) && !above(tx_hz),
    }
}

/// The frequency to send, if it moved: a new band at once, tuning within a band at most every
/// FREQ_MIN_GAP (the tick in session() sends the last one of a tune)
pub(crate) fn send_freq(freq_hz: Option<u64>, last_hz: &mut Option<u64>, last_sent_at: &mut Instant) -> Option<u64> {
    let hz = freq_hz.filter(|hz| Some(*hz) != *last_hz)?;
    let new_band = crate::rigctl::band_of_hz(hz as i64)
        != last_hz.and_then(|l| crate::rigctl::band_of_hz(l as i64));
    if new_band || last_sent_at.elapsed() >= FREQ_MIN_GAP {
        *last_hz = Some(hz);
        *last_sent_at = Instant::now();
        Some(hz)
    } else {
        None
    }
}

/// For the activity log
fn says(req: &AmpRequest) -> String {
    match req {
        AmpRequest::ReadFrequency { .. } => "amp asks for the frequency".into(),
        AmpRequest::ReadTxState { .. } => "amp asks whether the radio transmits".into(),
        AmpRequest::ReadTransceiverId { .. } => "amp asks which radio this is".into(),
        AmpRequest::Handshake { cmd: 0x63 } => "amp handshake complete".into(),
        AmpRequest::Handshake { cmd } => format!("amp handshake, step {cmd:02X}"),
        AmpRequest::Unknown(f) => format!("amp sent unknown frame {}", civ::hex(f)),
    }
}

#[allow(clippy::too_many_arguments)]
async fn session(
    central: &Adapter,
    p: &Peripheral,
    ch: &Characteristic,
    mut notifications: Notes,
    report_ptt: &mut bool,
    shared: &Shared,
    rig: &mut watch::Receiver<RigFeed>,
    cmds: &mut mpsc::UnboundedReceiver<AmpCommand>,
) -> Result<SessionEnd, String> {
    let mut events = central.events().await.map_err(|e| e.to_string())?;
    let mut parser = FrameParser::default();
    let mut logged = Vec::new();
    let mut health = interval(Duration::from_secs(2));
    // Catches the last frequency of a tune that was held back by FREQ_MIN_GAP
    let mut freq_tick = interval(FREQ_MIN_GAP);
    let mut last_hz: Option<u64> = None;
    let mut last_sent_at = Instant::now();
    let mut last_ptt = false;

    // The current frequency straight away, as the radio would
    let initial = *rig.borrow_and_update();
    if let Some(hz) = initial.freq_hz {
        write(p, ch, &civ::frequency_frame(civ::CONTROLLER_ADDR, hz)).await?;
        last_hz = Some(hz);
        last_sent_at = Instant::now();
        shared.lock().last_sent_hz = Some(hz);
    }

    loop {
        tokio::select! {
            n = notifications.next() => {
                let Some(n) = n else { return Ok(SessionEnd::Lost) };
                if n.uuid != CHAR_UUID {
                    continue;
                }
                for frame in parser.push(&n.value) {
                    let req = civ::parse_request(&frame);
                    if req.is_from_amp() {
                        shared.lock().heard = true;
                    }
                    // (each kind once per connection: it may ask several times a second)
                    let what = says(&req);
                    if matches!(req, AmpRequest::Unknown(_)) {
                        shared.log(what);
                    } else if !logged.contains(&what) {
                        shared.log(what.clone());
                        logged.push(what);
                    }
                    let state = *rig.borrow();
                    let ptt = *report_ptt && state.ptt;
                    for reply in civ::replies(&req, state.freq_hz, ptt) {
                        write(p, ch, &reply).await?;
                    }
                }
            }
            changed = rig.changed() => {
                if changed.is_err() {
                    return Ok(SessionEnd::Shutdown);
                }
                let state = *rig.borrow_and_update();
                // TX first: it is the time-critical one
                let ptt = *report_ptt && state.ptt;
                if ptt != last_ptt {
                    write(p, ch, &civ::tx_state_frame(civ::CONTROLLER_ADDR, ptt)).await?;
                    last_ptt = ptt;
                }
                if let Some(hz) = send_freq(state.freq_hz, &mut last_hz, &mut last_sent_at) {
                    write(p, ch, &civ::frequency_frame(civ::CONTROLLER_ADDR, hz)).await?;
                    shared.lock().last_sent_hz = Some(hz);
                }
            }
            _ = freq_tick.tick() => {
                let state = *rig.borrow();
                if let Some(hz) = send_freq(state.freq_hz, &mut last_hz, &mut last_sent_at) {
                    write(p, ch, &civ::frequency_frame(civ::CONTROLLER_ADDR, hz)).await?;
                    shared.lock().last_sent_hz = Some(hz);
                }
            }
            ev = events.next() => {
                if let Some(CentralEvent::DeviceDisconnected(id)) = ev {
                    if id == p.id() {
                        return Ok(SessionEnd::Lost);
                    }
                }
            }
            _ = health.tick() => {
                if !p.is_connected().await.unwrap_or(false) {
                    return Ok(SessionEnd::Lost);
                }
            }
            cmd = cmds.recv() => match cmd {
                None => return Ok(SessionEnd::Shutdown),
                Some(AmpCommand::Disconnect) => return Ok(SessionEnd::UserDisconnect),
                Some(AmpCommand::Connect(addr)) => return Ok(SessionEnd::Switch(addr)),
                Some(AmpCommand::ReportPtt(on)) => {
                    // Unkey the amp at once if PTT over Bluetooth was just turned off
                    if last_ptt && !on {
                        write(p, ch, &civ::tx_state_frame(civ::CONTROLLER_ADDR, false)).await?;
                        last_ptt = false;
                    }
                    *report_ptt = on;
                }
                Some(AmpCommand::Scan) => shared.log("disconnect the amp before scanning"),
            },
        }
    }
}

/// Owns the Bluetooth link until the command channel closes.
async fn run(
    mut report_ptt: bool,
    shared: Shared,
    mut rig: watch::Receiver<RigFeed>,
    mut cmds: mpsc::UnboundedReceiver<AmpCommand>,
) {
    let central = match first_adapter().await {
        Ok(c) => c,
        Err(e) => {
            shared.log(e.clone());
            shared.lock().link = AmpLink::NoAdapter(e);
            return;
        }
    };
    let mut target: Option<String> = None;

    loop {
        let Some(addr) = target.clone() else {
            shared.lock().link = AmpLink::Idle;
            match cmds.recv().await {
                None => return,
                Some(AmpCommand::Scan) => {
                    if let Err(e) = scan(&central, &shared).await {
                        shared.log(format!("scan failed: {}", e));
                        shared.lock().link = AmpLink::Idle;
                    }
                }
                Some(AmpCommand::Connect(a)) => target = Some(a),
                Some(AmpCommand::Disconnect) => {}
                Some(AmpCommand::ReportPtt(on)) => report_ptt = on,
            }
            continue;
        };

        shared.lock().link = AmpLink::Connecting(addr.clone());
        let end = match find_and_connect(&central, &addr).await {
            Ok((p, ch, notes)) => {
                shared.log(format!("connected to amp {}", addr));
                {
                    let mut s = shared.lock();
                    s.link = AmpLink::Connected(addr.clone());
                    s.heard = false;
                }
                let end =
                    session(&central, &p, &ch, notes, &mut report_ptt, &shared, &mut rig, &mut cmds)
                        .await;
                let _ = p.disconnect().await;
                {
                    let mut s = shared.lock();
                    s.heard = false;
                    s.last_sent_hz = None;
                }
                end.unwrap_or_else(|e| {
                    shared.log(format!("amp link error: {}", e));
                    SessionEnd::Lost
                })
            }
            Err(e) => {
                shared.log(format!("amp connect failed: {}", e));
                SessionEnd::Lost
            }
        };

        match end {
            SessionEnd::Shutdown => return,
            SessionEnd::UserDisconnect => {
                shared.log("amp disconnected");
                target = None;
            }
            SessionEnd::Switch(a) => target = Some(a),
            SessionEnd::Lost => {
                shared.lock().link = AmpLink::Retrying(addr.clone());
                // Wait before retrying, but stay responsive to the GUI
                tokio::select! {
                    _ = sleep(RETRY_DELAY) => {}
                    cmd = cmds.recv() => match cmd {
                        None => return,
                        Some(AmpCommand::Disconnect) => target = None,
                        Some(AmpCommand::Connect(a)) => target = Some(a),
                        Some(AmpCommand::ReportPtt(on)) => report_ptt = on,
                        Some(AmpCommand::Scan) => {
                            target = None;
                            if let Err(e) = scan(&central, &shared).await {
                                shared.log(format!("scan failed: {}", e));
                            }
                        }
                    },
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_band_goes_at_once_tuning_is_paced() {
        let feed = |hz: u64| Some(hz);
        let mut last = Some(14_074_000u64);
        let mut at = Instant::now();
        // Tuning within 20 m just after a send: held back
        assert_eq!(send_freq(feed(14_075_000), &mut last, &mut at), None);
        assert_eq!(last, Some(14_074_000));
        // A new band: at once, even right after a send
        assert_eq!(send_freq(feed(7_074_000), &mut last, &mut at), Some(7_074_000));
        // The same frequency again: nothing
        assert_eq!(send_freq(feed(7_074_000), &mut last, &mut at), None);
        // After the gap, tuning within the band goes
        at = Instant::now() - FREQ_MIN_GAP;
        assert_eq!(send_freq(feed(7_075_000), &mut last, &mut at), Some(7_075_000));
        // No radio: nothing
        assert_eq!(send_freq(None, &mut last, &mut at), None);
    }

    /// PTT over Bluetooth must never key the amplifier above 6 m
    #[test]
    fn never_keyed_above_6m() {
        let last = RigFeed { freq_hz: Some(14_200_000), ptt: false };
        let keyed = |a: i64, tx_hz: i64| rig_feed(last, Some(a), Some(tx_hz), true).ptt;
        // 160 m to the top of 6 m: as always
        assert!(keyed(1_840_000, 1_840_000));
        assert!(keyed(50_313_000, 50_313_000));
        assert!(keyed(54_000_000, 54_000_000));
        // 2 m, and split with either VFO there
        assert!(!keyed(54_000_001, 54_000_001));
        assert!(!keyed(144_200_000, 144_200_000));
        assert!(!keyed(14_200_000, 144_200_000));
        assert!(!keyed(144_200_000, 14_200_000));
        // It is not told about 2 m, so it stays on its last band; back on HF it follows
        let on_2m = rig_feed(last, Some(144_200_000), Some(144_200_000), true);
        assert_eq!(on_2m.freq_hz, Some(14_200_000));
        assert!(!on_2m.ptt);
        assert_eq!(rig_feed(on_2m, Some(7_074_000), Some(7_074_000), true).freq_hz, Some(7_074_000));
        assert!(!rig_feed(last, Some(14_200_000), Some(14_200_000), false).ptt);
    }
}
