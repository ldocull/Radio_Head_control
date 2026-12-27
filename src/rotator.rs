//! PstRotatorAz link (UDP), for the compass: the antenna's actual heading and the target
//! heading the rotator is turning to.
//!
//! PstRotatorAz (Communication > UDP Control Port, default 12000, with UDP Control on)
//! takes `<PST>AZ?</PST>` and `<PST>TGA?</PST>`, and reports `AZ:xxx<CR>` and `TGA:xxx<CR>`
//! to UDP port + 1 (12001). The compass's buttons send `<PST><AZIMUTH>nnn</AZIMUTH></PST>`
//! (turn), `<PST><STOP>1</STOP></PST>` and `<PST><TRACK>0</TRACK></PST>` (PstRotatorAz's
//! manual mode, so only this app turns the rotator: see main.rs).

use std::{
    collections::VecDeque,
    io,
    net::{ToSocketAddrs, UdpSocket},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Ask for the headings this often.
const POLL: Duration = Duration::from_millis(500);
/// A heading older than this is shown as unknown.
pub const STALE: Duration = Duration::from_secs(3);
/// The antenna counts as turning for this long after its heading last changed, or after a
/// turn was last sent (the rotor takes a moment to start).
const MOVING_HOLD: Duration = Duration::from_secs(4);
/// Heading changes smaller than this are sensor jitter, not turning.
const MOVING_DEG: f32 = 2.0;

/// How far a rotator goes past the full circle, degrees (a Yaesu's 450 in all)
const PAST: f32 = 90.0;
/// At its stop the heading may jitter across, by less than this.
const AT_STOP: f32 = 5.0;
/// Between two reports it cannot turn farther than this: it was turned unseen.
const UNSEEN: f32 = 30.0;

/// Tells whether a rotator with 450 degrees of travel is in the last 90 of them, where each
/// heading comes a second time. The headings do not say it, but the way there does: into it
/// goes only the way clockwise over its start.
#[derive(Default, Clone, Copy, Debug, PartialEq)]
struct Overlap {
    /// The heading at the start of its travel; None: it has no such part
    start: Option<f32>,
    /// The last heading, from the start, clockwise: 0 to 359
    last: Option<f32>,
    /// Where it is along its whole travel, 0 to 450 from the start. None: not known yet
    at: Option<f32>,
    /// The answer. None: not known yet
    inside: Option<bool>,
}

impl Overlap {
    /// `before`: heading and answer when the program was last used, for the first report
    fn heard(&mut self, az: f32, before: Option<(f32, bool)>) {
        let Some(start) = self.start else {
            self.inside = Some(false);
            return;
        };
        let now = (az - start).rem_euclid(360.0);
        // The short way from `a` to `b`
        let turn = |a: f32, b: f32| (b - a + 180.0).rem_euclid(360.0) - 180.0;
        let step = self.last.replace(now).map(|l| turn(l, now));
        if (PAST + 2.0..360.0 - AT_STOP).contains(&now) {
            // These headings come only once
            self.at = Some(now);
        } else {
            self.at = match step {
                Some(d) if d.abs() <= UNSEEN => self.at.map(|p| p + d),
                Some(_) => None,
                None => before.filter(|b| turn(b.0, az).abs() <= 3.0).map(|b| if b.1 { now + 360.0 } else { now }),
            }
            .filter(|p| (-2.0 * AT_STOP..=360.0 + PAST + 2.0 * AT_STOP).contains(p));
        }
        self.inside = match self.at {
            Some(p) => Some(p >= 360.0),
            None if now <= PAST + 2.0 => None,
            None => Some(false),
        };
    }
}

#[derive(Default)]
struct State {
    overlap: Overlap,
    // Heading and overlap from the last use
    before: Option<(f32, bool)>,
    az: Option<(f32, Instant)>,
    target: Option<(f32, Instant)>,
    // Heading at the last real move, and when that was (None: not moved since starting)
    moved: Option<(f32, Option<Instant>)>,
    status: String,
    // The last command sent to PstRotatorAz (not the polls), and when
    sent: Option<(String, Instant)>,
}

pub struct RotatorLink {
    state: Arc<Mutex<State>>,
    // Commands waiting to go to PstRotatorAz
    outbox: Arc<Mutex<VecDeque<String>>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Default for RotatorLink {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                status: "Off".to_string(),
                ..Default::default()
            })),
            outbox: Arc::new(Mutex::new(VecDeque::new())),
            stop: Arc::new(AtomicBool::new(false)),
            worker: None,
        }
    }
}

impl RotatorLink {
    pub fn is_running(&self) -> bool {
        self.worker.is_some()
    }

    /// Actual antenna heading, if heard from recently, 0 to 359.
    pub fn azimuth(&self) -> Option<f32> {
        self.azimuth_as_sent().map(|a| a.rem_euclid(360.0))
    }

    /// The same as PstRotatorAz gives it: a rotator that turns past a full circle (a Yaesu's
    /// 450 degrees) may be above 360.
    pub fn azimuth_as_sent(&self) -> Option<f32> {
        fresh(self.state.lock().unwrap().az)
    }

    /// The antenna is in the part of its travel past the full circle: PstRotatorAz says so with
    /// a heading above 360, or it was seen to turn there. None: not known.
    pub fn overlap(&self) -> Option<bool> {
        let az = self.azimuth_as_sent()?;
        if az > 360.0 { Some(true) } else { self.state.lock().unwrap().overlap.inside }
    }

    pub fn in_overlap(&self) -> bool {
        self.overlap() == Some(true)
    }

    /// Where the travel of a 450 degree rotator starts (its stop counter-clockwise), or None.
    /// `before`: the heading and overlap when the program was last used.
    pub fn set_travel(&self, start: Option<f32>, before: Option<(f32, bool)>) {
        let mut st = self.state.lock().unwrap();
        if st.overlap.start != start {
            st.overlap = Overlap { start, ..Default::default() };
        }
        if st.az.is_none() {
            st.before = before;
        }
    }

    /// Heading the rotator is turning to, if heard from recently.
    pub fn target(&self) -> Option<f32> {
        fresh(self.state.lock().unwrap().target)
    }

    /// The antenna is turning, or was just told to.
    pub fn is_moving(&self) -> bool {
        let st = self.state.lock().unwrap();
        let recent = |t: Instant| t.elapsed() < MOVING_HOLD;
        st.moved.and_then(|(_, t)| t).is_some_and(recent)
            || st.sent.as_ref().is_some_and(|(c, t)| c.starts_with("<AZIMUTH>") && recent(*t))
    }

    /// Turn the antenna to `deg`.
    pub fn turn_to(&self, deg: u32) {
        self.send(format!("<PST><AZIMUTH>{}</AZIMUTH></PST>", deg % 360));
    }

    /// Stop the rotator (PstRotatorAz also goes to its manual mode). A PstRotatorAz running
    /// as a TCP client of the one driving the rotor does not pass STOP on, but it does
    /// pass on a new azimuth: so also turn to where the antenna is now, which stops it
    /// there either way.
    pub fn stop_rotor(&self) {
        self.send("<PST><STOP>1</STOP></PST>".to_string());
        if let Some(az) = self.azimuth() {
            self.send(format!(
                "<PST><AZIMUTH>{}</AZIMUTH></PST>",
                (az.round() as u32) % 360
            ));
        }
    }

    /// PstRotatorAz's manual mode: it no longer turns on its own for a logger's call.
    pub fn manual_mode(&self) {
        self.send("<PST><TRACK>0</TRACK></PST>".to_string());
    }

    fn send(&self, cmd: String) {
        if self.is_running() {
            self.outbox.lock().unwrap().push_back(cmd);
        }
    }

    pub fn status(&self) -> String {
        self.state.lock().unwrap().status.clone()
    }

    /// The last command sent to PstRotatorAz (e.g. `AZIMUTH 47`) and how long ago.
    pub fn last_sent(&self) -> Option<String> {
        self.state.lock().unwrap().sent.as_ref().map(|(c, t)| {
            format!("Sent {} ({:.0} s ago)", c, t.elapsed().as_secs_f32())
        })
    }

    /// Start (or restart) polling PstRotatorAz at `host:port` (its UDP control port).
    pub fn start(&mut self, host: &str, port: u16, app_running: Arc<AtomicBool>) {
        self.stop();
        let stop = Arc::new(AtomicBool::new(false));
        self.stop = stop.clone();
        let state = self.state.clone();
        let outbox = self.outbox.clone();
        let host = host.trim().to_string();
        *state.lock().unwrap() = State {
            status: format!("Connecting to {}:{}", host, port),
            ..Default::default()
        };
        self.worker = Some(thread::spawn(move || {
            let running = || !stop.load(Ordering::SeqCst) && app_running.load(Ordering::SeqCst);
            let msg = match worker(&host, port, &state, &outbox, &running) {
                Ok(()) => "Off".to_string(),
                Err(e) => e,
            };
            state.lock().unwrap().status = msg;
        }));
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
        let mut st = self.state.lock().unwrap();
        st.az = None;
        st.target = None;
        st.status = "Off".to_string();
    }
}

fn fresh(v: Option<(f32, Instant)>) -> Option<f32> {
    v.filter(|(_, t)| t.elapsed() < STALE).map(|(a, _)| a)
}

fn worker(
    host: &str,
    port: u16,
    state: &Mutex<State>,
    outbox: &Mutex<VecDeque<String>>,
    running: &dyn Fn() -> bool,
) -> Result<(), String> {
    let reply_port = port.checked_add(1).ok_or("Port too high")?;
    // PstRotatorAz sends its reports to port + 1 on this computer
    let sock = UdpSocket::bind(("0.0.0.0", reply_port)).map_err(|e| {
        format!(
            "Cannot listen on UDP port {} ({}); is another program using it?",
            reply_port, e
        )
    })?;
    sock.set_read_timeout(Some(Duration::from_millis(100)))
        .map_err(|e| e.to_string())?;
    // So a broadcast host (e.g. 192.168.1.255) works too: Linux refuses to send to one
    // without this ("Permission denied")
    let _ = sock.set_broadcast(true);
    let mut target_addr = None;
    let mut last_poll = Instant::now() - POLL;
    let mut last_heard: Option<Instant> = None;
    let mut buf = [0u8; 512];

    while running() {
        if let Some(addr) = target_addr {
            let cmds: Vec<String> = outbox.lock().unwrap().drain(..).collect();
            for c in cmds {
                let shown = c.replace("<PST>", "").replace("</PST>", "");
                let note = match sock.send_to(c.as_bytes(), addr) {
                    Ok(_) => format!("{} to {}", shown, addr),
                    Err(e) => format!("{} to {} FAILED: {}", shown, addr, e),
                };
                state.lock().unwrap().sent = Some((note, Instant::now()));
            }
        }
        if last_poll.elapsed() >= POLL {
            last_poll = Instant::now();
            if target_addr.is_none() {
                target_addr = (host, port).to_socket_addrs().ok().and_then(|mut a| a.next());
                if target_addr.is_none() {
                    state.lock().unwrap().status = format!("Unknown host {}", host);
                }
            }
            if let Some(addr) = target_addr {
                let _ = sock.send_to(b"<PST>AZ?</PST>", addr);
                let _ = sock.send_to(b"<PST>TGA?</PST>", addr);
            }
            let quiet = last_heard.map_or(true, |t| t.elapsed() > STALE);
            if quiet && target_addr.is_some() {
                state.lock().unwrap().status = format!(
                    "No answer from PstRotatorAz at {}:{}. In its Communication > UDP Control \
                     Port, set IP to this computer (127.0.0.1 if on the same one, or the network's \
                     broadcast address such as 192.168.1.255 for several computers) and turn on \
                     UDP Control in Setup.",
                    host, port
                );
            }
        }
        match sock.recv_from(&mut buf) {
            Ok((n, _)) => {
                let text = String::from_utf8_lossy(&buf[..n]);
                let (az, tga) = parse_reports(&text);
                if az.is_some() || tga.is_some() {
                    let now = Instant::now();
                    last_heard = Some(now);
                    let mut st = state.lock().unwrap();
                    if let Some(a) = az {
                        st.az = Some((a, now));
                        let before = st.before;
                        st.overlap.heard(a, before);
                        st.moved = note_move(st.moved, a, now);
                    }
                    if let Some(t) = tga {
                        st.target = Some((t, now));
                    }
                    st.status = format!("PstRotatorAz {}:{}", host, port);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {}
            // Windows reports "connection reset" on UDP when the far port is closed
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

/// A bearing this new on a band without the rotator is still turned to on reaching a band
/// with it.
const OFF_BAND_NEW: Duration = Duration::from_secs(3);

/// Decides whether AUTO may turn, when the rotator is only used on some bands. A bearing
/// left over from a band without it is not turned to on reaching a band with it, until the
/// call is looked up afresh. One that had only just come up still is: clicking a spot on
/// another band can look the call up before the radio gets there.
#[derive(Default)]
pub struct OffBand {
    // The bearing seen off the rotator's bands, since when, and whether it is left over
    seen: Option<((String, u32), Instant, bool)>,
}

impl OffBand {
    /// Call every frame with whether the band has the rotator, and the bearing showing.
    pub fn may_turn(&mut self, band_ok: bool, bearing: Option<&(String, u32)>, now: Instant) -> bool {
        let Some(b) = bearing else {
            self.seen = None;
            return false;
        };
        let same = self.seen.as_ref().is_some_and(|(s, _, _)| s == b);
        if band_ok {
            if same && self.seen.as_ref().is_some_and(|(_, _, old)| *old) {
                return false;
            }
            self.seen = None;
            return true;
        }
        match &mut self.seen {
            Some((_, at, old)) if same => *old |= now.duration_since(*at) > OFF_BAND_NEW,
            seen => *seen = Some((b.clone(), now, false)),
        }
        false
    }
}

/// Update the last real move with heading `az`: a change of MOVING_DEG or more (the short
/// way round) counts, the first heading heard does not.
fn note_move(
    last: Option<(f32, Option<Instant>)>,
    az: f32,
    now: Instant,
) -> Option<(f32, Option<Instant>)> {
    match last {
        None => Some((az, None)),
        Some((from, _)) => {
            let d = (az - from).rem_euclid(360.0);
            if d.min(360.0 - d) >= MOVING_DEG {
                Some((az, Some(now)))
            } else {
                last
            }
        }
    }
}

/// `AZ:123` and / or `TGA:45` lines (CR or LF separated) -> (azimuth as sent, target 0-359).
fn parse_reports(text: &str) -> (Option<f32>, Option<f32>) {
    let mut az = None;
    let mut tga = None;
    for line in text.split(['\r', '\n']) {
        let line = line.trim();
        let (key, val) = match line.split_once(':') {
            Some(kv) => kv,
            None => continue,
        };
        let Ok(v) = val.trim().parse::<f32>() else { continue };
        match key.trim().to_ascii_uppercase().as_str() {
            "AZ" => az = Some(v),
            "TGA" => tga = Some(v.rem_euclid(360.0)),
            _ => {}
        }
    }
    (az, tga)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_turns_only_on_the_rotators_bands() {
        let t = Instant::now();
        let s = |n| t + Duration::from_secs(n);
        let a = ("W1AW".to_string(), 80);
        let b = ("G3ABC".to_string(), 45);
        let mut o = OffBand::default();
        assert!(o.may_turn(true, Some(&a), t));
        // Looked up on 40 M, then on to 20 M a minute later: left over, so no turn...
        assert!(!o.may_turn(false, Some(&b), t));
        assert!(!o.may_turn(false, Some(&b), s(60)));
        assert!(!o.may_turn(true, Some(&b), s(61)));
        assert!(!o.may_turn(true, Some(&b), s(90)));
        // ...but a new call turns, and so does the same one looked up afresh
        assert!(!o.may_turn(true, None, s(91)));
        assert!(o.may_turn(true, Some(&b), s(92)));
        // A spot clicked on 20 M from 40 M: looked up just before the radio got there
        assert!(!o.may_turn(false, Some(&a), s(100)));
        assert!(o.may_turn(true, Some(&a), s(101)));
    }

    #[test]
    fn overlap_is_told_by_the_way_there() {
        let go = |o: &mut Overlap, from: i32, to: i32| {
            let step = if to > from { 3 } else { -3 };
            let mut d = from;
            while (to - d) * step > 0 {
                o.heard(d.rem_euclid(360) as f32, None);
                d += step;
            }
            o.heard(to.rem_euclid(360) as f32, None);
            o.inside
        };
        // Larry's: travel from S (180) clockwise to N, S and on to W (630 = 270)
        let new = || Overlap { start: Some(180.0), ..Default::default() };
        let mut o = new();
        assert_eq!(go(&mut o, 232, 235), None); // could be either
        assert_eq!(go(&mut o, 235, 300), Some(false));
        assert_eq!(go(&mut o, 300, 535), Some(false)); // N, E, 175
        assert_eq!(go(&mut o, 535, 592), Some(true)); // over S: 232 in the overlap
        assert_eq!(go(&mut o, 592, 630), Some(true)); // to its end
        assert_eq!(go(&mut o, 630, 545), Some(true));
        assert_eq!(go(&mut o, 545, 500), Some(false)); // back out over S
        assert_eq!(go(&mut o, 500, 232), Some(false)); // over N and W: the first 232
        // Down to the stop, with a trembling needle
        assert_eq!(go(&mut o, 232, 180), Some(false));
        for d in [179.0, 181.0, 178.0, 180.0, 183.0, 179.0, 190.0, 215.0] {
            o.heard(d, None);
            assert_eq!(o.inside, Some(false), "{d}");
        }
        // Turned while nothing was heard
        assert_eq!(go(&mut o, 215, 400), Some(false));
        o.heard(200.0, None);
        assert_eq!(o.inside, None);
        // As it was left the last time
        let mut o = new();
        o.heard(231.0, Some((232.0, true)));
        assert_eq!(o.inside, Some(true));
        let mut o = new();
        o.heard(210.0, Some((232.0, true)));
        assert_eq!(o.inside, None);
        // Slowly over S, a degree at a time, both ways
        let mut o = new();
        for d in 150..=200 {
            o.heard(d as f32, None);
        }
        assert_eq!(o.inside, Some(true));
        for d in (150..=200).rev() {
            o.heard(d as f32, None);
        }
        assert_eq!(o.inside, Some(false));
        // A rotator without one
        let mut o = Overlap::default();
        o.heard(200.0, None);
        assert_eq!(o.inside, Some(false));
    }

    #[test]
    fn a_move_is_more_than_jitter() {
        let now = Instant::now();
        let first = note_move(None, 359.5, now);
        assert_eq!(first, Some((359.5, None)));
        // 1 degree of jitter, across north
        assert_eq!(note_move(first, 0.5, now), first);
        // A real turn, across north
        assert_eq!(note_move(first, 3.0, now), Some((3.0, Some(now))));
    }

    #[test]
    fn reads_reports() {
        assert_eq!(parse_reports("AZ:123\r"), (Some(123.0), None));
        assert_eq!(parse_reports("TGA:45\r"), (None, Some(45.0)));
        assert_eq!(parse_reports("AZ:360\rTGA:-10\r"), (Some(360.0), Some(350.0)));
        assert_eq!(parse_reports("AZ:372\rTGA:372\r"), (Some(372.0), Some(12.0)));
        assert_eq!(parse_reports("garbage"), (None, None));
    }

    #[test]
    fn polls_and_reads_a_fake_pstrotator() {
        // A fake PstRotatorAz on a spare port, answering to port + 1
        let fake = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = fake.local_addr().unwrap().port();
        if port == u16::MAX {
            return;
        }
        fake.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let app_running = Arc::new(AtomicBool::new(true));
        let mut link = RotatorLink::default();
        link.start("127.0.0.1", port, app_running);
        let mut buf = [0u8; 64];
        let mut seen = Vec::new();
        for _ in 0..2 {
            let (n, from) = fake.recv_from(&mut buf).unwrap();
            seen.push(String::from_utf8_lossy(&buf[..n]).to_string());
            assert_eq!(from.port(), port + 1);
        }
        assert!(seen.contains(&"<PST>AZ?</PST>".to_string()));
        assert!(seen.contains(&"<PST>TGA?</PST>".to_string()));
        fake.send_to(b"AZ:271\rTGA:90\r", ("127.0.0.1", port + 1)).unwrap();
        let t0 = Instant::now();
        while link.azimuth().is_none() && t0.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(link.azimuth(), Some(271.0));
        assert_eq!(link.target(), Some(90.0));
        assert!(!link.in_overlap());
        // Past the full circle: the same heading as 12, and known to be past it
        fake.send_to(b"AZ:372\r", ("127.0.0.1", port + 1)).unwrap();
        let t0 = Instant::now();
        while !link.in_overlap() && t0.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(link.in_overlap());
        assert_eq!(link.azimuth(), Some(12.0));
        link.stop();
        assert_eq!(link.azimuth(), None);
    }
}

// ---------------------------------------------------------------------------------------
// Compass
// ---------------------------------------------------------------------------------------

use eframe::egui;

pub const ACTUAL: egui::Color32 = egui::Color32::from_rgb(255, 150, 30);
pub const TARGET: egui::Color32 = egui::Color32::from_rgb(70, 220, 90);

/// Paint a compass face in `rect` (a square): N at the top, degrees every 30, the target
/// heading in green and the antenna's actual heading in orange.
pub fn paint_compass(
    painter: &egui::Painter,
    rect: egui::Rect,
    dark: bool,
    az: Option<f32>,
    target: Option<f32>,
) {
    let c = rect.center();
    let r = rect.width().min(rect.height()) / 2.0 - 1.0;
    let (face, ring, text, minor) = if dark {
        (
            egui::Color32::from_rgb(14, 16, 20),
            egui::Color32::from_gray(150),
            egui::Color32::from_gray(210),
            egui::Color32::from_gray(90),
        )
    } else {
        (
            egui::Color32::from_rgb(246, 248, 251),
            egui::Color32::from_gray(90),
            egui::Color32::from_gray(30),
            egui::Color32::from_gray(160),
        )
    };
    // Screen point at `deg` (0 = N, clockwise) and distance `d` from the centre
    let at = |deg: f32, d: f32| {
        let a = deg.to_radians();
        c + egui::vec2(a.sin() * d, -a.cos() * d)
    };
    let label_size = (r * 0.2).clamp(7.0, 10.0);

    painter.circle(c, r, face, egui::Stroke::new(1.5_f32, ring));
    // Needles first, without heads, so the ticks and numbers stay readable on top of them
    if let Some(t) = target {
        painter.line_segment([c, at(t, r * 0.9)], egui::Stroke::new(2.5_f32, TARGET));
    }
    if let Some(a) = az {
        painter.line_segment([c, at(a, r * 0.97)], egui::Stroke::new(3.0_f32, ACTUAL));
    }
    for deg in (0..360).step_by(10) {
        let major = deg % 30 == 0;
        let inner = if major { r - r * 0.11 } else { r - r * 0.06 };
        painter.line_segment(
            [at(deg as f32, inner), at(deg as f32, r)],
            egui::Stroke::new(if major { 1.5_f32 } else { 1.0 }, if major { ring } else { minor }),
        );
        if major {
            let (label, size, col) = if deg == 0 {
                ("N".to_string(), label_size * 1.3, egui::Color32::from_rgb(230, 70, 60))
            } else {
                (deg.to_string(), label_size, text)
            };
            // On a patch of the face, so a needle passes behind the number
            let galley = painter.layout_no_wrap(label, egui::FontId::proportional(size), col);
            let pos = at(deg as f32, r - r * 0.11 - label_size * 0.9);
            let rect = egui::Rect::from_center_size(pos, galley.size());
            painter.rect_filled(rect.expand(1.0), 2.0, face.gamma_multiply(0.85));
            painter.galley(rect.min, galley, col);
        }
    }

    painter.circle_filled(c, 3.0, if az.is_some() { ACTUAL } else { minor });
}

/// A heading as three digits, or "---".
pub fn fmt_heading(v: Option<f32>) -> String {
    v.map_or("---".to_string(), |d| format!("{:03.0}°", d.round().rem_euclid(360.0)))
}
