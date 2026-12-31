/*
    Radio Head Control (K3_P3 Control before version 2)
    Version: WR9R (Rust)
    Nov 30, 2026
    Author: Larry O'Cull c/o copilot
*/
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod amp;
mod atu;
mod audio;
mod civ;
mod comms;
mod config;
mod cw;
mod cwdecode;
mod cwlisten;
mod drift;
mod dxcc;
mod feeds;
mod ft710;
mod iq;
mod kpa500;
mod lcd;
mod lightning;
mod meters;
mod logline;
mod n3fjp;
mod bandedges;
mod needed;
mod platform;
mod power;
mod programs;
mod remote;
mod rigctl;
mod rotator;
mod twin;
mod analyzer;
mod scope;
mod skimmer;
mod spotparse;
mod spots;
mod station;
mod video;
mod widgets;
mod wsjtx;
mod yaesu;

use comms::{cat_worker, RigState, SerialCmd};
use config::{AppConfig, CatLink, ClassicMeter, DeckView, IqSource, Radio, VERSION};
use eframe::egui;
use meters::MeterBallistics;
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc::{self, Receiver, Sender},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use video::{detect_cameras, video_worker, VideoFrame, VideoStatus};
use widgets::{Dim, TuneTarget};

/// A transmit sound level with a box of its own beside VFO A
#[derive(Clone, Copy, PartialEq)]
enum Level {
    /// The mic's gain (on an Elecraft on LINE that knob is the line input's)
    Mic,
    /// Yaesu: the input programs use
    Line,
    Comp,
}

#[derive(PartialEq, Clone, Copy)]
enum ActiveMarker {
    None,
    A,
    B,
}

const PANADAPTER_SPANS: [(&str, i64, u32, &str); 5] = [
    ("2K", 1_000, 20, "#SPN000020;"),
    ("10K", 5_000, 100, "#SPN000100;"),
    ("50K", 25_000, 500, "#SPN000500;"),
    ("100K", 50_000, 1_000, "#SPN001000;"),
    ("200K", 100_000, 2_000, "#SPN002000;"),
];
/// The narrowest and widest half span that Ctrl + wheel goes to, Hz, and one notch of it
const ZOOM_MIN_HZ: i64 = 1_000;
const ZOOM_MAX_HZ: i64 = 100_000;
const ZOOM_STEP: f64 = 1.25;

/// The half span after `notches` of Ctrl + wheel (up: closer), no wider than half the sample
/// rate. Next to one of the buttons' spans it is that one.
fn zoomed(half: i64, notches: i64, rate: Option<i64>) -> i64 {
    let widest = rate.map_or(ZOOM_MAX_HZ, |r| (r / 2).clamp(ZOOM_MIN_HZ, ZOOM_MAX_HZ));
    let new = (half as f64 / ZOOM_STEP.powi(notches.clamp(-20, 20) as i32)).round() as i64;
    let new = PANADAPTER_SPANS
        .iter()
        .map(|s| s.1)
        .find(|&s| (new - s).abs() as f64 <= s as f64 * 0.08 && (new < half) == (s < half) && s != half)
        .unwrap_or(new);
    new.clamp(ZOOM_MIN_HZ, widest)
}

/// A span's width as the SPAN row writes it: "37K", "3.2K"
fn span_text(half: i64) -> String {
    let k = 2.0 * half as f64 / 1_000.0;
    if k < 9.95 && k.fract() > 0.05 { format!("{:.1}K", k) } else { format!("{:.0}K", k) }
}

const PANADAPTER_VFO_TUNE_CORRECTION_HZ: i64 = 0;

/// Where a VFO's receive passband sits relative to its dial frequency, in Hz (low, high).
/// `bw_hz` / `is_hz` / `pitch_hz` are the radio's filter width (BW), passband centre (IS,
/// audio Hz) and CW pitch, with typical values while they are unknown.
///   CW: centred on the dial, moved by any shift away from the pitch (mirrored in CW-R).
///   USB / DATA: above the dial, LSB / DATA-R: below it, centred on IS.
///   AM / FM: centred on the dial.
fn passband_edges(
    mode: Option<u8>,
    bw_hz: Option<u32>,
    is_hz: Option<u32>,
    pitch_hz: Option<u32>,
) -> (f64, f64) {
    let pitch = pitch_hz.unwrap_or(600) as f64;
    let bw = bw_hz.map(|v| v as f64).filter(|&v| v > 0.0).unwrap_or(default_bw_hz(mode));
    let is = is_hz
        .map(|v| v as f64)
        .filter(|&v| v > 0.0)
        .unwrap_or(nominal_center_hz(mode, pitch_hz));
    let centre = match mode {
        Some(3) => is - pitch,    // CW
        Some(7) => -(is - pitch), // CW-R
        Some(2) | Some(6) => is,  // USB, DATA
        Some(1) | Some(9) => -is, // LSB, DATA-R
        _ => 0.0,                 // AM, FM, unknown
    };
    (centre - bw / 2.0, centre + bw / 2.0)
}

/// The passband's unshifted centre (audio Hz) for a mode: the CW pitch, 2.2 kHz in DATA,
/// 1.5 kHz in voice modes (0 for AM / FM, which are centred on the dial).
fn nominal_center_hz(mode: Option<u8>, pitch_hz: Option<u32>) -> f64 {
    match mode {
        Some(3) | Some(7) => pitch_hz.unwrap_or(600) as f64,
        Some(6) | Some(9) => 2200.0,
        Some(4) | Some(5) => 0.0,
        _ => 1500.0,
    }
}

/// A typical filter width for a mode, used until the radio has reported its own.
fn default_bw_hz(mode: Option<u8>) -> f64 {
    match mode {
        Some(3) | Some(7) => 500.0,
        Some(6) | Some(9) => 2800.0,
        Some(5) => 6000.0,
        Some(4) => 10000.0,
        _ => 2700.0,
    }
}

/// Which part of the filter control a drag took hold of.
#[derive(Clone, Copy, PartialEq)]
enum PbGrab {
    /// The low or high audio edge
    Lo,
    Hi,
    /// The middle: shift the whole passband
    Mid,
}

/// A short spell of BSET (K3), to set or read VFO B's filter shift: IS has no VFO B form,
/// so the radio is put into BSET (hold A/B), the commands go once it reports BSET on, and
/// a tap of A/B takes it out again after a moment with nothing more to send. The tap is
/// only sent once BSET is confirmed on, since outside BSET it would swap the VFOs.
struct BsetJob {
    /// Commands waiting for BSET to come on
    pending: String,
    /// BSET has been seen on
    entered: bool,
    started: Instant,
    /// Last command sent or queued
    last: Instant,
}

/// A drag on the filter control: where it started, and the passband it is making
/// (audio Hz, low and high edges).
struct PbDrag {
    grab: PbGrab,
    x0: f32,
    lo0: f64,
    hi0: f64,
    lo: f64,
    hi: f64,
}

/// State of the VFO pop-up (opened by double-clicking a VFO card): type a frequency and/or
/// pick a band and a mode, then OK.
struct FreqDialog {
    target: TuneTarget,
    text: String,
    current_hz: i64,
    current_band: Option<u8>,
    current_mode: Option<u8>,
    pending_band: Option<u8>,
    pending_mode: Option<u8>,
    first_frame: bool,
    error: Option<String>,
}

impl FreqDialog {
    fn new(
        target: TuneTarget,
        current_hz: i64,
        current_band: Option<u8>,
        current_mode: Option<u8>,
    ) -> Self {
        Self {
            target,
            text: String::new(),
            current_hz,
            current_band,
            current_mode,
            pending_band: None,
            pending_mode: None,
            first_frame: true,
            error: None,
        }
    }
}

/// What the user asked for in the pop-up; only the parts they set are applied.
struct VfoChange {
    freq: Option<i64>,
    band: Option<u8>,
    mode: Option<u8>,
}

enum DialogAction {
    Keep,
    Apply(VfoChange),
    Cancel,
}

/// Queue one CAT command; if the previous one changed band, wait for the K3 to settle first.
/// A spot's mode: what the feed said, else the usual mode for its frequency.
fn spot_mode(spot: &spots::Spot) -> String {
    if spot.mode.trim().is_empty() {
        spotparse::mode_from_band_plan(spot.freq_hz).to_string()
    } else {
        spot.mode.trim().to_string()
    }
}


/// A coloured status dot and its text, wrapped to the column: a long error (such as a
/// port already in use) must not widen the window.
/// The KPA500 window's inner width, and in how many frames it finds its place as it opens
const KPA_W: f32 = 340.0;
const KPA_SETTLE: u8 = 5;

/// What the antenna analyzer waits for
#[derive(Default, Clone, Copy, PartialEq)]
enum AnaStage {
    #[default]
    Idle,
    /// For the tuner to say it is in bypass, and the GPA100's link to be off
    Bypass(Instant),
    Sweep,
}

#[derive(Default)]
struct Ana {
    open: bool,
    /// Frames left for putting the window in its place
    settle: u8,
    live: analyzer::Live,
    stage: AnaStage,
    /// Middle and width of the sweep, Hz; the middle goes with VFO A until one is typed
    mid: i64,
    span: i64,
    typed: bool,
    band: Option<u8>,
    /// The sweep shown, and the one before it on the same band
    shown: Vec<(i64, f32)>,
    before: Vec<(i64, f32)>,
    /// The ends of the graph
    ends: Option<(i64, i64)>,
    said: String,
    bad: bool,
    /// The K3's own TUNE power, when that is what a sweep would use
    fixed: Option<f32>,
    /// The KAT500's mode to go back to
    kat_was: Option<String>,
    /// The ATU-100 was in line, the GPA100 linked: to be so again
    atu_was: bool,
    gpa_was: bool,
    /// When an amplifier was last seen in operate
    oper_at: Option<Instant>,
}

/// The ATU-100's readings and buttons (None: it does not answer). Returns the button clicked.
fn atu_panel(ui: &mut egui::Ui, st: Option<&atu::AtuStatus>) -> Option<atu::Ask> {
    let (green, amber, red) = (
        egui::Color32::from_rgb(60, 190, 110),
        egui::Color32::from_rgb(230, 170, 40),
        egui::Color32::from_rgb(230, 70, 70),
    );
    let mut ask = None;
    let on = st.is_some();
    let (tuning, bypass, auto) = st.map_or((false, false, false), |s| (s.tuning, s.bypass, s.auto));
    ui.horizontal(|ui| {
        let button = |text: &str, lit: bool, color: egui::Color32| {
            let t = egui::RichText::new(text).size(16.0).strong();
            let b = egui::Button::new(if lit { t.color(egui::Color32::BLACK) } else { t });
            (if lit { b.fill(color) } else { b }).min_size(egui::vec2(80.0, 32.0))
        };
        let off = "The tuner does not answer";
        if ui
            .add_enabled(on && !tuning, button("TUNE", tuning, amber))
            .on_hover_text("Starts a tune. Key the radio for it, at low power and with the amplifier not amplifying")
            .on_disabled_hover_text(if tuning { "Tuning" } else { off })
            .clicked()
        {
            ask = Some(atu::Ask::Tune);
        }
        if ui
            .add_enabled(on, button("BYPASS", bypass, amber))
            .on_hover_text("The antenna straight through, without L and C")
            .on_disabled_hover_text(off)
            .clicked()
        {
            ask = Some(atu::Ask::Bypass(!bypass));
        }
        if ui
            .add_enabled(on, button("AUTO", auto, green))
            .on_hover_text("The tuner starts a tune by itself when the SWR is high")
            .on_disabled_hover_text(off)
            .clicked()
        {
            ask = Some(atu::Ask::Auto(!auto));
        }
    });
    ui.add_space(6.0);
    let show = |v: Option<String>| v.unwrap_or_else(|| "--".into());
    let of = |f: fn(&atu::AtuStatus) -> Option<f32>| st.and_then(f);
    ui.horizontal(|ui| {
        let swr = of(|s| s.swr).filter(|v| *v >= 1.0);
        let t = egui::RichText::new(format!("SWR {}", show(swr.map(|v| format!("{:.2}", v))))).size(18.0).strong();
        ui.label(if swr.is_some_and(|v| v >= 2.0) { t.color(widgets::readable(red)) } else { t });
        ui.separator();
        ui.label(egui::RichText::new(show(of(|s| s.power_w).map(|v| format!("{:.1} W", v)))).size(18.0));
        if tuning {
            ui.label(egui::RichText::new("TUNING").strong().color(widgets::readable(amber)));
        }
        if st.is_some_and(|s| s.overload) {
            ui.label(egui::RichText::new("OVERLOAD").strong().color(widgets::readable(red)));
        }
    });
    ui.horizontal(|ui| {
        ui.label(format!("L {}", show(of(|s| s.l_uh).map(|v| format!("{:.2} \u{b5}H", v)))));
        ui.separator();
        ui.label(format!("C {}", show(of(|s| s.c_pf).map(|v| format!("{:.0} pF", v)))));
        if let Some((band, s)) = st.and_then(|s| Some((s.band.as_ref()?, s))) {
            ui.separator();
            let saved = if s.saved_bands.contains(band) { "has saved settings" } else { "nothing saved yet" };
            ui.label(egui::RichText::new(format!("{}: {}", band, saved)).dim());
        }
    });
    ask
}

/// The KPA1500's tuner: antenna, in line or bypassed, and a full search
fn kpa_tuner(ui: &mut egui::Ui, t: &kpa500::Tuner, on: bool, may_tx: bool) -> Option<kpa500::Ask> {
    use kpa500::Ask;
    let (green, amber) = (egui::Color32::from_rgb(60, 190, 110), egui::Color32::from_rgb(230, 170, 40));
    let button = |text: &str, lit: bool, color: egui::Color32| {
        let t = egui::RichText::new(text).size(13.0).strong();
        let b = egui::Button::new(if lit { t.color(egui::Color32::BLACK) } else { t });
        (if lit { b.fill(color) } else { b }).min_size(egui::vec2(50.0, 26.0))
    };
    let mut ask = None;
    ui.add_space(2.0);
    ui.separator();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0;
        let off = "The amplifier does not answer";
        for n in [1, 2] {
            let r = ui.add_enabled(on, button(&format!("ANT {}", n), on && t.antenna == Some(n), green));
            if r.on_hover_text("Changes over once the radio is receiving").on_disabled_hover_text(off).clicked() {
                ask = Some(Ask::Antenna(n));
            }
        }
        for (text, inline, tip) in [
            ("ATU", true, "The tuner in line: it uses what it saved for the frequency"),
            ("BYP", false, "The tuner bypassed"),
        ] {
            let lit = on && t.inline == Some(inline);
            let r = ui.add_enabled(on, button(text, lit, if inline { green } else { amber }));
            if r.on_hover_text(tip).on_disabled_hover_text(off).clicked() {
                ask = Some(Ask::Inline(inline));
            }
        }
        let tuning = on && t.tuning;
        let r = ui.add_enabled(on && (may_tx || tuning), button(if tuning { "STOP" } else { "TUNE" }, tuning, amber));
        let r = r.on_hover_text(if tuning {
            "Stops the search"
        } else {
            "Starts a full search for a match. Then key the radio yourself, with 20 to 50 W, until it is done"
        });
        if r.on_disabled_hover_text(if on { "The shack PC does not let the remote transmit (its Setup)" } else { off }).clicked() {
            ask = Some(Ask::Tune(!tuning));
        }
    });
    let text = if !t.note.is_empty() {
        t.note.clone()
    } else if on && t.tuning {
        "TUNING: key the radio with 20 to 50 W until this ends".into()
    } else if let Some(n) = t.antenna.filter(|n| on && *n > 2) {
        format!("Antenna {} (chosen at the amplifier or its switch)", n)
    } else {
        String::new()
    };
    if !text.is_empty() {
        ui.label(egui::RichText::new(text).color(widgets::readable(amber)));
    } else if let Some(m) = t.matching.filter(|_| on) {
        ui.label(egui::RichText::new(if m { "The tuner is matching the antenna" } else { "The tuner is out of the line" }).small().dim());
    }
    ask
}

/// The KPA500's power, in the same colours on the dark and the light theme: mid gray, filled
/// green to 500 W, yellow to 600 and red above (a KPA1500: 1500 and 1700), with bold black figures in the middle.
/// `None`: the amplifier does not answer.
/// `peak`: the highest of late, a line across the bar; the figures are the peak's.
fn kpa_power_bar(ui: &mut egui::Ui, model: kpa500::Model, watts: Option<f32>, peak: f32) {
    let (rated, high, full) = match model {
        kpa500::Model::Kpa500 => (500.0, 600.0, meters::AMP_FULL_SCALE_W), // (as its own bar)
        kpa500::Model::Kpa1500 => (1500.0, 1700.0, meters::AMP15_FULL_SCALE_W),
    };
    let zones = [
        (0.0, rated, egui::Color32::from_rgb(70, 200, 110)),
        (rated, high, egui::Color32::from_rgb(245, 205, 60)),
        (high, full, egui::Color32::from_rgb(240, 95, 80)),
    ];
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 34.0), egui::Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, 4.0, egui::Color32::from_gray(150));
    let x = |w: f32| rect.left() + rect.width() * (w / full).clamp(0.0, 1.0);
    let now = watts.unwrap_or(0.0);
    for (from, to, color) in zones {
        if now > from {
            let part = egui::Rect::from_x_y_ranges(x(from)..=x(now.min(to)), rect.y_range());
            // (round only where the bar's own ends are)
            let mut r = egui::Rounding::ZERO;
            if from == 0.0 {
                (r.nw, r.sw) = (4.0, 4.0);
            }
            if now >= full && to == full {
                (r.ne, r.se) = (4.0, 4.0);
            }
            p.rect_filled(part, r, color);
        }
    }
    let text = watts.map_or("--".into(), |w| format!("{:.0} W", w.max(peak)));
    if watts.is_some() && peak > 1.0 {
        p.line_segment(
            [egui::pos2(x(peak), rect.top()), egui::pos2(x(peak), rect.bottom())],
            egui::Stroke::new(3.0_f32, egui::Color32::BLACK),
        );
    }
    // The font has no bold: drawn twice, a little apart
    for dx in [-0.5, 0.5] {
        p.text(rect.center() + egui::vec2(dx, 0.0), egui::Align2::CENTER_CENTER, &text, egui::FontId::proportional(24.0), egui::Color32::BLACK);
    }
}

/// Setup's left column: text in it wraps at this width, and so cannot widen the window
const SETUP_COL_W: f32 = 345.0;

/// A name (a sound device's) cut to what fits a drop-down list in Setup
fn fit_name(ui: &egui::Ui, name: &str) -> String {
    const MOST: f32 = 240.0;
    let font = egui::TextStyle::Button.resolve(ui.style());
    let mut w = 0.0;
    let fits = ui.fonts(|f| {
        name.chars()
            .take_while(|c| {
                w += f.glyph_width(&font, *c);
                w <= MOST
            })
            .count()
    });
    if fits == name.chars().count() {
        name.to_string()
    } else {
        format!("{}\u{2026}", name.chars().take(fits.saturating_sub(1)).collect::<String>().trim_end())
    }
}

fn status_line(ui: &mut egui::Ui, color: egui::Color32, text: &str) {
    ui.horizontal_top(|ui| {
        ui.colored_label(widgets::readable(color), "●");
        ui.add(egui::Label::new(text).wrap());
    });
}
fn queue_cat(cmds: &mut Vec<SerialCmd>, settle: &mut bool, text: String, changes_band: bool) {
    if *settle {
        cmds.push(SerialCmd::Pause(500));
    }
    *settle = changes_band;
    cmds.push(SerialCmd::Write(text));
}

/// "14074.5" (kHz) -> 14_074_500 (Hz). Accepts "," as the decimal mark.
fn parse_khz(text: &str, can_tune: impl Fn(i64) -> bool) -> Result<i64, String> {
    let t = text.trim().replace(',', ".");
    if t.is_empty() {
        return Err("Enter a frequency in kHz".to_string());
    }
    let khz: f64 = t
        .parse()
        .map_err(|_| format!("\"{}\" is not a number", text.trim()))?;
    let hz = (khz * 1000.0).round() as i64;
    if !can_tune(hz) {
        return Err(match comms::band_name_of(rigctl::band_of_hz(hz)) {
            Some(band) => format!("{} is not ticked in Setup (Radio)", band),
            None => "Enter a frequency between 100 and 60000 kHz, or on a band ticked in Setup"
                .to_string(),
        });
    }
    Ok(hz)
}

/// Mouse-wheel notches this frame (up positive): one per wheel click, or per touchpad
/// scroll event.
fn wheel_notches(ctx: &egui::Context) -> i64 {
    ctx.input(|i| {
        i.events
            .iter()
            .map(|e| match e {
                egui::Event::MouseWheel { unit, delta, .. } => match unit {
                    egui::MouseWheelUnit::Line | egui::MouseWheelUnit::Page => {
                        let n = delta.y.round() as i64;
                        if n == 0 {
                            delta.y.signum() as i64
                        } else {
                            n
                        }
                    }
                    // Touchpads report pixels: one step per event, by direction
                    egui::MouseWheelUnit::Point => delta.y.signum() as i64,
                },
                _ => 0,
            })
            .sum()
    })
}

/// This frame's rig readings that the K3 LCD shows.
#[derive(Clone, Copy)]
struct Live {
    freq: i64,
    freq_b: i64,
    is_tx: bool,
    s_bars: f32,
    pwr_bars: f32,
}

/// Smallest window (inner size, points). In the LCD-only view the height minimum shrinks to
/// what the LCD needs at MIN_WIN_W (see `draw_k3_display`).
const MIN_WIN_W: f32 = 840.0;
/// pc_speaker's word for "this PC's default output" ("" there means none)
const DEFAULT_SPEAKER: &str = "(default)";
const MIN_WIN_H: f32 = 580.0;
/// Absolute floor for a remembered window height; the per-view minimum is applied at runtime.
const MIN_WIN_H_FLOOR: f32 = 300.0;

/// Height of the K3 LCD when it sits in the bottom deck beside the P3.
const DECK_LCD_H: f32 = 150.0;
/// ... and of the Audio deck there
const DECK_AUDIO_H: f32 = 170.0;
/// ... and of the CW skimmer's: a heading and its lines
const DECK_SKIM_H: f32 = 22.0 + SKIM_ROW_H * skimmer::LINES as f32 + 8.0;
const SKIM_ROW_H: f32 = 25.0;

struct ElecraftP3App {
    config: AppConfig,
    rig_state: Arc<Mutex<RigState>>,
    // Last mouse-wheel frequency sent from a VFO card (VFO, Hz, when), so quick
    // wheel notches add up before the rig reports the new frequency back
    wheel_pending: Option<(TuneTarget, i64, Instant)>,
    // Filter control on the K3 LCD passband: the wheel adjusts SHIFT (true) or WIDTH,
    // and the last value sent (shift?, Hz, when) so quick notches add up
    filter_adjust_shift: bool,
    filter_pending: Option<(bool, u32, Instant)>,
    // Filter control under VFO A: a drag in progress, when it last sent, and the band /
    // mode the filter was last read for (it is read again when they change)
    // One per filter control: [VFO A, VFO B]
    pb_drag: [Option<PbDrag>; 2],
    // VFO B's filter shift being set / read through BSET (K3)
    bset_job: Option<BsetJob>,
    // VFO B's band and mode its filter was last read for
    pb_seen_b: Option<(Option<u8>, Option<u8>)>,
    pb_last_send: Instant,
    pb_seen: Option<(Option<u8>, Option<u8>)>,
    serial_tx: Sender<SerialCmd>,
    video_rx: Receiver<VideoFrame>,
    video_status_rx: Receiver<VideoStatus>,
    video_source_tx: Sender<u32>,
    video_texture: Option<egui::TextureHandle>,
    video_connected: bool,
    video_status_msg: String,

    // UI & Control State
    available_ports: Vec<String>,
    available_cameras: Vec<u32>,
    span_hz: i64,
    /// The FT-710 was last told another span by Ctrl + wheel
    scope_zoom_at: Option<Instant>,
    active_span_label: String,
    // I/Q panadapter (sound card): capture / FFT worker, waterfall, input names for Setup
    iq: iq::IqMonitor,
    // Two PCs (remote.rs): the link to the base when this is the remote; sharing this PC's
    // radio when this is the base, and what its remote last wanted read from the radio
    link: remote::Link,
    /// The window is minimized
    minimized: bool,
    /// The link's sound counts a second apart, for the last 30 s
    link_history: std::collections::VecDeque<(Instant, remote::SoundStats, Option<remote::SoundStats>)>,
    // The base's sound at the remote: on the speaker, and to programs such as WSJT-X
    speaker: audio::Output,
    feed: audio::Output,
    // ...and on the speaker, what such a program sends
    monitor: audio::Output,
    // At the base: the remote's sound, into the radio
    radio_out: audio::Output,
    /// App Audio Interface at the shack: the output into the cable, what reads the radio and
    /// the cable's other end, and what joins them (programs.rs)
    app_out: audio::Output,
    app_radio_in: Option<(String, remote::SoundJob)>,
    app_in: Option<(String, remote::SoundJob)>,
    programs: programs::Programs,
    /// Since when nothing has come out of the apps' cable
    app_silent: Option<Instant>,
    // Since when SPLIT has the VFOs on different bands
    split_since: Option<Instant>,
    /// At the shack: the radio's sound on this PC's speaker (pc_speaker), and what reads it
    pc_out: audio::Output,
    pc_in: Option<(String, remote::SoundJob)>,
    // The PTT button at the remote is on; the space bar must be let go first (the base ended
    // what it keyed)
    ptt_click: bool,
    space_dead: std::cell::Cell<bool>,
    out_devices: Vec<String>,
    base: remote::Base,
    base_wants: remote::Wants,
    /// At the remote: when the KAT500's TUNE was clicked
    kat_asked: Option<Instant>,
    /// At the remote: Windows' default sound output, and when it was looked up
    default_out: (String, Option<Instant>),
    speaker_is_cable: bool,
    /// The radio was asked whether it transmits, for a wish for OPER
    kpa_asked: bool,
    /// The GPA100 was in use with the rig last frame
    gpa_was_used: bool,
    /// RF power: the amplifier watch, the last wheel step (shown until the radio answers)
    /// and the text being typed in place of the readout
    power_watch: power::Watch,
    power_kept: power::Kept,
    kpa_was_oper: bool,
    power_pending: Option<(f32, Instant)>,
    power_edit: Option<String>,
    // The same for the sound levels, by `Level`
    level_pending: [Option<(u16, Instant)>; 3],
    level_edit: Option<(Level, String)>,
    power_note: Option<(String, Instant)>,
    // At the remote: how often the base had unkeyed us when last looked, and when the radio
    // was last seen sending our CW
    base_trips: u32,
    // ...what WSJT-X here is set to, (mode, call), and what became of its last contact
    wsjtx_now: (String, String),
    wsjtx_logged: Option<String>,
    cw_seen_tx: Option<Instant>,
    // ...and was last seen transmitting at all (for the sidetone)
    side_at: Option<Instant>,
    iq_view: iq::IqView,
    iq_devices: Vec<String>,
    // CW decoded from the radio's audio (see sync_cw_decode)
    cw_listener: cwlisten::CwListener,
    scope: scope::Scope,
    skimmer: skimmer::Skimmer,
    drift: drift::DriftMeter,
    /// The last of its results that was used
    drift_used: u64,
    /// When it was last given the spots
    skim_spots: Instant,
    /// At a remote the link hands its sound to `scope`
    scope_on_link: bool,
    // Result of the last "Centre on carrier" (shown in Setup)
    iq_note: String,
    // I/Q display markers A and B (the app keeps them; with a P3 the P3 does): where each
    // was left, and whether it is on screen. active_marker is the one clicks move.
    iq_mkr: [Option<i64>; 2],
    iq_mkr_shown: [bool; 2],
    egui_ctx: egui::Context,
    active_marker: ActiveMarker,
    // Which VFO the mouse tunes (click / scroll on the panadapter)
    tune_target: TuneTarget,
    // Click-and-drag tuning on the panadapter
    drag_anchor: Option<i64>,    // P3 centre frequency frozen at drag start
    drag_wanted: Option<i64>,    // latest frequency under the pointer
    drag_last_freq: Option<i64>, // last frequency actually sent
    drag_last_send: Instant,
    // TUNE toggle (SWH16; starts the K3 TUNE carrier, RX; stops it)
    /// Scope frames averaged into each waterfall line (shared with its reader)
    scope_avg: Arc<AtomicU32>,
    tune_on: bool,
    tune_seen_tx: bool,
    // Frequency entry pop-up (double-click a VFO card)
    freq_dialog: Option<FreqDialog>,
    // Band / mode of VFO B as reported by the rig
    vfo_b_band: Option<u8>,
    vfo_b_mode: Option<u8>,
    // K3 sub receiver state (SB;)
    sub_on: bool,
    // VFO A / VFO B lock (LK; / LK$;): a locked VFO cannot be tuned from the app
    lock_a: bool,
    lock_b: bool,
    // WR9R antenna switch + KAT500 tuner pop-out window
    station: station::StationPanel,
    // At a remote: whether the base has the antenna switch and the KAT500, as it last said
    base_station: (bool, bool),
    // Xiegu GPA100 amplifier over Bluetooth (AMP button; set up in Setup)
    amp: amp::Amp,
    // ATU-100 tuner over Bluetooth (Tuner button; set up in Setup), and its window
    atu: atu::Atu,
    atu_was_used: bool,
    atu_open: bool,
    atu_height: f32,
    atu_settle: u8,
    kpa: kpa500::Kpa,
    /// The KPA500's window
    kpa_open: bool,
    // The antenna analyzer's window and what it is doing
    ana: Ana,
    /// Its window's inner height, and frames left in which it is put to its place
    kpa_height: f32,
    /// The KPA1500's address while it is typed in Setup
    kpa15_host: Option<String>,
    kpa_settle: u8,
    // Setup window (serial / video settings + optional Hamlib server)
    setup_open: bool,
    /// The name being typed for a rig, and whether it is a new one (else a rename)
    rig_name: Option<(String, bool)>,
    /// The window's title now
    title: String,
    rigctl: rigctl::RigctlServer,
    // Optional client link to N3FJP's TCP API
    n3fjp: n3fjp::N3fjpLink,
    // N3FJP's entry boxes, mirrored under the panadapter / meters
    log_line: logline::LogLine,
    /// The power for its POWER box
    log_power: power::LogPower,
    log_power_now: Option<String>,
    kpa_peak: power::PeakHold,
    // The log line used Enter / Esc this frame (the app's own handling skips it)
    log_line_took_key: bool,
    // PstRotatorAz link for the compass, the space kept for it at the right edge, and the
    // N3FJP bearing last turned to in AUTO: (call, degrees)
    rotator: rotator::RotatorLink,
    compass_slot: Option<egui::Rect>,
    // The rotator meter's needle on its way: its place on the scale
    rotator_needle: Option<f32>,
    /// The width the menu row needs with everything in it (it depends on what its lists say)
    menu_row_w: f32,
    // and the least it can do with, once seen
    menu_row_least: f32,
    rotator_auto_sent: Option<(String, u32)>,
    // A bearing that came up on a band without the rotator
    rotator_off_band: rotator::OffBand,
    // A bearing clicked on the compass, and N3FJP's bearing when it was clicked: it is
    // used in place of N3FJP's until N3FJP gives a new one (or a right-click drops it).
    rotator_click: Option<(u32, Option<(String, u32)>)>,
    // The central area (spectrum / waterfall, or the K3 display), for frames drawn over it
    central_rect: Option<egui::Rect>,
    // The log line's CALL and since when it has been that (searched once it settles), and
    // the call last searched for in N3FJP's log
    history_seen: (String, Instant),
    history_asked: String,
    // The call whose frame was closed with its X
    history_closed: String,
    // DX spots from every feed (N3FJP, DX cluster, POTA), drawn as flags on the panadapter
    spots: spots::SpotList,
    cluster: feeds::Feed,
    pota: feeds::Feed,
    // "DX spot feeds & filters" window
    spot_settings_open: bool,
    // Lightning alert (NOAA GOES GLM)
    lightning: lightning::LightningMonitor,
    lightning_settings_open: bool,
    // The warning on screen, and when it opened (it closes itself after 10 s)
    lightning_popup: Option<(lightning::Alert, Instant)>,
    // When the last real warning opened, for the repeat interval
    lightning_last_popup: Option<Instant>,
    // CW messages and keyboard sending through the K3's keyer (KY)
    cw: cw::CwKeyer,
    cw_settings_open: bool,
    cw_type_open: bool,
    cw_type_text: String,
    // A message waiting for N3FJP's Call field: (text, when the field was asked for)
    cw_waiting_call: Option<(String, Instant)>,
    // The last call known: N3FJP's Call field or a double-clicked spot
    cw_last_call: String,
    // A short note for the CW bar (e.g. why an F-key did nothing), and when it was set
    cw_note: Option<(String, Instant)>,
    // When N3FJP's serial number was last taken over (to spot a newer report)
    cw_serial_seen: Option<Instant>,
    // The serial number sent for {NR} in the QSO under way, and to which call: sending
    // {NR} uses up the number (the next QSO gets one more), a repeat to the same call
    // sends it again, and clearing the QSO unlogged gives it back
    cw_nr_sent: Option<(String, u32)>,
    // Outcome of the last Enter-to-log (text, logged?, when), shown in the top bar
    log_note: Option<(String, bool, Instant)>,
    cw_decode_active: Arc<AtomicBool>,
    meter_poll_active: Arc<AtomicBool>,
    // P3 fitted: video capture and P3 polling run only while this is set
    p3_active: Arc<AtomicBool>,
    // K3 LCD on screen: the serial worker polls its annunciators
    lcd_active: Arc<AtomicBool>,
    // I/Q panadapter on screen: the serial worker polls the filter for its passband bars
    passband_active: Arc<AtomicBool>,
    // The radio is a KX3 (different meter reads; see comms::serial_worker)
    kx3_active: Arc<AtomicBool>,

    // Meter Smoothing & Peak-Hold Ballistics
    meters: MeterBallistics,

    // Slider sync flags
    l_slider_ready: bool,
    r_slider_ready: bool,
    ignore_poll_until: Instant,
    hover_freq: Option<i64>,
    // Last spot flag clicked (call, frequency, when). Its first click tunes and the P3
    // re-centres, so the flag may have moved away by the second click of a double-click.
    spot_click: Option<(spots::Spot, Instant)>,
    // Minimum window height this frame's view wants, and the one last sent to the OS
    min_win_h: f32,
    min_win_h_sent: f32,
    running: Arc<AtomicBool>,
}

impl ElecraftP3App {
    fn new(cc: &eframe::CreationContext<'_>, config: AppConfig) -> Self {
        Self::apply_theme(&cc.egui_ctx, config.dark_mode);

        let running = Arc::new(AtomicBool::new(true));
        let scope_avg = Arc::new(AtomicU32::new(config.scope_avg));
        // The decoder runs only in CW mode (see sync_cw_decode), so it starts off until the
        // radio has reported its mode
        let cw_decode_active = Arc::new(AtomicBool::new(false));
        // The K3 display (no P3) shows the rig's bargraph, so it needs meter polling too
        let meter_poll_active = Arc::new(AtomicBool::new(config.meters_polled()));
        let p3_active = Arc::new(AtomicBool::new(config.p3_present));
        let lcd_active = Arc::new(AtomicBool::new(config.lcd_shown()));
        let passband_active = Arc::new(AtomicBool::new(config.iq_active()));
        let kx3_active = Arc::new(AtomicBool::new(config.radio != Radio::K3));
        let rig_state = Arc::new(Mutex::new(RigState {
            has_2m: config.has_2m,
            ..RigState::default()
        }));
        let (serial_tx, serial_rx) = mpsc::channel::<SerialCmd>();
        let (video_tx, video_rx) = mpsc::channel::<VideoFrame>();
        let (video_status_tx, video_status_rx) = mpsc::channel::<VideoStatus>();
        let (video_source_tx, video_source_rx) = mpsc::channel::<u32>();

        let available_ports: Vec<String> = serialport::available_ports()
            .unwrap_or_default()
            .into_iter()
            .map(|p| p.port_name)
            .collect();

        let available_cameras = detect_cameras();
        let amp_ptt_ble = config.amp_ptt_ble;

        // Spawn Serial CAT + K3 Meter Background Thread
        let rig_clone = Arc::clone(&rig_state);
        let run_serial = Arc::clone(&running);
        let cw_flag_clone = Arc::clone(&cw_decode_active);
        let meter_poll_clone = Arc::clone(&meter_poll_active);
        let p3_serial = Arc::clone(&p3_active);
        let lcd_serial = Arc::clone(&lcd_active);
        let passband_serial = Arc::clone(&passband_active);
        let kx3_serial = Arc::clone(&kx3_active);
        let init_target = config.cat_target();
        let iq = iq::IqMonitor::new();
        let (speaker, feed) = (audio::Output::default(), audio::Output::default());
        let monitor = audio::Output::default();
        let players = [Arc::clone(&speaker.player), Arc::clone(&feed.player)];
        let link = remote::Link::new(iq.tap(), players, Arc::clone(&monitor.player), cc.egui_ctx.clone());
        let link_serial = link.clone();

        thread::spawn(move || {
            cat_worker(
                init_target,
                serial_rx,
                rig_clone,
                cw_flag_clone,
                meter_poll_clone,
                p3_serial,
                lcd_serial,
                passband_serial,
                kx3_serial,
                link_serial,
                run_serial,
            );
        });

        // Spawn Video Capture Background Thread with clean stop_stream recovery
        let run_video = Arc::clone(&running);
        let p3_video = Arc::clone(&p3_active);
        let init_cam = config.video_source;
        let video_ctx = cc.egui_ctx.clone();
        thread::spawn(move || {
            video_worker(
                init_cam,
                video_source_rx,
                video_tx,
                video_status_tx,
                run_video,
                p3_video,
                video_ctx,
            );
        });

        cc.egui_ctx
            .send_viewport_cmd(egui::ViewportCommand::WindowLevel(if config.stay_on_top {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            }));

        // One spot list for all feeds. The feeds have no backlog of their own (except
        // the cluster's sh/dx), so bring back the spots saved last time that are still
        // within the age limit.
        let spot_list = spots::SpotList::default();
        spot_list.restore(config.spot_max_age());

        let (radio_out, app_out) = (audio::Output::default(), audio::Output::default());
        let programs = programs::Programs::new(
            serial_tx.clone(),
            Arc::clone(&rig_state),
            Arc::clone(&radio_out.player),
            Arc::clone(&app_out.player),
        );
        let power_kept = power::Kept::new(config.kpa_power_before.clone(), config.kpa_most());
        let mut app = Self {
            config,
            rig_state,
            wheel_pending: None,
            filter_adjust_shift: false,
            filter_pending: None,
            pb_drag: [None, None],
            bset_job: None,
            pb_seen_b: None,
            pb_last_send: Instant::now(),
            pb_seen: None,
            serial_tx,
            video_rx,
            video_status_rx,
            video_source_tx,
            video_texture: None,
            video_connected: false,
            video_status_msg: "VID: Initializing...".to_string(),
            available_ports,
            available_cameras,
            span_hz: 50_000,
            scope_zoom_at: None,
            active_span_label: "100K".to_string(),
            iq,
            link,
            minimized: false,
            link_history: Default::default(),
            speaker,
            feed,
            monitor,
            radio_out,
            app_out,
            app_radio_in: None,
            app_in: None,
            programs,
            app_silent: None,
            split_since: None,
            pc_out: Default::default(),
            pc_in: None,
            ptt_click: false,
            space_dead: Default::default(),
            out_devices: Vec::new(),
            base: Default::default(),
            base_wants: Default::default(),
            kat_asked: None,
            default_out: Default::default(),
            speaker_is_cable: false,
            kpa_asked: false,
            gpa_was_used: false,
            power_watch: power::Watch::default(),
            power_kept,
            kpa_was_oper: false,
            power_pending: None,
            power_edit: None,
            level_pending: [None; 3],
            level_edit: None,
            power_note: None,
            base_trips: 0,
            wsjtx_now: Default::default(),
            wsjtx_logged: None,
            cw_seen_tx: None,
            side_at: None,
            iq_view: iq::IqView::new(),
            iq_devices: Vec::new(),
            cw_listener: Default::default(),
            scope: Default::default(),
            skimmer: Default::default(),
            drift: Default::default(),
            drift_used: 0,
            skim_spots: Instant::now(),
            scope_on_link: false,
            iq_note: String::new(),
            iq_mkr: [None, None],
            iq_mkr_shown: [false, false],
            egui_ctx: cc.egui_ctx.clone(),
            active_marker: ActiveMarker::None,
            tune_target: TuneTarget::A,
            drag_anchor: None,
            drag_wanted: None,
            drag_last_freq: None,
            drag_last_send: Instant::now(),
            scope_avg,
            tune_on: false,
            tune_seen_tx: false,
            freq_dialog: None,
            vfo_b_band: None,
            vfo_b_mode: None,
            sub_on: false,
            lock_a: false,
            lock_b: false,
            station: station::StationPanel::new(Arc::clone(&running)),
            base_station: (false, false),
            amp: amp::Amp::new(amp_ptt_ble),
            atu: Default::default(),
            atu_was_used: false,
            atu_open: false,
            atu_height: 140.0,
            atu_settle: KPA_SETTLE,
            kpa: Default::default(),
            kpa_open: false,
            ana: Ana::default(),
            kpa_height: 140.0,
            kpa15_host: None,
            kpa_settle: KPA_SETTLE,
            setup_open: false,
            rig_name: None,
            title: String::new(),
            rigctl: rigctl::RigctlServer::new(),
            n3fjp: n3fjp::N3fjpLink::new(spot_list.clone()),
            log_line: logline::LogLine::default(),
            log_power: power::LogPower::default(),
            log_power_now: None,
            kpa_peak: power::PeakHold::new(Instant::now()),
            log_line_took_key: false,
            rotator: rotator::RotatorLink::default(),
            compass_slot: None,
            rotator_needle: None,
            menu_row_w: 0.0,
            menu_row_least: 0.0,
            rotator_auto_sent: None,
            rotator_off_band: rotator::OffBand::default(),
            rotator_click: None,
            central_rect: None,
            history_seen: (String::new(), Instant::now()),
            history_asked: String::new(),
            history_closed: String::new(),
            cluster: feeds::Feed::new("DX cluster", spot_list.clone()),
            pota: feeds::Feed::new("POTA", spot_list.clone()),
            spots: spot_list,
            spot_settings_open: false,
            lightning: lightning::LightningMonitor::new(),
            lightning_settings_open: false,
            lightning_popup: None,
            lightning_last_popup: None,
            cw: cw::CwKeyer::new(),
            cw_settings_open: false,
            cw_type_open: false,
            cw_type_text: String::new(),
            cw_waiting_call: None,
            cw_last_call: String::new(),
            cw_note: None,
            cw_serial_seen: None,
            cw_nr_sent: None,
            log_note: None,
            cw_decode_active,
            meter_poll_active,
            p3_active,
            lcd_active,
            passband_active,
            kx3_active,
            meters: MeterBallistics::new(),
            l_slider_ready: false,
            r_slider_ready: false,
            ignore_poll_until: Instant::now(),
            hover_freq: None,
            spot_click: None,
            min_win_h: MIN_WIN_H,
            min_win_h_sent: 0.0,
            running,
        };
        app.kpa.start(Arc::clone(&app.running), app.egui_ctx.clone());
        app.kpa_port();
        app.gpa_was_used = app.config.gpa_used;
        if app.config.gpa_used && app.config.amp_enabled {
            if let Some(addr) = app.config.amp_address.clone() {
                app.amp.connect(&addr);
            }
        }
        if app.config.hamlib_enabled {
            app.start_rigctl();
        }
        if app.config.n3fjp_enabled {
            app.start_n3fjp();
        }
        if app.config.rotator_enabled {
            app.start_rotator();
        }
        if app.config.cluster_enabled {
            app.start_cluster();
        }
        if app.config.pota_enabled {
            app.start_pota();
        }
        if app.config.lightning_enabled {
            app.start_lightning();
        }
        if app.config.share_enabled {
            app.start_sharing();
        }
        if app.config.iq_active() {
            app.start_iq();
        }
        app
    }

    /// Let a remote in (see remote.rs), with the current settings.
    fn start_sharing(&mut self) {
        self.base.start(
            self.config.share_port,
            &self.config.share_password,
            Arc::clone(&self.rig_state),
            self.serial_tx.clone(),
            self.iq.tap(),
            Arc::clone(&self.radio_out.player),
            self.station.tuner(),
            self.kpa.clone(),
            self.egui_ctx.clone(),
        );
    }

    /// Every frame, with two PCs. The remote takes over what radio the base has and tells it
    /// what is on this screen; the base says what it has, and reads for the remote too.
    /// At the remote: the base is there and lets us transmit. Says why not, if asked to.
    fn remote_may_tx(&self, say: bool) -> bool {
        let ok = self.link.is_connected() && self.link.info().is_some_and(|i| i.may_tx);
        if !ok && say {
            self.link.set_note("The base does not let the remote transmit (its Setup)");
        }
        ok
    }

    /// VFO A is in a voice mode
    fn voice_mode(&self) -> bool {
        matches!(self.rig_state.lock().unwrap().mode_a, Some(1) | Some(2) | Some(4) | Some(5))
    }

    /// At the remote: PTT is on, by the button or the space bar. (Not the space bar while any
    /// box is being typed in, nor with the window in the background.)
    fn talks(&self) -> bool {
        let down = self.egui_ctx.input(|i| i.key_down(egui::Key::Space));
        if !down {
            self.space_dead.set(false);
        }
        let space = self.config.remote_space_ptt
            && down
            && !self.space_dead.get()
            && !self.egui_ctx.wants_keyboard_input()
            && self.egui_ctx.input(|i| i.focused);
        (self.ptt_click || space)
            && !self.tune_on
            && self.voice_mode()
            && self.remote_may_tx(false)
            && self.link.info().is_some_and(|i| i.tx_problem.is_empty())
    }

    /// A level bar: -50 dB to full scale
    fn level_bar(ui: &mut egui::Ui, level: f32, width: f32) {
        let part = (1.0 + 20.0 * level.max(1e-5).log10() / 50.0).clamp(0.0, 1.0);
        let color = if level >= 0.98 { widgets::TX_COLOR } else { egui::Color32::from_rgb(60, 190, 110) };
        // (drawn here: a ProgressBar shows a stub even at nothing)
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, 10.0), egui::Sense::hover());
        ui.painter().rect_filled(rect, 2.0, ui.visuals().extreme_bg_color);
        if part > 0.0 {
            let full = egui::Rect::from_min_size(rect.min, egui::vec2(width * part, 10.0));
            ui.painter().rect_filled(full, 2.0, color);
        }
        resp.on_hover_text(if part > 0.0 {
            format!("{:.0} dB", 20.0 * level.max(1e-5).log10())
        } else {
            "no sound".to_string()
        });
    }

    /// At the remote: a call picked in WSJT-X goes in the log line, as if typed there, so that
    /// N3FJP looks it up and the earlier contacts show. A contact logged in WSJT-X is logged by
    /// N3FJP itself when it listens to WSJT-X; when nobody does, by way of its API.
    fn wsjtx_frame(&mut self) {
        for r in self.link.wsjtx_said() {
            match r {
                wsjtx::Report::Status { mode, dx_call } => {
                    let new = !dx_call.is_empty() && dx_call != self.wsjtx_now.1;
                    if new && self.n3fjp.is_connected() {
                        let radio_mode = self.rig_state.lock().unwrap().mode_a;
                        self.n3fjp.send_call(&dx_call, &mode, radio_mode);
                        self.cw_last_call = dx_call.clone();
                    }
                    // (kept for later while N3FJP is not there yet)
                    if !new || self.n3fjp.is_connected() {
                        self.wsjtx_now = (mode, dx_call);
                    }
                }
                wsjtx::Report::Logged { adif } => {
                    let unheard = self.link.info().is_some_and(|i| !i.wsjtx_problem.is_empty());
                    self.wsjtx_logged = Some(if !unheard {
                        "last contact left to N3FJP's own WSJT-X listener".into()
                    } else if self.n3fjp.is_connected() {
                        self.n3fjp.add_adif(&adif);
                        "last contact logged through Radio Head".into()
                    } else {
                        "\u{26a0} last contact NOT logged: the N3FJP link is off".into()
                    });
                }
                wsjtx::Report::Other => {}
            }
        }
    }

    /// At the remote: how WSJT-X, VARA and the like are connected here, piece by piece.
    /// The laptop: how the sound fares over the link, both ways, in the last 30 s
    fn link_row(&mut self, ui: &mut egui::Ui) {
        let (now_in, now_out) = self.link.sound_stats();
        let h = &mut self.link_history;
        if h.back().is_none_or(|b| b.0.elapsed() >= Duration::from_secs(1)) {
            h.push_back((Instant::now(), now_in, now_out));
            while h.len() > 31 {
                h.pop_front();
            }
        }
        let Some((_, then_in, then_out)) = h.front().copied() else { return };
        let amber = egui::Color32::from_rgb(230, 170, 40);
        let small = |t: String| egui::RichText::new(t).small();
        // One way's text, and whether it shows trouble
        let part = |now: remote::SoundStats, then: remote::SoundStats| -> Option<(String, bool)> {
            let slots = now.slots.checked_sub(then.slots)?;
            if slots == 0 {
                return None;
            }
            let pc = |n: u64, t: u64| 100.0 * n.saturating_sub(t) as f64 / slots as f64;
            let (lost, late, copy) = (pc(now.lost, then.lost), pc(now.late, then.late), pc(now.from_copy, then.from_copy));
            let dry = now.underruns.saturating_sub(then.underruns);
            Some((
                format!("lost {:.1}%  late {:.1}%  saved by copy {:.1}%  ran dry {}  buffer {} ms", lost, late, copy, dry, now.wait_ms),
                lost > 0.0 || dry > 0,
            ))
        };
        ui.horizontal(|ui| {
            ui.label(small("Link, last 30 s:".into()).strong()).on_hover_text(
                "How the sound fares on the network. Lost: 5 ms pieces that never came in time and were \
                 played as silence. Late: pieces that came after that. Saved by copy: lost pieces whose \
                 copy, sent a moment later, filled in. Ran dry: the player had nothing to play in the \
                 middle of a sound. Buffer: what is kept waiting, grown as the network needs.",
            );
            for (name, now, then) in [("receive", Some(now_in), Some(then_in)), ("transmit", now_out, then_out)] {
                let (Some(now), Some(then)) = (now, then) else { continue };
                if let Some((text, bad)) = part(now, then) {
                    let t = small(format!("{}: {}", name, text));
                    ui.label(if bad { t.color(widgets::readable(amber)) } else { t });
                    ui.separator();
                }
            }
        });
    }

    fn programs_row(&mut self, ui: &mut egui::Ui) {
        let clients = self.rigctl.client_count();
        let (to, from) = (self.config.remote_feed.clone(), self.config.remote_programs.clone());
        let reports = self.link.logger_counts();
        if clients == 0 && to.is_empty() && from.is_empty() && reports.0 == 0 {
            return;
        }
        let amber = egui::Color32::from_rgb(230, 170, 40);
        let green = egui::Color32::from_rgb(60, 190, 110);
        let short = |d: &str| d.split('(').next().unwrap_or(d).trim().chars().take(18).collect::<String>();
        let small = |t: String| egui::RichText::new(t).small();
        ui.horizontal(|ui| {
            ui.label(small("WSJT-X / VARA:".into()).strong());
            // 1. Rig control
            if !self.rigctl.is_running() {
                ui.label(small("Hamlib server is off (Setup)".into()).color(widgets::readable(amber)));
            } else if clients == 0 {
                ui.label(small(format!("no program on Hamlib :{}", self.config.hamlib_port)).color(widgets::readable(amber)));
            } else {
                ui.label(small(format!("{} on Hamlib", clients)).color(widgets::readable(green)));
            }
            ui.separator();
            // 2. Received sound to it
            if to.is_empty() {
                ui.label(small("receive: choose \"Sound to WSJT-X\" in Setup".into()).color(widgets::readable(amber)));
            } else {
                let problem = self.feed.problem();
                let peak = self.feed.player.lock().unwrap().peak;
                ui.label(small(format!("receive to {}", short(&to)))).on_hover_text(
                    "The radio's sound going into the cable. In the program choose the cable's other end \
                     (CABLE Output) as its sound input.",
                );
                Self::level_bar(ui, peak, 70.0);
                if !problem.is_empty() {
                    ui.label(small(format!("\u{26a0} {}", problem)).color(widgets::readable(amber)));
                }
            }
            ui.separator();
            // 3. Its sound back, and PTT
            if from.is_empty() {
                ui.label(small("send: choose \"Sound from WSJT-X\" in Setup".into()).color(widgets::readable(amber)));
            } else if !self.remote_may_tx(false) {
                ui.label(small("send: not allowed by the base (its Setup)".into()).color(widgets::readable(amber)));
            } else {
                ui.label(small(format!("send from {}", short(&from)))).on_hover_text(
                    "What this program hears at the cable's end. In receive that is the radio's sound \
                     coming round: it shows that the cable works. While the program has PTT on it is \
                     the program's own sound, going to the radio.",
                );
                Self::level_bar(ui, self.link.program_level(), 70.0);
                let keyed = self.link.info().is_some_and(|i| i.keyed == Some(remote::Key::Data));
                if keyed {
                    ui.label(small("PTT on, sending".into()).color(widgets::readable(widgets::TX_COLOR)));
                } else {
                    ui.label(small("PTT off".into()).dim());
                }
                ui.separator();
                ui.label(small("monitor".into()));
                ui.scope(|ui| {
                    ui.spacing_mut().slider_width = 80.0;
                    let r = ui
                        .add(egui::Slider::new(&mut self.config.remote_monitor, 0.0..=1.0).show_value(false))
                        .on_hover_text(
                            "Hear on this PC's speaker what the program is sending. All the way left is \
                             off. Volume and Mute do not change it, and it does not change what is sent.",
                        );
                    if r.drag_stopped() || r.lost_focus() {
                        self.config.save();
                    }
                });
                let problem = self.link.out_problem();
                let base = self.link.info().map_or(String::new(), |i| i.tx_problem);
                if let Some(p) = [problem, base].into_iter().find(|p| !p.is_empty()) {
                    ui.label(small(format!("\u{26a0} {}", p)).color(widgets::readable(amber)));
                }
            }
        });
        if self.config.remote_logger {
            // 4. WSJT-X's reports, and the log
            let problem = self.link.logger_problem();
            ui.horizontal(|ui| {
                ui.label(small("WSJT-X to N3FJP:".into()).strong());
                if !problem.is_empty() {
                    ui.label(small(format!("\u{26a0} {}", problem)).color(widgets::readable(amber)));
                } else if reports.0 == 0 {
                    ui.label(
                        small("nothing heard from WSJT-X yet (its Settings > Reporting: UDP Server 127.0.0.1, port 2237)".into())
                            .color(widgets::readable(amber)),
                    );
                } else {
                    let (mode, call) = &self.wsjtx_now;
                    let call = if call.is_empty() { "no call picked" } else { call.as_str() };
                    ui.label(small(format!("heard: {} {}", mode, call)).color(widgets::readable(green))).on_hover_text(format!(
                        "{} reports passed on to the shack PC, {} answers from N3FJP",
                        reports.0, reports.1
                    ));
                    ui.separator();
                    if !self.n3fjp.is_connected() {
                        ui.label(small("turn on the N3FJP link in Setup to see earlier contacts".into()).color(widgets::readable(amber)));
                    } else {
                        ui.label(small("picked calls go in the log line".into()).dim());
                    }
                    if let Some(l) = &self.wsjtx_logged {
                        ui.separator();
                        ui.label(small(l.clone()));
                    }
                }
            });
            // 5. Programs that talk to N3FJP themselves
            ui.horizontal(|ui| {
                ui.label(small("VarAC, JS8Call to N3FJP:".into()).strong());
                match self.link.logger_talk() {
                    None => {
                        ui.label(small("nothing sent yet (N3FJP, TCP, 127.0.0.1, port 1100)".into()).dim());
                    }
                    Some(t) => {
                        let start: String = t.sent.chars().filter(|c| !c.is_control()).take(50).collect();
                        let answered = if t.answer.is_empty() { "no answer" } else { "N3FJP answered" };
                        ui.label(small(format!("sent {}\u{2026}, {}", start, answered)).color(widgets::readable(green))).on_hover_text(
                            format!("Sent:\n{}\n\nN3FJP's answer:\n{}", t.sent.trim(), if t.answer.is_empty() { "(none)" } else { t.answer.trim() }),
                        );
                    }
                }
            });
        }
        ui.add_space(2.0);
    }

    /// At the remote, in a voice mode: PTT, the space bar for it, and the microphone.
    fn ptt_row(&mut self, ui: &mut egui::Ui) {
        let amber = egui::Color32::from_rgb(230, 170, 40);
        let on = self.talks();
        ui.horizontal(|ui| {
            let text = egui::RichText::new(if on { "  TALKING  " } else { "     PTT     " }).size(20.0).strong();
            let mut b = egui::Button::new(if on { text.color(egui::Color32::WHITE) } else { text });
            if on {
                b = b.fill(widgets::TX_COLOR);
            }
            if ui.add(b).on_hover_text("Click to talk, click again to stop").clicked() {
                self.ptt_click = !self.ptt_click;
                if self.ptt_click {
                    let problem = self.link.info().map_or(String::new(), |i| i.tx_problem);
                    if !self.remote_may_tx(true) || !problem.is_empty() {
                        self.ptt_click = false;
                        if !problem.is_empty() {
                            self.link.set_note(&format!("No voice: {}", problem));
                        }
                    }
                }
            }
            if ui
                .checkbox(&mut self.config.remote_space_ptt, "SPACE talks")
                .on_hover_text(
                    "Hold the space bar to talk. It does nothing while a box (the log line, Setup) is \
                     being typed in, or while another window is in front.",
                )
                .changed()
            {
                self.config.save();
            }
            ui.separator();
            ui.label("Mic");
            ui.scope(|ui| {
                ui.spacing_mut().slider_width = 130.0;
                let r = ui
                    .add(egui::Slider::new(&mut self.config.remote_mic_gain, 0.0..=4.0).show_value(false))
                    .on_hover_text("Microphone gain. Aim for the middle of the bar, and watch the radio's ALC.");
                if r.drag_stopped() || r.lost_focus() {
                    self.config.save();
                }
            });
            // The level sent, in dB: -50 to 0
            Self::level_bar(ui, self.link.level(), 160.0);
            let problem = self.link.out_problem();
            if !problem.is_empty() {
                ui.label(egui::RichText::new(format!("⚠ {}", problem)).color(widgets::readable(amber)));
            }
        });
        ui.add_space(2.0);
    }

    /// At the remote: tell the base what is keyed here, every frame (see remote::Guard), and
    /// let go when the base has unkeyed us.
    fn remote_key(&mut self) {
        let info = self.link.info().filter(|_| self.link.is_connected());
        let trips = info.as_ref().map_or(0, |i| i.trips);
        if info.is_none() || trips > self.base_trips {
            if let Some(i) = info.as_ref() {
                self.link.set_note(&format!("Back to receive: {}", i.trip_why));
            }
            self.tune_on = false;
            self.ptt_click = false;
            self.space_dead.set(true);
            if self.cw.active_within(Duration::from_secs(30)) || self.cw_seen_tx.is_some() {
                self.cw_stop();
            }
            self.cw_seen_tx = None;
        }
        self.base_trips = trips;
        // CW is keyed until the radio has sent what it was given, not just until it has it
        let sending = self.rig_state.lock().unwrap().is_tx;
        if self.cw.active_within(Duration::from_secs(2)) || (sending && self.cw_seen_tx.is_some()) {
            self.cw_seen_tx = Some(Instant::now());
        } else if self.cw_seen_tx.is_some_and(|t| t.elapsed() > Duration::from_millis(1500)) {
            self.cw_seen_tx = None;
        }
        {
            let st = self.rig_state.lock().unwrap();
            let (pitch, wpm) = (st.cw_pitch_hz.unwrap_or(600), st.keyer_wpm.unwrap_or(20));
            drop(st);
            if sending {
                self.side_at = Some(Instant::now());
            }
            let mut p = self.speaker.player.lock().unwrap();
            (p.side.pitch, p.side.wpm) = (pitch as f32, wpm as f32);
            // (with full break-in the radio drops to receive between the dits)
            p.side.going = self.side_at.is_some_and(|t| t.elapsed() < Duration::from_millis(800));
            p.side.carrier = self.config.remote_sidetone && self.tune_on && sending;
            if self.cw_seen_tx.is_none() {
                p.side.clear();
            }
        }
        if !self.voice_mode() {
            self.ptt_click = false;
        }
        self.link.set_key(if self.tune_on {
            Some(remote::Key::Tune)
        } else if self.talks() {
            Some(remote::Key::Voice)
        } else {
            self.cw_seen_tx.map(|_| remote::Key::Cw)
        });
    }

    /// Where the KPA500 or KPA1500 is. Its COM port is never the radio's, and at a remote it is the
    /// base's.
    fn kpa_port(&self) {
        let c = &self.config;
        let radios = |port: &str| port == c.comm_port && c.cat_link != config::CatLink::Hamlib;
        if c.kpa15_used && !c.remote_on {
            let host = c.kpa15_host.trim();
            return if c.kpa15_sim {
                self.kpa.set_link(kpa500::Kind::Sim1500, Some(("simulation", 0)))
            } else if c.kpa15_net {
                self.kpa.set_link(kpa500::Kind::Net1500, (!host.is_empty()).then_some((host, c.kpa15_tcp as u32)))
            } else {
                let ours = !c.kpa15_port.is_empty() && !radios(&c.kpa15_port);
                self.kpa.set_link(kpa500::Kind::Com1500, ours.then_some((c.kpa15_port.as_str(), c.kpa15_rate)))
            };
        }
        let ours = !c.remote_on
            && c.kpa_used
            && !c.kpa_port.is_empty()
            && !radios(&c.kpa_port);
        self.kpa.set_link(kpa500::Kind::Kpa500, ours.then_some((c.kpa_port.as_str(), c.kpa_rate)));
    }

    /// The KPA500 to show: ours, or the base's
    fn kpa_view(&self) -> Option<kpa500::AmpView> {
        if self.config.remote_on {
            return self.link.amp().filter(|_| self.link.is_connected());
        }
        self.kpa.is_set_up().then(|| self.kpa.view())
    }

    /// The amplifier in use here, and the drive it allows (None: none, or this is the laptop,
    /// where the shack holds it)
    fn power_amp(&self) -> Option<power::Amp> {
        if self.config.remote_on {
            return None;
        }
        if self.kpa.is_set_up() {
            let v = self.kpa.view();
            if v.on && (v.operate || self.kpa.wants_operate()) {
                let most = self.config.kpa_most();
                return Some(power::Amp { name: v.kind.name(), most, lower_to: most, standby: true });
            }
        }
        if self.config.gpa_used && self.config.amp_enabled {
            let most = self.config.gpa_drive;
            return Some(power::Amp { name: "GPA100", most, lower_to: most / 2.0, standby: false });
        }
        None
    }

    /// The drive limit as the readout shows it: here, or the shack's KPA500 at the laptop
    fn power_limit(&self) -> Option<(f32, &'static str)> {
        if self.config.remote_on {
            return self.kpa_view().filter(|v| v.on && v.operate && v.most > 0.0).map(|v| (v.most, v.kind.name()));
        }
        self.power_amp().map(|a| (a.most, a.name))
    }

    /// Every frame: the shack holds the power to the amplifier's limit
    fn power_frame(&mut self) {
        // The GPA100 only on a rig that has it: connected or let go as the rig changes
        let gpa = self.config.gpa_used && !self.config.remote_on;
        if gpa != self.gpa_was_used {
            self.gpa_was_used = gpa;
            match (gpa, self.config.amp_enabled, self.config.amp_address.clone()) {
                (true, true, Some(addr)) => self.amp.connect(&addr),
                (false, _, _) => self.amp.disconnect(),
                _ => {}
            }
        }
        self.kpa.set_most(self.config.kpa_most());
        let amp = self.power_amp();
        power::set_cap(amp.as_ref().map(|a| a.most));
        let (watts, band, receives) = {
            let st = self.rig_state.lock().unwrap();
            (st.power.filter(|_| st.connected), st.band_a, st.connected && !st.is_tx)
        };
        let vhf = comms::is_vhf(band);
        let oper = amp.is_some() && self.kpa.view().operate;
        if oper && !std::mem::replace(&mut self.kpa_was_oper, oper) {
            self.power_watch.in_operate(Instant::now());
        }
        self.kpa_was_oper = oper;
        match self.power_watch.step(amp.as_ref(), watts, band, Instant::now()) {
            Some(power::Act::Set(w)) => {
                let name = amp.as_ref().map_or("", |a| a.name);
                // (not for the GPA100: with the AMP button off it may still be amplifying)
                if let Some(from) = watts.filter(|_| name.starts_with("KPA")) {
                    self.power_kept.lowered(band, from, w);
                }
                self.send_cat(&power::set(self.config.radio, w, vhf));
                self.power_note = Some((format!("Power lowered to {} for the {}", power::text(w), name), Instant::now()));
            }
            Some(power::Act::Standby) => {
                let most = self.config.kpa_most();
                let name = self.kpa.view().kind.name();
                self.kpa.standby(&format!("STBY: the radio's power went above {}", power::text(most)));
                self.power_note = Some((format!("{} to STBY: power above {}", name, power::text(most)), Instant::now()));
            }
            None => {}
        }
        if !self.config.remote_on {
            let v = self.kpa.view();
            let bypassed = receives && !v.operate && (v.on || v.off);
            match self.power_kept.step(amp.is_some(), bypassed, watts, band, Instant::now()) {
                Some(power::Back::Ask) => self.send_cat(power::ask(self.config.radio)),
                Some(power::Back::Set(w)) => {
                    self.send_cat(&power::set(self.config.radio, w, vhf));
                    self.power_note = Some((format!("Power back to {}: the {} is out of OPER", power::text(w), v.kind.name()), Instant::now()));
                }
                None => {}
            }
            if self.config.kpa_power_before != self.power_kept.before() {
                self.config.kpa_power_before = self.power_kept.before().to_vec();
                self.config.save();
            }
        }
        self.power_note.take_if(|n| n.1.elapsed() >= Duration::from_secs(10));
    }

    /// The RF power readout: the wheel steps it like a VFO, a click types a value
    fn power_readout(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let radio = self.config.radio;
        let (reported, vhf, connected) = {
            let st = self.rig_state.lock().unwrap();
            (st.power, comms::is_vhf(st.band_a), st.connected)
        };
        let range = power::range(radio, vhf);
        let limit = self.power_limit();
        let top = limit.map_or(range.max, |(m, _)| m.min(range.max));
        let size = egui::vec2(widgets::PILL_W, widgets::PILL_H);
        // Typing a value
        if let Some(mut text) = self.power_edit.take() {
            let r = ui.add_sized(size, egui::TextEdit::singleline(&mut text).horizontal_align(egui::Align::Center));
            r.request_focus();
            if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                if let Ok(w) = text.trim().trim_end_matches(['W', 'w']).trim().parse::<f32>() {
                    let w = power::snap(radio, w.min(top), vhf);
                    self.send_cat(&power::set(radio, w, vhf));
                    self.power_pending = Some((w, Instant::now()));
                }
            } else if !ui.input(|i| i.key_pressed(egui::Key::Escape)) && !r.lost_focus() {
                self.power_edit = Some(text);
            }
            return;
        }
        let pending = self.power_pending.filter(|p| p.1.elapsed() < Duration::from_millis(1500)).map(|p| p.0);
        let shown = pending.or(reported.filter(|_| connected));
        let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
        let dark = ui.visuals().dark_mode;
        let amber = widgets::readable(egui::Color32::from_rgb(230, 170, 40));
        let held = limit.is_some();
        let p = ui.painter();
        p.rect_filled(rect, 6.0, if dark { egui::Color32::from_gray(22) } else { egui::Color32::from_gray(235) });
        p.rect_stroke(
            rect,
            6.0,
            egui::Stroke::new(1.0_f32, if held { amber } else if resp.hovered() { ui.visuals().widgets.hovered.fg_stroke.color } else { egui::Color32::from_gray(if dark { 70 } else { 170 }) }),
        );
        // (100 W and over without its tenth: it would not fit)
        let digits = shown.map_or("--.-".to_string(), |w| if w >= 99.95 { format!("{:.0}", w) } else { format!("{:4.1}", w) });
        let color = if shown.is_none() {
            widgets::dim()
        } else if held {
            amber
        } else if dark {
            egui::Color32::from_rgb(110, 220, 140)
        } else {
            egui::Color32::from_rgb(20, 130, 60)
        };
        let unit = p.text(rect.right_center() - egui::vec2(5.0, -1.0), egui::Align2::RIGHT_CENTER, "W", egui::FontId::proportional(10.0), widgets::dim());
        p.text(egui::pos2(unit.left() - 2.0, rect.center().y), egui::Align2::RIGHT_CENTER, digits, egui::FontId::monospace(15.0), color);
        if let Some((_, name)) = limit {
            let tag = if name.starts_with("KPA") { "KPA" } else { "GPA" };
            p.text(rect.left_top() + egui::vec2(4.0, 1.0), egui::Align2::LEFT_TOP, tag, egui::FontId::proportional(8.0), amber);
        }
        let mut tip = format!(
            "RF power{}. Scroll to step it, click to type a value.\n{}",
            if radio == Radio::K3 { " (the K3 keeps one for each band)" } else { "" },
            match shown {
                Some(_) => format!("The radio can be set from {} to {}.", power::text(range.min), power::text(range.max)),
                None => "Not read from the radio yet.".into(),
            }
        );
        if let Some((most, name)) = limit {
            tip += &format!("\n{} in use: no more than {}{}.", name, power::text(most), if self.config.remote_on { ", held by the shack" } else { "" });
        }
        if let Some((n, _)) = &self.power_note {
            tip += &format!("\n{}", n);
        }
        let resp = resp.on_hover_text(tip);
        if !connected {
            return;
        }
        if resp.clicked() {
            self.power_edit = Some(shown.map_or(String::new(), |w| format!("{:.1}", w)));
        }
        if resp.hovered() {
            let notches = wheel_notches(ctx);
            if let (true, Some(base)) = (notches != 0, shown) {
                let st = power::step(radio, base);
                let new = power::snap(radio, (base + notches as f32 * st).min(top), vhf);
                if new != base {
                    self.send_cat(&power::set(radio, new, vhf));
                }
                self.power_pending = Some((new, Instant::now()));
                ctx.request_repaint_after(Duration::from_millis(1600));
            }
        }
    }

    /// A transmit sound level (LVL, GAIN, CMP): the wheel steps it, a click types a value
    fn level_box(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, which: Level) {
        let yaesu = self.config.radio.is_yaesu();
        let (reported, on, connected) = {
            let st = self.rig_state.lock().unwrap();
            let v = match which {
                Level::Mic => st.mic_gain,
                Level::Line => st.line_level,
                Level::Comp => st.comp,
            };
            (v, which != Level::Comp || st.comp_on != Some(false), st.connected)
        };
        let most: u16 = match which {
            _ if yaesu => 100,
            Level::Comp => 40,
            _ => 60,
        };
        let line = which == Level::Line || (!yaesu && self.config.mic_line_in == Some(true));
        let name = match which {
            Level::Comp => "CMP",
            _ if line => "LVL",
            _ => "GAIN",
        };
        // What to send for a value. A Yaesu's processor has a switch besides its level.
        let set = |v: u16| match which {
            Level::Mic => format!("MG{v:03};MG;"),
            Level::Line => format!("XL{v:03};TL;"),
            Level::Comp if !yaesu => format!("CP{v:03};CP;"),
            Level::Comp if v == 0 => "XP0;TL;".into(),
            // (on the FT-710 the level is the switch too)
            Level::Comp if self.config.radio == Radio::FT710 => format!("CP{v:03};TL;"),
            Level::Comp => format!("CP{v:03};XP1;TL;"),
        };
        let slot = which as usize;
        let size = egui::vec2(widgets::PILL_W, widgets::PILL_H);
        if let Some((_, mut text)) = self.level_edit.take_if(|e| e.0 == which) {
            let r = ui.add_sized(size, egui::TextEdit::singleline(&mut text).horizontal_align(egui::Align::Center));
            r.request_focus();
            if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                if let Ok(v) = text.trim().parse::<u16>() {
                    self.send_cat(&set(v.min(most)));
                    self.level_pending[slot] = Some((v.min(most), Instant::now()));
                }
            } else if !ui.input(|i| i.key_pressed(egui::Key::Escape)) && !r.clicked_elsewhere() {
                self.level_edit = Some((which, text));
            }
            return;
        }
        let pending = self.level_pending[slot].filter(|p| p.1.elapsed() < Duration::from_millis(1500)).map(|p| p.0);
        let shown = pending.or(reported.filter(|_| connected).map(|v| if on { v } else { 0 }));
        let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
        let dark = ui.visuals().dark_mode;
        let edge = if resp.hovered() { ui.visuals().widgets.hovered.fg_stroke.color } else { egui::Color32::from_gray(if dark { 70 } else { 170 }) };
        let p = ui.painter();
        p.rect_filled(rect, 6.0, if dark { egui::Color32::from_gray(22) } else { egui::Color32::from_gray(235) });
        p.rect_stroke(rect, 6.0, egui::Stroke::new(1.0_f32, edge));
        p.text(rect.left_center() + egui::vec2(4.0, 0.0), egui::Align2::LEFT_CENTER, name, egui::FontId::proportional(9.0), widgets::dim());
        let (text, color) = match shown {
            None => ("--".to_string(), widgets::dim()),
            Some(0) if which == Level::Comp => ("OFF".to_string(), widgets::dim()),
            Some(v) => (v.to_string(), if dark { egui::Color32::from_rgb(110, 220, 140) } else { egui::Color32::from_rgb(20, 130, 60) }),
        };
        p.text(rect.right_center() - egui::vec2(5.0, 0.0), egui::Align2::RIGHT_CENTER, text, egui::FontId::monospace(13.0), color);
        let what = match which {
            Level::Comp if self.config.radio == Radio::FT710 => "Speech compression, PROC LEVEL on the radio (LSB and USB only). OFF at 0.",
            Level::Comp => "Speech compression. OFF at 0; for DATA leave it off.",
            _ if line && yaesu => "Level of the sound from programs in this mode (the radio keeps one for each kind of mode).",
            _ if line => "Level of LINE IN: on LINE the radio's MIC knob sets it.",
            _ => "Mic gain.",
        };
        let resp = resp.on_hover_text(format!(
            "{what}\nScroll to step it, click to type a value (0 to {most}).{}",
            if shown.is_none() { "\nNot read from the radio yet." } else { "" }
        ));
        if !connected || shown.is_none() {
            return;
        }
        if resp.clicked() {
            self.level_edit = Some((which, shown.map_or(String::new(), |v| v.to_string())));
        }
        if resp.hovered() {
            let notches = wheel_notches(ctx);
            if let (true, Some(base)) = (notches != 0, shown) {
                let new = (base as i64 + notches).clamp(0, most as i64) as u16;
                // Out of OFF a Yaesu goes on at the level it kept
                let back = reported.filter(|&v| yaesu && which == Level::Comp && base == 0 && notches > 0 && v > 0);
                if let Some(v) = back {
                    self.send_cat("XP1;TL;");
                    self.level_pending[slot] = Some((v, Instant::now()));
                } else {
                    if new != base {
                        self.send_cat(&set(new));
                    }
                    self.level_pending[slot] = Some((new, Instant::now()));
                }
                ctx.request_repaint_after(Duration::from_millis(1600));
            }
        }
    }

    /// OPER, STBY or clearing a fault was clicked
    fn kpa_ask(&self, ask: kpa500::Ask) {
        if self.config.remote_on {
            if !ask.needs_tx() || self.remote_may_tx(true) {
                self.link.ask_amp(ask);
            }
        } else {
            self.kpa.ask(ask, false);
        }
    }

    /// Every frame with the radio here: a wish for OPER is carried out once the radio receives.
    fn kpa_frame(&mut self) {
        self.kpa_port();
        if self.config.remote_on || !self.kpa.is_set_up() {
            return;
        }
        let rig = {
            let st = self.rig_state.lock().unwrap();
            station::RigNow { connected: st.connected, tx: st.is_tx, band: st.band_a }
        };
        if self.kpa.is_holding() {
            if !self.kpa_asked {
                self.send_cat("TQ;");
            }
            let _ = self.serial_tx.send(SerialCmd::Wake);
            self.egui_ctx.request_repaint_after(Duration::from_millis(50));
        }
        self.kpa_asked = self.kpa.is_holding();
        // OPER waits until the radio's power is at or under the limit (lowered by
        // power_frame); then, with a laptop connected, until it is not sending
        let most = self.config.kpa_most();
        let power = self.rig_state.lock().unwrap().power;
        let drive_ok = power.is_none_or(|w| w <= most + 0.01);
        self.kpa.sim_feed(rig.connected && rig.tx, power.unwrap_or(0.0));
        self.kpa.serve_tuner(rig, || !self.base.is_running() || self.base.may_switch());
        self.kpa.serve(rig, || drive_ok && (!self.base.is_running() || self.base.may_switch()));
        if self.kpa_open || !self.kpa.view().note.is_empty() {
            self.egui_ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    /// The KPA500's window
    fn kpa_window(&mut self, ctx: &egui::Context) {
        let Some(v) = self.kpa_view().filter(|_| self.kpa_open) else { return };
        let (green, amber, red) = (
            egui::Color32::from_rgb(60, 190, 110),
            egui::Color32::from_rgb(230, 170, 40),
            egui::Color32::from_rgb(230, 70, 70),
        );
        let mut open = true;
        let mut ask = None;
        // Its own window, like Antennas: it can go to another screen, and opens where it was
        let title = match (v.kind, self.config.remote_on) {
            (kpa500::Model::Kpa500, false) => "KPA500",
            (kpa500::Model::Kpa500, true) => "KPA500 in the shack",
            (kpa500::Model::Kpa1500, false) => "KPA1500",
            (kpa500::Model::Kpa1500, true) => "KPA1500 in the shack",
        };
        let big = v.kind == kpa500::Model::Kpa1500;
        self.kpa_peak.fall = power::PeakHold::FALL * if big { 3.0 } else { 1.0 };
        let mut builder = egui::ViewportBuilder::default()
            .with_title(title)
            .with_inner_size([KPA_W, self.kpa_height])
            .with_resizable(false)
            .with_window_level(if self.config.stay_on_top || self.config.kpa_on_top {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            });
        // Put there while it opens only, or it would pull against a drag. The place is in
        // pixels: points differ between monitors of different scaling, and which scaling the
        // window has is known only once it is on its monitor.
        // (not if that is off the screen now: a monitor unplugged)
        let put = self.config.kpa_window_px.filter(|p| self.kpa_settle > 0 && platform::window_place_visible(p[0], p[1]));
        if let Some([x, y]) = put {
            let k = ctx.pixels_per_point();
            builder = builder.with_position([x / k, y / k]);
        }
        let mut place: Option<[f32; 2]> = None;
        let mut height = self.kpa_height;
        let mut on_top = self.config.kpa_on_top;
        ctx.show_viewport_immediate(egui::ViewportId::from_hash_of("kpa500_window"), builder, |ctx, class| {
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
                ui.set_width(KPA_W - 16.0);
                ui.horizontal(|ui| {
                    let button = |text: &str, lit: bool, color: egui::Color32| {
                        let t = egui::RichText::new(text).size(16.0).strong();
                        let b = egui::Button::new(if lit { t.color(egui::Color32::BLACK) } else { t });
                        (if lit { b.fill(color) } else { b }).min_size(egui::vec2(80.0, 32.0))
                    };
                    let may = !self.config.remote_on || self.remote_may_tx(false);
                    if ui
                        .add_enabled(v.on && v.fault == 0 && may, button("OPER", v.on && v.operate, green))
                        .on_hover_text("Goes to operate once the radio is receiving")
                        .on_disabled_hover_text(if !may {
                            "The shack PC does not let the remote transmit (its Setup)"
                        } else if v.fault != 0 {
                            "Clear the fault first"
                        } else {
                            "The amplifier does not answer"
                        })
                        .clicked()
                    {
                        ask = Some(kpa500::Ask::Operate);
                    }
                    if ui.add_enabled(v.on, button("STBY", v.on && !v.operate, amber)).on_hover_text("At once").clicked() {
                        ask = Some(kpa500::Ask::Standby);
                    }
                    if v.fault != 0 && ui.add(button("CLEAR", false, red)).on_hover_text("Clear the fault").clicked() {
                        ask = Some(kpa500::Ask::ClearFault);
                    }
                    if v.can_power {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let text = egui::RichText::new(if v.on { "OFF" } else { "ON" }).size(14.0);
                            let b = egui::Button::new(text).min_size(egui::vec2(46.0, 32.0));
                            let r = ui.add_enabled(v.on || (v.may_on && may), b);
                            let r = r.on_hover_text(if v.on {
                                "Turns the amplifier off: standby at once, then off when nothing is transmitted"
                            } else {
                                "Turns the amplifier on"
                            });
                            let r = r.on_disabled_hover_text(if v.may_on {
                                "The shack PC does not let the remote transmit (its Setup)"
                            } else if big {
                                "The amplifier does not answer"
                            } else {
                                "The amplifier does not answer: its rear switch has to be on"
                            });
                            if r.clicked() {
                                ask = Some(if v.on { kpa500::Ask::PowerOff } else { kpa500::Ask::PowerOn });
                            }
                        });
                    }
                });
                ui.add_space(6.0);
                if v.simulated {
                    ui.label(egui::RichText::new("SIMULATION, not a real amplifier").color(widgets::readable(amber)).strong());
                }
                if v.fault != 0 {
                    let text = if big {
                        format!("FAULT {:02X}: {}", v.fault, kpa500::kpa1500::fault_text(v.fault))
                    } else {
                        format!("FAULT {:02}: the amplifier's own display says what it is", v.fault)
                    };
                    ui.label(egui::RichText::new(text).color(widgets::readable(red)).strong());
                }
                let peak = self.kpa_peak.step(if v.on { v.watts as f32 } else { 0.0 }, Instant::now());
                if peak > v.watts as f32 {
                    ctx.request_repaint(); // (it is on its way down)
                }
                kpa_power_bar(ui, v.kind, v.on.then_some(v.watts as f32), peak);
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    let swr = if v.swr >= 1.0 { format!("{:.1}", v.swr) } else { "--".into() };
                    let swr = egui::RichText::new(format!("SWR {}", swr)).strong();
                    ui.label(if v.swr >= 2.0 { swr.color(widgets::readable(red)) } else { swr });
                    ui.separator();
                    ui.label(v.temp_c.map_or("-- \u{b0}C".into(), |t| format!("{} \u{b0}C", t)));
                    ui.separator();
                    ui.label(if v.on { format!("{:.1} V  {:.1} A", v.volts, v.amps) } else { "-- V  -- A".into() });
                    ui.separator();
                    ui.label(comms::band_name_of(v.band).unwrap_or("--"));
                });
                if !v.note.is_empty() {
                    ui.label(egui::RichText::new(&v.note).color(widgets::readable(amber)));
                }
                if let Some(t) = &v.tuner {
                    let may = !self.config.remote_on || self.remote_may_tx(false);
                    ask = kpa_tuner(ui, t, v.on, may).or(ask);
                }
                ui.horizontal_top(|ui| {
                    ui.vertical(|ui| {
                        ui.set_width(KPA_W - 120.0);
                        ui.add(egui::Label::new(egui::RichText::new(&v.status).small().dim()).wrap());
                    });
                    {
                        // (over a main window that stays on top it has to as well)
                        let forced = self.config.stay_on_top;
                        let mut shown = on_top || forced;
                        let r = ui.add_enabled(!forced, egui::Checkbox::new(&mut shown, egui::RichText::new("Stay on top").small()));
                        if r.on_disabled_hover_text("The main window's Stay on Top is on, so this one is too").changed() {
                            on_top = shown;
                        }
                    }
                });
                height = ui.cursor().top() - ui.max_rect().top() - ui.spacing().item_spacing.y;
            };
            if class == egui::ViewportClass::Immediate {
                egui::CentralPanel::default().show(ctx, body);
            } else {
                // Backend without multi-window support: a panel in the main window
                egui::Window::new(title).id(egui::Id::new("kpa500_window")).open(&mut open).collapsible(false).resizable(false).show(ctx, body);
            }
        });
        // As tall as what is in it (a fault or a note adds a line)
        let height = (height + 16.0).ceil();
        if (height - self.kpa_height).abs() > 1.0 {
            self.kpa_height = height;
            ctx.request_repaint();
        }
        if self.kpa_settle > 0 {
            self.kpa_settle -= 1;
            ctx.request_repaint();
        } else if place.is_some() {
            self.config.kpa_window_px = place;
        }
        if !open || on_top != self.config.kpa_on_top {
            self.config.kpa_on_top = on_top;
            self.config.save();
        }
        if !open {
            self.kpa_settle = KPA_SETTLE;
        }
        if let Some(a) = ask {
            self.kpa_ask(a);
        }
        self.kpa_open &= open;
    }

    fn ana_toggle(&mut self) {
        self.ana.open = !self.ana.open;
        self.ana.settle = KPA_SETTLE;
        if self.ana.open {
            self.ana.typed = false;
            self.ana.span = (self.config.ana_range_khz * 1e3) as i64;
            (self.ana.said, self.ana.fixed) = (String::new(), None);
        } else {
            self.ana.live.cancel();
            self.config.save();
        }
    }

    /// Why no sweep can start now
    fn ana_hindrance(&self) -> Option<String> {
        let (connected, tx) = {
            let st = self.rig_state.lock().unwrap();
            (st.connected, st.is_tx)
        };
        let hz = self.ana_vfo();
        let band = rigctl::band_of_hz(hz);
        Some(match () {
            _ if self.config.remote_on => "Only at the shack PC.".to_string(),
            _ if !connected => "The radio is not connected.".to_string(),
            _ if !matches!(self.config.cat_target(), comms::CatTarget::Serial { .. }) => "The radio has to be on a COM port, not on Hamlib.".to_string(),
            _ if band.and_then(analyzer::limits).is_none() => match band {
                Some(b) => format!("{} is not swept: only its own small segments may be used.", comms::band_name_of(Some(b)).unwrap_or("This band")),
                None => "VFO A is outside the ham bands.".to_string(),
            },
            _ if self.kpa_view().is_some_and(|v| v.operate) => "Put the amplifier in STBY first.".to_string(),
            _ if self.ana.oper_at.is_some_and(|t| t.elapsed() < Duration::from_secs(4)) => "Waiting for the amplifier to be out of the line...".to_string(),
            _ if tx || self.tune_on => "The radio is transmitting.".to_string(),
            _ if self.ana_ends().is_none() => "Nothing of this range is within the band.".to_string(),
            _ => return None,
        })
    }

    /// The power a sweep may have on this radio, and the one set, within that
    fn ana_power(&self) -> (f32, f32) {
        if self.config.radio.is_yaesu() { analyzer::YAESU_WATTS } else { (1.0, analyzer::MOST_WATTS) }
    }

    fn ana_watts(&self) -> f32 {
        let (least, most) = self.ana_power();
        self.config.ana_watts.clamp(least, most).round()
    }

    fn ana_vfo(&self) -> i64 {
        self.rig_state.lock().unwrap().frequency
    }

    /// The sweep's ends, cut to the band
    fn ana_ends(&self) -> Option<(i64, i64)> {
        analyzer::trim(self.ana.band?, self.ana.mid - self.ana.span / 2, self.ana.mid + self.ana.span / 2)
    }

    fn ana_say(&mut self, said: impl Into<String>, bad: bool) {
        (self.ana.said, self.ana.bad) = (said.into(), bad);
    }

    /// SWEEP was clicked. `fixed`: yes to the K3's own TUNE power
    fn ana_start(&mut self, fixed: Option<f32>) {
        if self.ana.stage != AnaStage::Idle || self.ana_hindrance().is_some() {
            return;
        }
        self.config.save();
        self.ana.fixed = fixed;
        self.ana_say("", false);
        if self.config.kat_used && self.config.ana_bypass {
            match self.station.kat_mode() {
                None => {
                    let said = "The KAT500 does not answer. Bypass it by hand and untick the bypass box, or link it first.";
                    return self.ana_say(said, true);
                }
                Some(m) if !m.eq_ignore_ascii_case("Bypass") => {
                    self.ana.kat_was = Some(m);
                    self.station.set_kat_mode("Bypass");
                }
                _ => {}
            }
        }
        if self.config.atu_used && self.config.ana_bypass {
            match self.atu.status().filter(|_| self.atu.is_ready()) {
                None => {
                    self.ana_say("The ATU-100 does not answer. Bypass it by hand and untick the bypass box, or link it first.", true);
                    return self.ana_end();
                }
                Some(s) if !s.bypass => {
                    self.ana.atu_was = true;
                    self.atu.ask(atu::Ask::Bypass(true));
                }
                _ => {}
            }
        }
        if self.config.gpa_used && self.config.amp_enabled {
            self.ana.gpa_was = true;
            self.amp.disconnect();
        }
        self.ana.stage = AnaStage::Bypass(Instant::now());
    }

    /// Tuner in bypass and GPA100 let go, as far as either was asked to. Otherwise what is
    /// waited for.
    fn ana_waits_for(&mut self) -> Option<&'static str> {
        let bypass = self.config.ana_bypass;
        if bypass && self.config.kat_used && !self.station.kat_mode().is_some_and(|m| m.eq_ignore_ascii_case("Bypass")) {
            return Some("The KAT500 did not go into bypass.");
        }
        if bypass && self.config.atu_used && !self.atu.status().is_some_and(|s| s.bypass && !s.tuning) {
            return Some("The ATU-100 did not go into bypass.");
        }
        if self.ana.gpa_was && matches!(self.amp.link(), amp::AmpLink::Connected(_)) {
            return Some("The GPA100's link did not close.");
        }
        None
    }

    /// Hand the sweep to the CAT thread
    fn ana_go(&mut self) {
        let plan = match (self.ana.band, self.ana_ends()) {
            (Some(band), Some((a, b))) if self.ana_hindrance().is_none() => analyzer::Plan {
                band,
                points: analyzer::points(band, a, b),
                watts: self.ana_watts(),
                kx3: self.config.radio == Radio::KX3,
                yaesu: self.config.radio.is_yaesu(),
                no_tuner: self.config.ana_bypass,
                // (yaesu.rs knows TUNE by the K3's number)
                tune: if self.config.radio.is_yaesu() { 16 } else { self.config.radio.switches().tune },
                call: Some(self.config.cw_my_call.trim().to_uppercase()).filter(|c| self.config.ana_call && !c.is_empty()),
                fixed_ok: self.ana.fixed,
            },
            _ => {
                let said = self.ana_hindrance().unwrap_or("Nothing to sweep.".into());
                self.ana_say(said, true);
                return self.ana_end();
            }
        };
        let ends = (plan.points[0], *plan.points.last().unwrap());
        let last = std::mem::take(&mut self.ana.shown);
        if last.len() > 1 {
            self.ana.before = last;
        }
        self.ana.ends = Some(ends);
        self.ana.live.begin();
        self.ana.stage = AnaStage::Sweep;
        if self.serial_tx.send(SerialCmd::Sweep(Box::new(plan), self.ana.live.clone())).is_err() {
            self.ana.live.finish(analyzer::End::Failed("The radio is not connected.".into()));
        }
    }

    fn ana_end(&mut self) {
        self.ana.stage = AnaStage::Idle;
        if let Some(m) = self.ana.kat_was.take() {
            self.station.set_kat_mode(&m);
        }
        if std::mem::take(&mut self.ana.atu_was) {
            self.atu.ask(atu::Ask::Bypass(false));
        }
        if std::mem::take(&mut self.ana.gpa_was) && self.config.gpa_used && self.config.amp_enabled {
            if let Some(addr) = self.config.amp_address.clone() {
                self.amp.connect(&addr);
            }
        }
    }

    /// Every frame, with the window open or not
    fn ana_frame(&mut self) {
        if self.kpa_view().is_some_and(|v| v.operate) {
            self.ana.oper_at = Some(Instant::now());
        }
        match self.ana.stage {
            AnaStage::Idle => {
                if self.ana.open {
                    let _ = self.station.kat_mode(); // (links it, for SWEEP to find it there)
                }
                let hz = self.ana_vfo();
                let band = rigctl::band_of_hz(hz).filter(|&b| analyzer::limits(b).is_some());
                if band != self.ana.band {
                    self.ana.band = band;
                    self.ana.typed = false;
                    self.ana.shown.clear();
                    self.ana.before.clear();
                    self.ana.ends = None;
                    self.ana.span = (self.config.ana_range_khz * 1e3) as i64;
                }
                if !self.ana.typed {
                    self.ana.mid = hz;
                }
            }
            AnaStage::Bypass(since) => {
                if !self.ana.open {
                    self.ana_end();
                } else if let Some(what) = self.ana_waits_for() {
                    if since.elapsed() > Duration::from_secs(6) {
                        self.ana_say(what, true);
                        self.ana_end();
                    }
                } else {
                    // (its relays have moved)
                    let relays = self.ana.kat_was.is_some() || self.ana.atu_was || self.ana.gpa_was;
                    if !relays || since.elapsed() > Duration::from_millis(600) {
                        self.ana_go();
                    }
                }
            }
            AnaStage::Sweep => {
                let p = self.ana.live.get();
                self.ana.shown = p.swr;
                if p.running && self.ana.live.is_stuck() {
                    // The CAT thread hangs. The window does not wait with it, and if that does
                    // come back, it finds a cancel and an RX.
                    self.ana.live.cancel();
                    let _ = self.serial_tx.send(SerialCmd::Ptt(false));
                    self.ana.live = analyzer::Live::default();
                    self.ana_end();
                    let said = "The radio's connection hangs. If it still transmits, tap XMIT (MOX on a Yaesu) or turn the radio off! Then restart the program.";
                    return self.ana_say(said, true);
                }
                if p.running {
                    return;
                }
                self.ana_end();
                match p.end {
                    Some(analyzer::End::FixedPower(w)) => self.ana.fixed = Some(w),
                    end => {
                        self.ana.fixed = None;
                        let (said, bad) = match end {
                            Some(analyzer::End::Failed(s)) => (s, true),
                            Some(analyzer::End::Cancelled) => ("Cancelled.".to_string(), false),
                            _ => (String::new(), false),
                        };
                        self.ana_say(format!("{} {}", said, p.note).trim(), bad || !p.note.is_empty());
                    }
                }
            }
        }
    }

    /// The antenna analyzer's window
    fn ana_window(&mut self, ctx: &egui::Context) {
        if !self.ana.open {
            return;
        }
        if self.config.remote_on {
            self.ana_toggle();
            return;
        }
        let mut open = true;
        let mut builder = egui::ViewportBuilder::default()
            .with_title("Antenna Analyzer")
            .with_inner_size([640.0, 470.0])
            .with_min_inner_size([560.0, 400.0])
            .with_window_level(if self.config.stay_on_top { egui::WindowLevel::AlwaysOnTop } else { egui::WindowLevel::Normal });
        let put = self.config.ana_window_px.filter(|p| self.ana.settle > 0 && platform::window_place_visible(p[0], p[1]));
        if let Some([x, y]) = put {
            let k = ctx.pixels_per_point();
            builder = builder.with_position([x / k, y / k]);
        }
        let mut place: Option<[f32; 2]> = None;
        ctx.show_viewport_immediate(egui::ViewportId::from_hash_of("analyzer_window"), builder, |ctx, class| {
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
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.ana_cancel();
            }
            let mut exit = false;
            if class == egui::ViewportClass::Immediate {
                egui::CentralPanel::default().show(ctx, |ui| exit = self.ana_ui(ui));
            } else {
                egui::Window::new("Antenna Analyzer").open(&mut open).default_size([600.0, 430.0]).show(ctx, |ui| exit = self.ana_ui(ui));
            }
            open &= !exit;
        });
        if self.ana.settle > 0 {
            self.ana.settle -= 1;
            ctx.request_repaint();
        } else if place.is_some() {
            self.config.ana_window_px = place;
        }
        if self.ana.stage != AnaStage::Idle {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        if !open {
            self.ana_toggle();
        }
    }

    fn ana_cancel(&mut self) {
        match self.ana.stage {
            AnaStage::Sweep => self.ana.live.cancel(),
            AnaStage::Bypass(_) => {
                self.ana_say("Cancelled.", false);
                self.ana_end();
            }
            AnaStage::Idle => {}
        }
        self.ana.fixed = self.ana.fixed.filter(|_| self.ana.stage != AnaStage::Idle);
    }

    /// What is in the window; true to close it
    fn ana_ui(&mut self, ui: &mut egui::Ui) -> bool {
        let busy = self.ana.stage != AnaStage::Idle;
        let mut exit = false;
        let band = self.ana.band;
        let (lo, hi) = band.and_then(analyzer::limits).unwrap_or((1_800_000, 54_000_000));
        ui.add_enabled_ui(!busy, |ui| {
            egui::Grid::new("ana_fields").num_columns(6).spacing([10.0, 6.0]).show(ui, |ui| {
                let khz = |ui: &mut egui::Ui, hz: &mut i64, from: i64, to: i64, step: f64| {
                    let mut v = *hz as f64 / 1e3;
                    let d = egui::DragValue::new(&mut v).speed(step).range(from as f64 / 1e3..=to as f64 / 1e3).fixed_decimals(1).suffix(" kHz");
                    let r = ui.add_sized([110.0, 22.0], d);
                    if r.changed() {
                        *hz = (v * 1e3).round() as i64;
                    }
                    r.changed()
                };
                let width = hi - lo;
                ui.label("Mid-freq");
                let mut mid = self.ana.mid;
                if khz(ui, &mut mid, lo, hi, 1.0) {
                    (self.ana.mid, self.ana.typed) = (mid, true);
                }
                ui.label("Range");
                let mut span = self.ana.span;
                if khz(ui, &mut span, 1_000, width, 1.0) {
                    self.ana.span = span;
                    self.config.ana_range_khz = span as f64 / 1e3;
                }
                ui.label("Power");
                let (least, most) = self.ana_power();
                let mut watts = self.ana_watts();
                let r = ui.add_sized([70.0, 22.0], egui::DragValue::new(&mut watts).speed(0.1).range(least..=most).fixed_decimals(0).suffix(" W"))
                    .on_hover_text("For the sweep only: the radio's own setting is put back afterwards");
                if r.changed() {
                    self.config.ana_watts = watts;
                }
                ui.end_row();
                let (mut a, mut b) = (self.ana.mid - self.ana.span / 2, self.ana.mid + self.ana.span / 2);
                ui.label("Start-freq");
                let ca = khz(ui, &mut a, lo, hi, 1.0);
                ui.label("End-freq");
                let cb = khz(ui, &mut b, lo, hi, 1.0);
                if ca || cb {
                    // The other end moves along rather than the two crossing
                    if a > b - 1_000 {
                        if ca { b = a + 1_000 } else { a = b - 1_000 }
                    }
                    (self.ana.mid, self.ana.span, self.ana.typed) = ((a + b) / 2, b - a, true);
                }
                ui.label("");
                ui.horizontal(|ui| {
                    if ui.button("VFO A").on_hover_text("Around VFO A, with the range as set").clicked() {
                        self.ana.typed = false;
                        self.ana.span = (self.config.ana_range_khz * 1e3) as i64;
                    }
                    if ui.button("Whole band").clicked() {
                        (self.ana.mid, self.ana.span, self.ana.typed) = ((lo + hi) / 2, width, true);
                    }
                });
                ui.end_row();
            });
            ui.horizontal_wrapped(|ui| {
                ui.checkbox(&mut self.config.ana_call, "Send my call at the end").on_hover_text("In CW, as DE and My call from the CW messages, on the last frequency");
                let own = self.config.radio.is_yaesu();
                if self.config.kat_used || self.config.atu_used || own {
                    let what = match (self.config.kat_used, self.config.atu_used, own) {
                        (true, false, false) => "Bypass the KAT500",
                        (false, true, false) => "Bypass the ATU-100",
                        (false, false, true) => "Bypass the radio's tuner",
                        _ => "Bypass the tuners",
                    };
                    ui.checkbox(&mut self.config.ana_bypass, what).on_hover_text("During the sweep, to see the antenna itself; it is put back afterwards");
                }
            });
        });
        // (the link is let go for the sweep, but a cable may key the amplifier all the same)
        if self.config.gpa_used {
            let amber = widgets::readable(egui::Color32::from_rgb(230, 170, 40));
            ui.label(egui::RichText::new("Make sure the GPA100 is bypassed: do that at the amplifier itself.").strong().color(amber));
        }
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let button = |text: &str| egui::Button::new(egui::RichText::new(text).size(15.0).strong()).min_size(egui::vec2(96.0, 30.0));
            let hindrance = self.ana_hindrance();
            let mut sweep = button("SWEEP");
            if busy {
                sweep = egui::Button::new(egui::RichText::new("SWEEP").size(15.0).strong().color(egui::Color32::WHITE)).min_size(egui::vec2(96.0, 30.0)).fill(widgets::TX_COLOR);
            }
            let ok = !busy && hindrance.is_none();
            if ui.add_enabled(ok || busy, sweep).on_hover_text("Transmits a carrier over this range. Listen first: is it clear?").clicked() && ok {
                self.ana_start(None);
            }
            if ui.add_enabled(busy || self.ana.fixed.is_some(), button("CANCEL")).on_hover_text("Back to receive at once (Esc)").clicked() {
                self.ana_cancel();
            }
            if ui.add(button("EXIT")).clicked() {
                exit = true;
            }
            ui.vertical(|ui| {
                let red = widgets::readable(egui::Color32::from_rgb(230, 80, 70));
                match (self.ana.stage, hindrance) {
                    (AnaStage::Bypass(_), _) => drop(ui.label("Tuner and amplifier out of the line...")),
                    (AnaStage::Sweep, _) => {
                        let at = self.ana.shown.last().map_or(String::new(), |&(f, v)| format!("{:.1} kHz   {:.1} : 1", f as f64 / 1e3, v));
                        ui.label(egui::RichText::new(at).monospace().size(15.0));
                    }
                    (AnaStage::Idle, _) if !self.ana.said.is_empty() => {
                        let t = egui::RichText::new(&self.ana.said);
                        ui.label(if self.ana.bad { t.color(red) } else { t });
                    }
                    (AnaStage::Idle, Some(why)) => drop(ui.label(egui::RichText::new(why).dim())),
                    (AnaStage::Idle, None) => {
                        if let Some((a, b)) = self.ana_ends() {
                            let cut = self.ana.mid - self.ana.span / 2 < a - 10 || self.ana.mid + self.ana.span / 2 > b + 10;
                            let t = format!("{:.1} to {:.1} kHz{}", a as f64 / 1e3, b as f64 / 1e3, if cut { ", cut to the band" } else { "" });
                            ui.label(egui::RichText::new(t).dim());
                        }
                    }
                }
            });
        });
        if let Some(w) = self.ana.fixed.filter(|_| !busy) {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("The K3's CONFIG:TUN PWR is fixed at {} W, so TUNE gives that, not {} W. Nothing was sent.", w, self.config.ana_watts));
                if w <= analyzer::MOST_WATTS && ui.button(format!("Sweep with {} W", w)).clicked() {
                    self.ana_start(Some(w));
                }
            });
        }
        ui.add_space(4.0);
        self.ana_graph(ui);
        exit
    }

    fn ana_graph(&self, ui: &mut egui::Ui) {
        let c = twin::colors(self.config.dark_mode);
        let small = egui::FontId::proportional(11.5);
        let foot = 24.0;
        let size = egui::vec2(ui.available_width(), (ui.available_height() - foot).max(120.0));
        let (all, resp) = ui.allocate_exact_size(size, egui::Sense::hover());
        let p = ui.painter().with_clip_rect(all);
        p.rect(all, 6.0, c.face, egui::Stroke::new(1.0_f32, c.edge));
        let g = egui::Rect::from_min_max(all.min + egui::vec2(38.0, 12.0), all.max - egui::vec2(16.0, 24.0));
        let y = |swr: f32| g.bottom() - analyzer::height(swr) * g.height();
        for s in [1.0_f32, 1.5, 2.0, 3.0, 5.0, 10.0] {
            p.hline(g.x_range(), y(s), egui::Stroke::new(1.0_f32, if s == 2.0 { c.dim.gamma_multiply(0.8) } else { c.edge }));
            p.text(egui::pos2(g.left() - 6.0, y(s)), egui::Align2::RIGHT_CENTER, format!("{s}"), small.clone(), c.dim);
        }
        let Some((a, b)) = self.ana.ends.filter(|e| e.1 > e.0 && !(self.ana.shown.is_empty() && self.ana.stage == AnaStage::Idle)).or_else(|| self.ana_ends()) else { return };
        let x = |f: i64| g.left() + (f - a) as f32 / (b - a) as f32 * g.width();
        // Round frequencies, five to ten of them
        let step = [100, 200, 500, 1_000, 2_000, 5_000, 10_000, 20_000, 50_000, 100_000, 200_000, 500_000, 1_000_000].into_iter().find(|s| (b - a) / s <= 7).unwrap_or(1_000_000);
        let mut f = (a + step - 1) / step * step;
        while f <= b {
            p.vline(x(f), g.y_range(), egui::Stroke::new(1.0_f32, c.edge));
            let t = if step < 1_000 { format!("{:.1}", f as f64 / 1e3) } else { format!("{}", f / 1000) };
            p.text(egui::pos2(x(f), g.bottom() + 5.0), egui::Align2::CENTER_TOP, t, small.clone(), c.dim);
            f += step;
        }
        let inside = p.with_clip_rect(g.expand(3.0));
        let line = |swr: &[(i64, f32)]| swr.iter().map(|&(f, v)| egui::pos2(x(f), y(v))).collect::<Vec<_>>();
        if self.ana.before.len() > 1 {
            inside.add(egui::Shape::line(line(&self.ana.before), egui::Stroke::new(1.2_f32, c.dim.gamma_multiply(0.6))));
        }
        let now = &self.ana.shown;
        let best = analyzer::best(now, 2.0);
        if let (Some((_, Some((l, r)))), AnaStage::Idle) = (best, self.ana.stage) {
            let part = egui::Rect::from_x_y_ranges(x(l)..=x(r), g.y_range());
            inside.rect_filled(part, 0.0, egui::Color32::from_rgb(60, 190, 110).gamma_multiply(0.13));
        }
        inside.add(egui::Shape::line(line(now), egui::Stroke::new(2.2_f32, c.needle)));
        // Where it is, or the reading under the mouse
        let at = match (self.ana.stage, resp.hover_pos().filter(|m| g.contains(*m))) {
            (AnaStage::Idle, Some(m)) => now.iter().min_by(|p, q| (x(p.0) - m.x).abs().total_cmp(&(x(q.0) - m.x).abs())),
            (AnaStage::Sweep, _) => now.last(),
            _ => None,
        };
        if let Some(&(f, v)) = at {
            inside.vline(x(f), g.y_range(), egui::Stroke::new(1.0_f32, c.needle.gamma_multiply(0.5)));
            inside.circle_filled(egui::pos2(x(f), y(v)), 4.0, c.needle);
            if self.ana.stage == AnaStage::Idle {
                let right = x(f) > g.center().x;
                let (dx, side) = if right { (-8.0, egui::Align2::RIGHT_TOP) } else { (8.0, egui::Align2::LEFT_TOP) };
                p.text(egui::pos2(x(f) + dx, g.top() + 4.0), side, format!("{:.1} kHz   {:.1} : 1", f as f64 / 1e3, v), egui::FontId::monospace(13.0), c.ink);
            }
        }
        ui.horizontal(|ui| {
            let Some(((f, v), part)) = best.filter(|_| self.ana.stage == AnaStage::Idle) else { return };
            ui.label(egui::RichText::new(format!("Lowest: {:.1} : 1 at {:.1} kHz", v, f as f64 / 1e3)).strong());
            if let Some((l, r)) = part {
                ui.label(format!("     2:1 or better: {:.1} to {:.1} kHz", l as f64 / 1e3, r as f64 / 1e3));
            }
            if self.ana.before.len() > 1 {
                ui.label(egui::RichText::new("     (dim line: the sweep before)").dim());
            }
        });
    }

    /// Every frame: the ATU-100 only on a rig that has it, linked or let go as the rig changes
    fn atu_frame(&mut self) {
        let used = self.config.atu_used && !self.config.remote_on;
        if used != self.atu_was_used {
            self.atu_was_used = used;
            match (used, self.config.atu_enabled, self.config.atu_address.clone()) {
                (true, true, Some(addr)) => self.atu.connect(&addr),
                (false, _, _) => self.atu.disconnect(),
                _ => {}
            }
        }
        self.atu_open &= used;
        if self.atu_open {
            self.egui_ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    /// The ATU-100's link on or off (its window's and Setup's buttons)
    fn atu_link(&mut self, on: bool) {
        match self.config.atu_address.clone() {
            Some(addr) if on => self.atu.connect(&addr),
            _ => self.atu.disconnect(),
        }
        self.config.atu_enabled = on;
        self.config.save();
    }

    /// Its colour on the Tuner button and in Setup: green linked, amber on the way
    fn atu_color(&self) -> egui::Color32 {
        if self.atu.is_ready() {
            egui::Color32::from_rgb(60, 190, 110)
        } else if matches!(self.atu.link(), atu::AtuLink::Idle | atu::AtuLink::NoAdapter(_)) {
            egui::Color32::GRAY
        } else {
            egui::Color32::from_rgb(230, 170, 40)
        }
    }

    /// The ATU-100's window
    fn atu_window(&mut self, ctx: &egui::Context) {
        if !self.atu_open {
            return;
        }
        let status = self.atu.status();
        let ready = self.atu.is_ready();
        let color = self.atu_color();
        let text = self.atu.status_text();
        let mut open = true;
        let mut ask = None;
        let mut link = None;
        // Its own window, placed as the KPA500's is (see kpa_window)
        let mut builder = egui::ViewportBuilder::default()
            .with_title("ATU-100 tuner")
            .with_inner_size([KPA_W, self.atu_height])
            .with_resizable(false)
            .with_window_level(if self.config.stay_on_top || self.config.atu_on_top {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            });
        let put = self.config.atu_window_px.filter(|p| self.atu_settle > 0 && platform::window_place_visible(p[0], p[1]));
        if let Some([x, y]) = put {
            let k = ctx.pixels_per_point();
            builder = builder.with_position([x / k, y / k]);
        }
        let mut place: Option<[f32; 2]> = None;
        let mut height = self.atu_height;
        let mut on_top = self.config.atu_on_top;
        ctx.show_viewport_immediate(egui::ViewportId::from_hash_of("atu100_window"), builder, |ctx, class| {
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
                ui.set_width(KPA_W - 16.0);
                ask = atu_panel(ui, status.as_ref().filter(|_| ready));
                ui.add_space(4.0);
                status_line(ui, color, &text);
                ui.horizontal(|ui| {
                    let on = self.config.atu_enabled;
                    if ui
                        .small_button(if on { "Disconnect" } else { "Connect" })
                        .on_hover_text("The tuner takes one connection at a time: disconnect to use it from another program")
                        .clicked()
                    {
                        link = Some(!on);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // (over a main window that stays on top it has to as well)
                        let forced = self.config.stay_on_top;
                        let mut shown = on_top || forced;
                        let r = ui.add_enabled(!forced, egui::Checkbox::new(&mut shown, egui::RichText::new("Stay on top").small()));
                        if r.on_disabled_hover_text("The main window's Stay on Top is on, so this one is too").changed() {
                            on_top = shown;
                        }
                    });
                });
                height = ui.cursor().top() - ui.max_rect().top() - ui.spacing().item_spacing.y;
            };
            if class == egui::ViewportClass::Immediate {
                egui::CentralPanel::default().show(ctx, body);
            } else {
                // Backend without multi-window support: a panel in the main window
                egui::Window::new("ATU-100 tuner").id(egui::Id::new("atu100_window")).open(&mut open).collapsible(false).resizable(false).show(ctx, body);
            }
        });
        let height = (height + 16.0).ceil();
        if (height - self.atu_height).abs() > 1.0 {
            self.atu_height = height;
            ctx.request_repaint();
        }
        if self.atu_settle > 0 {
            self.atu_settle -= 1;
            ctx.request_repaint();
        } else if place.is_some() {
            self.config.atu_window_px = place;
        }
        if !open || on_top != self.config.atu_on_top {
            self.config.atu_on_top = on_top;
            self.config.save();
        }
        if !open {
            self.atu_settle = KPA_SETTLE;
        }
        if let Some(a) = ask {
            self.atu.ask(a);
        }
        if let Some(on) = link {
            self.atu_link(on);
        }
        self.atu_open &= open;
    }

    /// Setup: link the ATU-100 over Bluetooth
    fn atu_setup(&mut self, ui: &mut egui::Ui) {
        ui.label(egui::RichText::new("Tuner: ATU-100 (Bluetooth, optional)").strong());
        if ui
            .checkbox(&mut self.config.atu_used, "Use with this rig")
            .on_hover_text("Each saved rig has its own: tick it for the rig whose antenna goes through the ATU-100")
            .changed()
        {
            self.config.save();
        }
        if !self.config.atu_used {
            ui.label(egui::RichText::new("Off: no Tuner button, and no Bluetooth connection.").small().dim());
            return;
        }
        ui.label(
            egui::RichText::new(
                "Needs the ESP32 module with its Bluetooth firmware. It is sent the frequency the \
                 radio transmits on, and sets the L and C it saved there. It takes one connection \
                 at a time, and the newest wins: close other programs that connect to it.",
            )
            .small()
            .dim(),
        );
        ui.add_space(4.0);
        status_line(ui, self.atu_color(), &self.atu.status_text());

        let link = self.atu.link();
        let scanning = link == atu::AtuLink::Scanning;
        let busy = matches!(
            link,
            atu::AtuLink::Connecting(_) | atu::AtuLink::Connected(_) | atu::AtuLink::Retrying(_)
        );
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!scanning && !busy, egui::Button::new("Scan"))
                .on_hover_text("Look for ATU-100 tuners for about 6 seconds")
                .on_disabled_hover_text("Disconnect the tuner before scanning")
                .clicked()
            {
                self.atu.scan();
            }
            if busy && ui.button("Disconnect").clicked() {
                self.atu_link(false);
            }
        });
        let devices = self.atu.devices();
        for d in &devices {
            ui.horizontal(|ui| {
                let name = d.name.as_deref().unwrap_or("ATU-100");
                let rssi = d.rssi.map(|r| format!("  {} dBm", r)).unwrap_or_default();
                ui.label(egui::RichText::new(format!("{}  {}{}", name, d.address, rssi)).strong());
                if ui.add_enabled(!scanning, egui::Button::new("Connect")).clicked() {
                    self.config.atu_address = Some(d.address.clone());
                    self.atu_link(true);
                }
            });
        }
        if let Some(addr) = self.config.atu_address.clone() {
            ui.horizontal(|ui| {
                ui.label(format!("Linked tuner: {}", addr));
                if !busy && !scanning && ui.small_button("Connect").clicked() {
                    self.atu_link(true);
                }
                if ui
                    .small_button("Forget")
                    .on_hover_text("Disconnect, and stop reconnecting to this tuner")
                    .clicked()
                {
                    self.atu_link(false);
                    self.config.atu_address = None;
                    self.config.save();
                }
            });
        } else if devices.is_empty() {
            ui.label(egui::RichText::new("No tuner linked: click Scan, then Connect next to ATU-100.").small().dim());
        }
        ui.add_space(4.0);
        egui::CollapsingHeader::new("Tuner activity log").default_open(false).show(ui, |ui| {
            if ui.small_button("Clear").clicked() {
                self.atu.clear_log();
            }
            egui::ScrollArea::vertical().id_salt("atu_log_scroll").max_height(140.0).stick_to_bottom(true).show(ui, |ui| {
                for line in self.atu.log_lines() {
                    ui.label(egui::RichText::new(line).monospace().size(11.0));
                }
            });
        });
    }

    /// Every window of this program to the top left of the main screen, a little apart
    fn gather_windows(&mut self, ctx: &egui::Context) {
        let at = |x: f32, y: f32| egui::ViewportCommand::OuterPosition(egui::pos2(x, y));
        ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, at(40.0, 40.0));
        ctx.send_viewport_cmd_to(station::Device::Switch.window_id(), at(120.0, 120.0));
        ctx.send_viewport_cmd_to(egui::ViewportId::from_hash_of("kpa500_window"), at(200.0, 200.0));
        ctx.send_viewport_cmd_to(egui::ViewportId::from_hash_of("atu100_window"), at(280.0, 280.0));
        ctx.send_viewport_cmd_to(station::Device::Kat500.window_id(), at(360.0, 360.0));
        ctx.send_viewport_cmd_to(egui::ViewportId::from_hash_of("analyzer_window"), at(440.0, 440.0));
        (self.config.window_x, self.config.window_y) = (40.0, 40.0);
        let k = ctx.pixels_per_point();
        self.config.switch_window_px = Some([120.0 * k, 120.0 * k]);
        self.config.kpa_window_px = Some([200.0 * k, 200.0 * k]);
        self.config.atu_window_px = Some([280.0 * k, 280.0 * k]);
        self.config.kat_window_px = Some([360.0 * k, 360.0 * k]);
        self.config.ana_window_px = Some([440.0 * k, 440.0 * k]);
        self.config.save();
    }

    /// The antenna switch and the KAT500 there are to show: this rig's, or the base's
    fn station_has(&self) -> (bool, bool) {
        if self.config.remote_on {
            self.base_station
        } else {
            (self.config.switch_used, self.config.kat_used)
        }
    }

    /// Setup: the WR9R antenna switch and the KAT500
    fn station_setup(&mut self, ui: &mut egui::Ui) {
        let weak = |s: &str| egui::RichText::new(s).small().dim();
        let far = self.config.remote_on;
        let mut save = false;
        for (title, used, tip, on, off, shack) in [
            (
                "Antenna switch: WR9R (network, optional)",
                &mut self.config.switch_used,
                "Each saved rig has its own: tick it for the rig whose antennas go through the switch",
                "The Antennas button opens its window, with its address, the antennas and the band table.",
                "Off: no Antennas button, and no connection to it.",
                "The antenna switch is the shack PC's: the Antennas button shows it when it has one.",
            ),
            (
                "Tuner: Elecraft KAT500 (network, optional)",
                &mut self.config.kat_used,
                "Each saved rig has its own: tick it for the rig whose antenna goes through the KAT500",
                "The KAT500 button opens its window, with its address, mode, port, SWR and TUNE. It needs \
                 Elecraft's KAT500 remote server or KAT500 Server.",
                "Off: no KAT500 button, and no connection to it.",
                "The KAT500 is the shack PC's: the KAT500 button shows it when it has one.",
            ),
        ] {
            ui.label(egui::RichText::new(title).strong());
            if far {
                ui.label(weak(shack));
            } else {
                save |= ui.checkbox(used, "Use with this rig").on_hover_text(tip).changed();
                ui.label(weak(if *used { on } else { off }));
            }
            ui.add_space(8.0);
        }
        if save {
            self.config.save();
        }
    }

    /// Setup: the KPA500's COM port
    fn kpa_setup(&mut self, ui: &mut egui::Ui) {
        ui.label(egui::RichText::new("Amplifier: Elecraft KPA500 (serial, optional)").strong());
        let weak = |s: &str| egui::RichText::new(s).small().dim();
        if self.config.remote_on {
            ui.label(weak("The amplifier is the shack PC's: the AMP button shows it when it has one."));
            return;
        }
        if ui
            .checkbox(&mut self.config.kpa_used, "Use with this rig")
            .on_hover_text("Each saved rig has its own: tick it for the rig the KPA500 is connected to")
            .changed()
        {
            self.config.kpa15_used &= !self.config.kpa_used; // (one amplifier at a time)
            self.config.save();
        }
        if !self.config.kpa_used {
            ui.label(weak("Off: no AMP button, no drive limit, and its COM port is left alone."));
            return;
        }
        ui.label(weak(
            "A USB serial cable from this PC to the amplifier's RS232 PC jack (not XCVR). The radio keys it \
             and sets its band as before. Each saved rig has its own setting.",
        ));
        ui.horizontal(|ui| {
            ui.label("COM port:");
            let was = self.config.kpa_port.clone();
            egui::ComboBox::from_id_salt("kpa_port_combo")
                .selected_text(if was.is_empty() { "None" } else { &was })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.config.kpa_port, String::new(), "None");
                    for p in self.available_ports.iter().filter(|p| **p != self.config.comm_port) {
                        ui.selectable_value(&mut self.config.kpa_port, p.clone(), p);
                    }
                });
            if ui.button("Rescan").clicked() {
                self.available_ports =
                    serialport::available_ports().unwrap_or_default().into_iter().map(|p| p.port_name).collect();
            }
            let was_rate = self.config.kpa_rate;
            egui::ComboBox::from_id_salt("kpa_rate_combo")
                .width(64.0)
                .selected_text(was_rate.to_string())
                .show_ui(ui, |ui| {
                    for r in kpa500::RATES {
                        ui.selectable_value(&mut self.config.kpa_rate, r, r.to_string());
                    }
                })
                .response
                .on_hover_text("As its menu has it for the PC port: 38400 unless it was changed");
            if was != self.config.kpa_port || was_rate != self.config.kpa_rate {
                self.config.save();
                self.kpa_port();
            }
        });
        ui.horizontal(|ui| {
            ui.label("Most drive in OPER:");
            let r = ui.add(egui::DragValue::new(&mut self.config.kpa_drive).range(1.0..=60.0).speed(0.2).suffix(" W"));
            if r.changed() {
                self.config.save();
            }
            r.on_hover_text(
                "While the KPA500 is in OPER, or about to go there, no power above this reaches the \
                 radio from anywhere (this PC, Hamlib, the laptop). A higher power is lowered to it \
                 before OPER. Turned above it at the radio's own knob: the amplifier goes to STBY.",
            );
        });
        if self.kpa.is_set_up() && self.kpa.view().kind == kpa500::Model::Kpa500 {
            let v = self.kpa.view();
            let color = if v.on { egui::Color32::from_rgb(60, 190, 110) } else { egui::Color32::from_rgb(230, 170, 40) };
            status_line(ui, color, if v.status.is_empty() { "Looking for it..." } else { &v.status });
        } else if !self.config.kpa_port.is_empty() {
            ui.label(weak("That is the radio's COM port: pick the amplifier's."));
        }
    }

    /// Setup: the KPA1500, by USB or the network
    fn kpa15_setup(&mut self, ui: &mut egui::Ui) {
        ui.label(egui::RichText::new("Amplifier and tuner: Elecraft KPA1500 (USB or network, optional)").strong());
        let weak = |s: &str| egui::RichText::new(s).small().dim();
        if self.config.remote_on {
            ui.label(weak("The amplifier is the shack PC's: the AMP button shows it when it has one."));
            return;
        }
        let mut save = false;
        if ui
            .checkbox(&mut self.config.kpa15_used, "Use with this rig")
            .on_hover_text("Each saved rig has its own: tick it for the rig the KPA1500 is connected to. It takes the KPA500's place there")
            .changed()
        {
            self.config.kpa_used &= !self.config.kpa15_used;
            save = true;
        }
        if !self.config.kpa15_used {
            if save {
                self.config.save();
            }
            ui.label(weak("Off: no AMP button, no drive limit, and no connection."));
            return;
        }
        save |= ui
            .checkbox(&mut self.config.kpa15_sim, "Simulation (no amplifier needed)")
            .on_hover_text(
                "A pretend KPA1500 inside the program, to try its window. Leave it off with a real one. \
                 It gives watts while the radio transmits, and ends a TUNE after 4 seconds of that.",
            )
            .changed();
        ui.label(weak(
            "New, from Elecraft's documents: not yet tried on a real KPA1500. Try it at low power into a \
             dummy load first, with a hand on the amplifier. The radio keys it as before.",
        ));
        if self.config.kpa15_sim {
            let t = "SIMULATION: nothing here is connected to an amplifier. Your radio is real: have any \
                     real amplifier off, as this does not see or limit it.";
            ui.add(egui::Label::new(egui::RichText::new(t).color(widgets::readable(egui::Color32::from_rgb(230, 170, 40)))).wrap());
            ui.horizontal(|ui| {
                ui.label("Show a fault:");
                for (text, code) in [("High SWR", 0x91), ("Too much drive", 0x60), ("Too hot", 0x40)] {
                    if ui.small_button(text).clicked() {
                        self.kpa.sim_fault(code);
                    }
                }
            });
        }
        ui.add_enabled_ui(!self.config.kpa15_sim, |ui| {
        ui.horizontal(|ui| {
            ui.label("Connection:");
            save |= ui.radio_value(&mut self.config.kpa15_net, false, "USB").on_hover_text("A USB cable from this PC to its Host PC port").changed();
            save |= ui
                .radio_value(&mut self.config.kpa15_net, true, "Network")
                .on_hover_text("It takes one program at a time this way: end KPA1500 Utility's network connection first")
                .changed();
        });
        if self.config.kpa15_net {
            ui.horizontal(|ui| {
                ui.label("Address:");
                // (taken once it is typed: half an address may be another device's)
                let mut host = self.kpa15_host.take().unwrap_or_else(|| self.config.kpa15_host.clone());
                let r = ui
                    .add(egui::TextEdit::singleline(&mut host).desired_width(130.0).hint_text("192.168.1.50"))
                    .on_hover_text("The amplifier's IP address: KPA1500 Utility's Network tab shows it");
                if r.lost_focus() {
                    self.config.kpa15_host = host.trim().to_string();
                    save = true;
                } else if r.has_focus() {
                    self.kpa15_host = Some(host);
                }
                ui.label("Port:");
                save |= ui.add(egui::DragValue::new(&mut self.config.kpa15_tcp).range(1..=65535).speed(0.1)).changed();
            });
        } else {
            ui.horizontal(|ui| {
                ui.label("COM port:");
                let was = (self.config.kpa15_port.clone(), self.config.kpa15_rate);
                egui::ComboBox::from_id_salt("kpa15_port_combo")
                    .selected_text(if was.0.is_empty() { "None" } else { &was.0 })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.config.kpa15_port, String::new(), "None");
                        for p in self.available_ports.iter().filter(|p| **p != self.config.comm_port) {
                            ui.selectable_value(&mut self.config.kpa15_port, p.clone(), p);
                        }
                    });
                if ui.button("Rescan").clicked() {
                    self.available_ports =
                        serialport::available_ports().unwrap_or_default().into_iter().map(|p| p.port_name).collect();
                }
                egui::ComboBox::from_id_salt("kpa15_rate_combo")
                    .width(70.0)
                    .selected_text(was.1.to_string())
                    .show_ui(ui, |ui| {
                        for r in kpa500::kpa1500::RATES {
                            ui.selectable_value(&mut self.config.kpa15_rate, r, r.to_string());
                        }
                    })
                    .response
                    .on_hover_text("Its Host PC speed: 230400 unless it was changed");
                save |= was != (self.config.kpa15_port.clone(), self.config.kpa15_rate);
            });
        }
        });
        ui.horizontal(|ui| {
            ui.label("Most drive in OPER:");
            let r = ui.add(egui::DragValue::new(&mut self.config.kpa15_drive).range(10.0..=100.0).speed(0.2).suffix(" W"));
            save |= r.changed();
            r.on_hover_text(
                "While the KPA1500 is in OPER, or about to go there, no power above this reaches the \
                 radio from anywhere (this PC, Hamlib, the laptop). A higher power is lowered to it \
                 before OPER. Turned above it at the radio's own knob: the amplifier goes to STBY.",
            );
        });
        ui.label(weak("Full output takes 50 to 60 W on some bands (10 and 6 m above all): raise it once you know what yours needs."));
        if save {
            self.config.save();
            self.kpa_port();
        }
        if self.kpa.is_set_up() && self.kpa.view().kind == kpa500::Model::Kpa1500 {
            let v = self.kpa.view();
            let color = if v.on { egui::Color32::from_rgb(60, 190, 110) } else { egui::Color32::from_rgb(230, 170, 40) };
            status_line(ui, color, if v.status.is_empty() { "Looking for it..." } else { &v.status });
        } else if !self.config.kpa15_net && !self.config.kpa15_port.is_empty() {
            ui.label(weak("That is the radio's COM port: pick the amplifier's."));
        }
    }

    /// At the remote: the station window shows the base's antenna switch and KAT500, and what
    /// is clicked there goes to the base as a request.
    fn station_at_remote(&mut self) {
        let connected = self.link.is_connected();
        let may_tx = self.remote_may_tx(false);
        if let Some(i) = self.link.info() {
            self.base_station = (!i.no_switch, !i.no_kat);
        }
        let (asks, tune) = self.station.at_remote(self.link.station(), connected, may_tx);
        match tune {
            Some(true) if may_tx => self.kat_asked = Some(Instant::now()),
            Some(_) => self.kat_asked = None,
            None => {}
        }
        self.link.ask(asks, tune.filter(|on| !on || may_tx));
        // The base stops the KAT500 unless it keeps hearing that we are here
        let asked = self.kat_asked.is_some_and(|t| t.elapsed() < Duration::from_secs(2));
        if connected && (asked || self.link.info().is_some_and(|i| i.kat_tune)) {
            self.link.kat_going();
            self.egui_ctx.request_repaint_after(Duration::from_millis(200));
        }
    }

    fn remote_frame(&mut self) {
        // The feed goes on while the speaker is muted
        // Never the speaker into the cable: VARA and WSJT-X would hear everything twice. Windows
        // may have made the cable its default output, so that is looked up now and then.
        if (self.config.remote_on || self.app_audio_on()) && self.default_out.1.is_none_or(|t| t.elapsed() > Duration::from_secs(3)) {
            self.default_out = (audio::default_output(), Some(Instant::now()));
        }
        let c = &self.config;
        let plays_on = if c.remote_speaker.is_empty() { &self.default_out.0 } else { &c.remote_speaker };
        self.speaker_is_cable = !c.remote_feed.is_empty() && audio::into_cable(plays_on, &c.remote_feed, &c.remote_programs);
        let monitor_is_cable = audio::into_cable(plays_on, &c.remote_feed, &c.remote_programs);
        self.speaker.set((c.remote_on && !c.remote_mute && !self.speaker_is_cable).then_some(c.remote_speaker.as_str()));
        self.feed.set(Some(c.remote_feed.as_str()).filter(|d| c.remote_on && !d.is_empty()));
        // (the ear hears loudness in steps of ratio, not of amount)
        // (silent while talking: the microphone would hear it)
        let talking = self.talks();
        let c = &self.config;
        self.speaker.player.lock().unwrap().volume =
            if c.remote_on && talking { 0.0 } else { c.remote_volume * c.remote_volume };
        // (its own level: neither the volume nor Mute touches it)
        let monitors = c.remote_on && c.remote_monitor > 0.0 && !c.remote_programs.is_empty() && !monitor_is_cable;
        self.monitor.set(monitors.then_some(c.remote_speaker.as_str()));
        self.monitor.player.lock().unwrap().volume = c.remote_monitor * c.remote_monitor;
        let out = Some(c.radio_sound_out.as_str())
            .filter(|d| !c.remote_on && !d.is_empty() && ((c.share_tx && self.base.peer().is_some()) || self.app_audio_on()));
        self.radio_out.set(out);
        self.app_audio_frame();
        if self.config.remote_on {
            self.remote_key();
            self.station_at_remote();
            self.wsjtx_frame();
            self.link.set_logger(self.config.remote_logger.then_some(self.config.n3fjp_port));
            self.link.set_sound_out(remote::SoundOut {
                mic: self.config.remote_mic.clone(),
                mic_gain: self.config.remote_mic_gain,
                mic_ready: self.voice_mode() && self.remote_may_tx(false) && self.link.info().is_some_and(|i| i.tx_problem.is_empty()),
                programs: self.config.remote_programs.clone(),
            });
            if self.link.is_connected() && self.link.info().is_some_and(|i| self.config.follow_base(&i)) {
                self.apply_p3_present();
            }
            // Minimized, nothing is drawn: no spectrum, meters or LCD over the network, so the
            // sound has it to itself (they come back with the window)
            let shown = !self.minimized;
            self.link.set_wants(remote::Wants {
                meters: shown && self.config.meters_polled(),
                lcd: shown && self.config.lcd_shown(),
                passband: shown && (self.config.iq_active() || self.config.audio_shown() || self.config.skimmer_shown()),
                cw_decode: self.config.cw_decode_enabled,
                skim: shown && self.config.skimmer_shown(),
                sound: !self.config.remote_mute
                    || !self.config.remote_feed.is_empty()
                    || (shown && self.config.audio_shown()),
                station: self.station.any_open(),
                half_span: self.span_hz,
                on_b: self.tune_target == TuneTarget::B,
                no_spectrum: !shown || self.config.remote_spectrum == 0,
                spectrum_ms: 1000 / self.config.remote_spectrum.max(1),
                sound_rate: self.config.remote_sound_rate,
            });
            return;
        }
        self.station.at_home();
        if !self.base.is_running() {
            return;
        }
        let wants = self.base.wants();
        // The antenna switch and KAT500, for the remote
        {
            let st = self.rig_state.lock().unwrap();
            let rig = station::RigNow {
                connected: st.connected,
                tx: st.is_tx,
                band: rigctl::band_of_hz(st.frequency).or(st.band_a),
            };
            drop(st);
            let asks = self.base.take_asks();
            if !asks.is_empty() {
                self.send_cat("TQ;");
            }
            let view = self.station.serve(wants.station, asks, rig, || self.base.may_switch());
            if self.station.is_holding() {
                let _ = self.serial_tx.send(SerialCmd::Wake);
            }
            self.base.set_station(view);
            if wants.station || self.station.is_serving() {
                self.egui_ctx.request_repaint_after(Duration::from_millis(100));
            }
        }
        if wants != self.base_wants {
            self.base_wants = wants;
            self.sync_display_flags();
        }
        let (pan_status, pan_ok) = self.iq.status();
        let scope = self.config.iq_source == IqSource::Scope;
        let cw = self.cw_listener.status();
        self.base.set_info(remote::BaseInfo {
            radio: self.config.radio,
            has_2m: self.config.has_2m,
            pan: match (self.config.iq_active(), scope) {
                (false, _) => remote::Pan::None,
                (true, true) => remote::Pan::Scope,
                (true, false) => remote::Pan::Iq,
            },
            pan_rate: 0, // (remote.rs knows it)
            pan_problem: if self.config.iq_active() && !pan_ok { pan_status } else { String::new() },
            cw_problem: if !self.cw_from_audio() {
                String::new()
            } else if self.config.cw_audio_in.is_empty() {
                "Choose the radio's sound input in Setup at the base".into()
            } else if !cw.ok {
                cw.text
            } else {
                String::new()
            },
            cw_wpm: cw.heard.wpm.map(|w| w.round() as u32),
            sound_problem: String::new(), // (remote.rs knows it)
            sound_in: self.config.cw_audio_in.clone(),
            may_tx: self.config.share_tx,
            tx_problem: if self.config.radio_sound_out.is_empty() {
                "choose \"Sound to the radio\" in Setup at the base".into()
            } else {
                self.radio_out.problem()
            },
            watchdog_ms: self.config.share_watchdog_ms,
            logger: (self.config.n3fjp_host.trim().to_string(), self.config.n3fjp_port),
            keyed: None,
            trips: 0,
            trip_why: String::new(), // (these too)
            wsjtx_problem: String::new(),
            kat_tune: false,
            no_switch: !self.config.switch_used,
            no_kat: !self.config.kat_used,
            offsets: comms::mode_list().iter().map(|&(name, id)| (id, self.config.iq_offset_in(name))).collect(),
        });
    }

    fn iq_trims(&self) -> iq::Trims {
        if self.config.iq_source == IqSource::Rtl {
            // The dongle makes its own I/Q: nothing to balance, only the mirror
            return iq::Trims { swap: self.config.rtl_swap, gain: 1.0, phase_deg: 0.0, auto: false };
        }
        iq::Trims {
            swap: self.config.iq_swap,
            gain: self.config.iq_gain,
            phase_deg: self.config.iq_phase_deg,
            auto: self.config.iq_auto,
        }
    }

    /// (Re)start the I/Q panadapter with the Setup choices, and show its span.
    fn start_iq(&mut self) {
        // (what was measured may not hold for other settings; it starts again by itself)
        if let Some(feed) = self.drift.set(None, 0, &self.rig_state, &self.egui_ctx) {
            self.iq.set_drift_meter(feed);
        }
        let source = match self.config.iq_source {
            _ if self.config.remote_on => iq::Source::Remote,
            IqSource::Sound => iq::Source::Sound {
                device: self.config.iq_device.clone(),
                rate: self.config.iq_rate,
            },
            IqSource::Rtl => iq::Source::Rtl(iq::rtl::Params {
                addr: self.config.rtl_addr.trim().to_string(),
                if_hz: self.config.rtl_if_hz,
                direct: self.config.rtl_direct,
                agc: self.config.rtl_agc,
                launch: if !self.config.rtl_autostart {
                    iq::rtl::Launch::Off
                } else {
                    match iq::rtl::find_rtl_tcp(&self.config.rtl_tcp_path) {
                        Some(exe) => iq::rtl::Launch::Exe(exe),
                        None => iq::rtl::Launch::NotFound,
                    }
                },
            }),
            IqSource::Scope => {
                iq::Source::Ft710(Arc::clone(&self.rig_state), Arc::clone(&self.scope_avg))
            }
        };
        self.iq.start(
            source,
            self.iq_trims(),
            self.config.iq_image.clone(),
            self.egui_ctx.clone(),
        );
        self.iq_view.clear();
        self.set_iq_span(self.config.iq_span_hz);
    }

    /// RTL-SDR: correct the IF frequency from a carrier VFO A is tuned to, so it lands where
    /// the mode's default offset puts it; the per-mode offsets go back to their defaults.
    /// Returns a note for Setup.
    fn calibrate_rtl_if(&mut self) -> String {
        let Some(sp) = self.iq.spectrum() else {
            return "No RTL-SDR signal yet.".into();
        };
        let floor = sp.median_db();
        let Some((f, db)) = sp.strongest(-3_000.0, 3_000.0, 40.0).filter(|&(_, db)| db > floor + 15.0) else {
            return "No clear carrier within 3 kHz of VFO A.".into();
        };
        // The carrier should sit at -default offset (where the display puts VFO A)
        let mode = self.config.mode.clone();
        let want = -((config::rtl_default_offset(&mode) + self.config.rtl_wide_now) as f64);
        let err = f - want;
        // Retuning the dongle up moves the samples down (mirrored when swapped)
        let step = if self.config.rtl_swap { -err } else { err };
        let old = self.config.rtl_if_hz;
        self.config.rtl_if_hz = (old as f64 + step).round().clamp(1_000_000.0, 500_000_000.0) as u32;
        self.config.rtl_offsets.clear();
        self.config.rtl_drift = 0;
        self.config.save();
        self.start_iq();
        format!(
            "{}: carrier {:+.0} Hz from where it belongs, {:.0} dB over the noise. IF {} -> {} Hz \
             ({:+} Hz); per-mode offsets back to defaults.",
            mode,
            err,
            db - floor,
            old,
            self.config.rtl_if_hz,
            self.config.rtl_if_hz as i64 - old as i64
        )
    }

    /// The whole width of the I/Q spectrum, Hz: ours, or the base's
    fn iq_rate(&self) -> Option<i64> {
        if self.config.remote_on {
            self.link.info().map(|i| i.pan_rate as i64).filter(|&r| r > 0)
        } else {
            self.iq.spectrum().map(|s| s.rate as i64)
        }
    }

    /// Show `half_span` on the I/Q display: one of PANADAPTER_SPANS, or one between them.
    fn set_iq_span(&mut self, half_span: i64) {
        self.span_hz = half_span.clamp(ZOOM_MIN_HZ, ZOOM_MAX_HZ);
        let named = PANADAPTER_SPANS.iter().find(|s| s.1 == self.span_hz);
        self.active_span_label = named.map_or(String::new(), |s| s.0.to_string());
    }

    /// Ctrl + wheel over the panadapter: closer or wider about the VFO in its middle. The
    /// FT-710's scope has spans of its own: one step of those. Not for the P3's picture.
    fn zoom(&mut self, notches: i64) {
        if !self.config.iq_active() || notches == 0 {
            return;
        }
        if self.config.iq_source != IqSource::Scope {
            self.set_iq_span(zoomed(self.span_hz, notches, self.iq_rate()));
            self.config.iq_span_hz = self.span_hz; // (saved with the next save, and at the end)
        } else if self.scope_zoom_at.is_none_or(|t| t.elapsed() >= Duration::from_millis(250)) {
            // (the radio takes a moment to change, and the display follows what it sends)
            let now = ft710::SPANS.iter().position(|s| s.1 == 2 * self.span_hz);
            let Some(i) = now else { return };
            let to = i as i64 - notches.signum();
            if let Some((_, _, n)) = usize::try_from(to).ok().and_then(|i| ft710::SPANS.get(i)) {
                self.send_cat(&format!("~SS05{}0000;", n));
                self.scope_zoom_at = Some(Instant::now());
            }
        }
    }

    /// (Re)start the Hamlib-compatible network server with the current settings.
    fn start_rigctl(&mut self) {
        self.rigctl.start(
            self.config.hamlib_port,
            self.config.hamlib_allow_lan,
            Arc::clone(&self.rig_state),
            self.serial_tx.clone(),
            Arc::clone(&self.running),
            self.programs.clone(),
        );
    }

    /// Stop the network server first on exit so a keyed transmitter is released.
    fn shutdown_rigctl(&mut self) {
        self.rigctl.stop();
    }

    /// At the remote, N3FJP is the base's. F-keys pressed in it are for the base then: both
    /// would send the message.
    fn logger_is_base(&self) -> bool {
        self.config.remote_on && self.config.remote_logger
    }

    /// (Re)connect the N3FJP API link with the current settings.
    fn start_n3fjp(&mut self) {
        self.n3fjp.set_fkeys(self.config.cw_n3fjp_fkeys && !self.logger_is_base());
        let host = self.config.n3fjp_host.clone();
        self.n3fjp.start(
            &host,
            self.config.n3fjp_port,
            Arc::clone(&self.rig_state),
            self.serial_tx.clone(),
            Arc::clone(&self.running),
        );
    }

    fn shutdown_n3fjp(&mut self) {
        self.n3fjp.stop();
    }

    /// (Re)start polling PstRotatorAz for the compass with the current settings.
    fn start_rotator(&mut self) {
        let host = self.config.rotator_host.clone();
        self.rotator
            .start(&host, self.config.rotator_port, Arc::clone(&self.running));
        self.rotator.set_travel(self.config.rotator_travel_from.map(f32::from), self.config.rotator_last);
        // Only this app turns the rotator (AUTO / GO): PstRotatorAz's own tracking off
        self.rotator.manual_mode();
        self.rotator_auto_sent = None;
    }

    /// (Re)connect to the DX cluster node with the current settings.
    fn start_cluster(&mut self) {
        let cfg = feeds::ClusterSettings {
            host: self.config.cluster_host.trim().to_string(),
            port: self.config.cluster_port,
            call: self.config.cluster_call.trim().to_uppercase(),
            password: self.config.cluster_password.clone(),
            login_cmds: self.config.cluster_login_cmds.clone(),
        };
        self.cluster.start_cluster(cfg, Arc::clone(&self.running));
    }

    /// (Re)start polling POTA with the current settings.
    fn start_pota(&mut self) {
        self.pota.start_pota(
            self.config.pota_poll_secs,
            self.config.spot_max_age(),
            Arc::clone(&self.running),
        );
    }

    /// Turn a spot feed on or off (from the Spots menu or the settings window).
    /// N3FJP only shows / hides its spots: the link itself is set up in Setup.
    fn set_feed(&mut self, source: spots::SpotSource, on: bool) {
        match source {
            spots::SpotSource::N3fjp => self.config.spots_show = on,
            spots::SpotSource::Cluster => {
                self.config.cluster_enabled = on;
                if on {
                    self.start_cluster();
                } else {
                    self.cluster.stop();
                    self.spots.clear_source(source);
                }
            }
            spots::SpotSource::Pota => {
                self.config.pota_enabled = on;
                if on {
                    self.start_pota();
                } else {
                    self.pota.stop();
                    self.spots.clear_source(source);
                }
            }
        }
        self.config.save();
    }

    fn feed_on(&self, source: spots::SpotSource) -> bool {
        match source {
            spots::SpotSource::N3fjp => self.config.spots_show,
            spots::SpotSource::Cluster => self.config.cluster_enabled,
            spots::SpotSource::Pota => self.config.pota_enabled,
        }
    }

    /// Status dot colour and text for a feed.
    fn feed_status(&self, source: spots::SpotSource) -> (egui::Color32, String) {
        let green = egui::Color32::from_rgb(60, 190, 110);
        let amber = egui::Color32::from_rgb(230, 170, 40);
        let (running, connected, status) = match source {
            spots::SpotSource::N3fjp => (
                self.n3fjp.is_running(),
                self.n3fjp.is_connected(),
                if self.n3fjp.is_running() {
                    self.n3fjp.status()
                } else {
                    "N3FJP link is off (turn it on in Setup)".to_string()
                },
            ),
            spots::SpotSource::Cluster => (
                self.cluster.is_running(),
                self.cluster.is_connected(),
                self.cluster.status(),
            ),
            spots::SpotSource::Pota => (
                self.pota.is_running(),
                self.pota.is_connected(),
                self.pota.status(),
            ),
        };
        let color = if connected {
            green
        } else if running {
            amber
        } else {
            egui::Color32::GRAY
        };
        (color, status)
    }

    /// The "Spots" drop-down in the top bar: a checkbox per feed, and the settings window.
    fn spots_menu(&mut self, ui: &mut egui::Ui) {
        let on: Vec<&str> = spots::SpotSource::ALL
            .into_iter()
            .filter(|&s| self.feed_on(s))
            .map(|s| s.short())
            .collect();
        let title = if on.is_empty() {
            "Spots: off ⏷".to_string()
        } else {
            format!("Spots: {} ⏷", on.join("+"))
        };
        ui.menu_button(title, |ui| {
            ui.set_min_width(230.0);
            ui.label(egui::RichText::new("Show spots from").strong());
            let counts = self.spots.counts();
            for (i, src) in spots::SpotSource::ALL.into_iter().enumerate() {
                ui.horizontal(|ui| {
                    let (dot, status) = self.feed_status(src);
                    ui.colored_label(widgets::readable(dot), "●").on_hover_text(&status);
                    let mut on = self.feed_on(src);
                    let label = egui::RichText::new(src.label()).color(widgets::readable(src.color()));
                    if ui.checkbox(&mut on, label).on_hover_text(&status).changed() {
                        self.set_feed(src, on);
                    }
                    if counts[i] > 0 {
                        ui.label(egui::RichText::new(format!("{}", counts[i])).small().dim());
                    }
                });
            }
            ui.separator();
            if ui.button("Filters, logins & settings…").clicked() {
                self.spot_settings_open = true;
                ui.close_menu();
            }
            if ui.button("Clear all spots").clicked() {
                self.spots.clear();
                ui.close_menu();
            }
        });
    }

    /// "DX spot feeds & filters" window: logins / hosts for each feed, and the band and
    /// continent filters.
    fn show_spot_settings_window(&mut self, ctx: &egui::Context) {
        if !self.spot_settings_open {
            return;
        }
        let mut open = true;
        let mut changed = false;
        let mut restart_cluster = false;
        let mut restart_pota = false;
        egui::Window::new("DX spot feeds & filters")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(440.0)
            .show(ctx, |ui| {
                // ---- Feeds ----
                ui.label(egui::RichText::new("Feeds").strong());

                // N3FJP
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    let src = spots::SpotSource::N3fjp;
                    let mut on = self.feed_on(src);
                    if ui
                        .checkbox(&mut on, egui::RichText::new("N3FJP").color(widgets::readable(src.color())))
                        .changed()
                    {
                        self.set_feed(src, on);
                    }
                    let (dot, status) = self.feed_status(src);
                    ui.colored_label(widgets::readable(dot), "●");
                    ui.label(egui::RichText::new(status).small());
                });
                ui.label(
                    egui::RichText::new(
                        "Spots relayed by N3FJP over the N3FJP link (host / port in Setup). \
                         N3FJP's own DX Spotting filters apply first.",
                    )
                    .small()
                    .dim(),
                );

                // DX cluster
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let src = spots::SpotSource::Cluster;
                    let mut on = self.feed_on(src);
                    if ui
                        .checkbox(
                            &mut on,
                            egui::RichText::new("DX cluster (DXSpider / AR-Cluster / CC)")
                                .color(widgets::readable(src.color())),
                        )
                        .changed()
                    {
                        self.set_feed(src, on);
                    }
                    let (dot, _) = self.feed_status(src);
                    ui.colored_label(widgets::readable(dot), "●");
                });
                egui::Grid::new("cluster_grid")
                    .num_columns(2)
                    .spacing([10.0, 4.0])
                    .show(ui, |ui| {
                        ui.label("Node:");
                        ui.horizontal(|ui| {
                            changed |= ui
                                .add(
                                    egui::TextEdit::singleline(&mut self.config.cluster_host)
                                        .hint_text("host name or IP")
                                        .desired_width(180.0),
                                )
                                .changed();
                            ui.label("Port:");
                            changed |= ui
                                .add(
                                    egui::DragValue::new(&mut self.config.cluster_port)
                                        .range(1..=65535),
                                )
                                .changed();
                        });
                        ui.end_row();
                        ui.label("Login call:");
                        changed |= ui
                            .add(
                                egui::TextEdit::singleline(&mut self.config.cluster_call)
                                    .hint_text("your callsign")
                                    .desired_width(110.0),
                            )
                            .changed();
                        ui.end_row();
                        ui.label("Password:");
                        changed |= ui
                            .add(
                                egui::TextEdit::singleline(&mut self.config.cluster_password)
                                    .password(true)
                                    .hint_text("only if the node asks")
                                    .desired_width(110.0),
                            )
                            .on_hover_text("Saved in p3_config.json as plain text")
                            .changed();
                        ui.end_row();
                        ui.label("After login:");
                        changed |= ui
                            .add(
                                egui::TextEdit::multiline(&mut self.config.cluster_login_cmds)
                                    .desired_rows(2)
                                    .desired_width(180.0),
                            )
                            .on_hover_text(
                                "Commands sent once logged in, one per line. \
                                 \"sh/dx 30\" fetches the last 30 spots so the panadapter \
                                 does not start empty.",
                            )
                            .changed();
                        ui.end_row();
                    });
                ui.horizontal(|ui| {
                    if ui
                        .button(if self.cluster.is_running() {
                            "Apply (reconnects)"
                        } else {
                            "Connect"
                        })
                        .clicked()
                    {
                        self.config.cluster_enabled = true;
                        restart_cluster = true;
                        changed = true;
                    }
                    let (dot, status) = self.feed_status(spots::SpotSource::Cluster);
                    ui.colored_label(widgets::readable(dot), "●");
                    ui.label(egui::RichText::new(status).small());
                });
                egui::CollapsingHeader::new("Cluster activity log")
                    .default_open(false)
                    .show(ui, |ui| {
                        if ui.small_button("Clear").clicked() {
                            self.cluster.clear_log();
                        }
                        egui::ScrollArea::vertical()
                            .id_salt("cluster_log_scroll")
                            .max_height(120.0)
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                for line in self.cluster.log_lines() {
                                    ui.label(egui::RichText::new(line).monospace().size(11.0));
                                }
                            });
                    });

                // POTA
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let src = spots::SpotSource::Pota;
                    let mut on = self.feed_on(src);
                    if ui
                        .checkbox(
                            &mut on,
                            egui::RichText::new("POTA activators").color(widgets::readable(src.color())),
                        )
                        .changed()
                    {
                        self.set_feed(src, on);
                    }
                    ui.label("every");
                    if ui
                        .add(
                            egui::DragValue::new(&mut self.config.pota_poll_secs)
                                .range(30..=600)
                                .suffix(" s"),
                        )
                        .changed()
                    {
                        changed = true;
                        restart_pota = self.pota.is_running();
                    }
                    let (dot, status) = self.feed_status(spots::SpotSource::Pota);
                    ui.colored_label(widgets::readable(dot), "●");
                    ui.label(egui::RichText::new(status).small());
                });
                ui.label(
                    egui::RichText::new("From api.pota.app, no login needed.")
                        .small()
                        .dim(),
                );

                ui.add_space(8.0);
                ui.separator();

                // ---- Filters ----
                ui.label(egui::RichText::new("Filters (what the panadapter shows)").strong());
                ui.add_space(2.0);
                ui.label("Bands (untick to hide):");
                ui.horizontal_wrapped(|ui| {
                    for (name, id) in comms::all_bands() {
                        let mut shown = !self.config.spot_hidden_bands.contains(&id);
                        if ui.checkbox(&mut shown, name.trim_end_matches(" M")).changed() {
                            self.config.spot_hidden_bands.retain(|&b| b != id);
                            if !shown {
                                self.config.spot_hidden_bands.push(id);
                            }
                            changed = true;
                        }
                    }
                });

                ui.add_space(4.0);
                ui.label("Continents of the spotted station (untick to hide):");
                ui.horizontal_wrapped(|ui| {
                    for c in dxcc::Continent::ALL {
                        let code = c.code().to_string();
                        let mut shown = !self.config.spot_hidden_continents.contains(&code);
                        if ui
                            .checkbox(&mut shown, c.code())
                            .on_hover_text(c.name())
                            .changed()
                        {
                            self.config.spot_hidden_continents.retain(|x| *x != code);
                            if !shown {
                                self.config.spot_hidden_continents.push(code);
                            }
                            changed = true;
                        }
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("Apply the continent filter to:");
                    for (i, src) in spots::SpotSource::ALL.into_iter().enumerate() {
                        changed |= ui
                            .checkbox(&mut self.config.spot_continent_filter_feeds[i], src.short())
                            .changed();
                    }
                });
                ui.label(
                    egui::RichText::new(format!("Continents from {}.", dxcc::source_description()))
                        .small()
                        .dim(),
                );

                ui.add_space(4.0);
                changed |= ui
                    .checkbox(
                        &mut self.config.spot_hide_skimmers,
                        "Hide skimmer / RBN spots (spotter ends in -#)",
                    )
                    .changed();
                ui.horizontal(|ui| {
                    ui.label("Mark as needed");
                    let at = (self.config.needed_alert as usize).min(needed::ALERTS.len() - 1);
                    egui::ComboBox::from_id_salt("needed_combo")
                        .width(330.0)
                        .selected_text(needed::ALERTS[at])
                        .show_ui(ui, |ui| {
                            for (i, t) in needed::ALERTS.into_iter().enumerate() {
                                changed |= ui.selectable_value(&mut self.config.needed_alert, i as u8, t).changed();
                            }
                        })
                        .response
                        .on_hover_text(
                            "Looks each spot's country up in N3FJP's log. A country that is not in the log at all \
                             gets a red flag, one needed in the other way a yellow flag; COUNTRY in the log line \
                             is marked the same way.",
                        );
                });
                if self.config.needed_alert != 0 && (!self.n3fjp.is_connected() || self.n3fjp.needed().unanswered()) {
                    let why = if self.n3fjp.is_connected() {
                        "This N3FJP program does not tell which countries are needed (AC Log does)."
                    } else {
                        "Needed countries come from N3FJP's log: needs the N3FJP link (Setup)."
                    };
                    ui.label(egui::RichText::new(why).small().dim());
                }
                ui.horizontal(|ui| {
                    ui.label("Digital spots (FT8, RTTY, ...) tune to");
                    egui::ComboBox::from_id_salt("digital_mode_combo")
                        .width(190.0)
                        .selected_text(if self.config.spot_digital_usb {
                            "USB (external modem)"
                        } else {
                            "DATA (K3 data modes)"
                        })
                        .show_ui(ui, |ui| {
                            changed |= ui
                                .selectable_value(
                                    &mut self.config.spot_digital_usb,
                                    true,
                                    "USB (external modem)",
                                )
                                .changed();
                            changed |= ui
                                .selectable_value(
                                    &mut self.config.spot_digital_usb,
                                    false,
                                    "DATA (K3 data modes)",
                                )
                                .on_hover_text(
                                    "On VFO A also sets the DATA sub-mode: DATA A for FT8 and \
                                     other sound-card modes, FSK D for RTTY, PSK D for PSK31",
                                )
                                .changed();
                        });
                });
                ui.horizontal(|ui| {
                    ui.label("Keep spots for");
                    if ui
                        .add(
                            egui::DragValue::new(&mut self.config.spots_max_age_min)
                                .range(1..=120)
                                .suffix(" min"),
                        )
                        .changed()
                    {
                        changed = true;
                        restart_pota = self.pota.is_running();
                    }
                    ui.label(
                        egui::RichText::new(format!("({} held)", self.spots.len()))
                            .small()
                            .dim(),
                    );
                    if ui.small_button("Clear spots").clicked() {
                        self.spots.clear();
                    }
                });
            });
        if !open {
            self.spot_settings_open = false;
        }
        if changed {
            self.config.save();
        }
        if restart_cluster {
            self.start_cluster();
        }
        if restart_pota {
            self.start_pota();
        }
    }

    /// Setup: link the Xiegu GPA100 over Bluetooth, and choose PTT over Bluetooth
    fn amp_setup(&mut self, ui: &mut egui::Ui) {
        ui.label(egui::RichText::new("Amplifier: Xiegu GPA100 (Bluetooth, optional)").strong());
        if ui
            .checkbox(&mut self.config.gpa_used, "Use with this rig")
            .on_hover_text("Each saved rig has its own: tick it for a QRP rig (the KX3) that drives the GPA100")
            .changed()
        {
            self.config.save();
        }
        if !self.config.gpa_used {
            ui.label(
                egui::RichText::new("Off: no AMP button, no drive limit, and no Bluetooth connection.").small().dim(),
            );
            return;
        }
        ui.label(
            egui::RichText::new(
                "With AMP on (next to Antennas), the amp follows VFO A's band. On the amp: \
                 Bluetooth on (BT) and its channel set to BLUETOOTH. It takes one Bluetooth \
                 connection at a time, so disconnect GPA100-Server or any other app from it first.",
            )
            .small()
            .dim(),
        );
        ui.add_space(4.0);

        let link = self.amp.link();
        let color = if self.amp.is_ready() {
            egui::Color32::from_rgb(60, 190, 110)
        } else if matches!(link, amp::AmpLink::Idle | amp::AmpLink::NoAdapter(_)) {
            egui::Color32::GRAY
        } else {
            egui::Color32::from_rgb(230, 170, 40)
        };
        status_line(ui, color, &self.amp.status_text());

        let scanning = link == amp::AmpLink::Scanning;
        let busy = matches!(
            link,
            amp::AmpLink::Connecting(_) | amp::AmpLink::Connected(_) | amp::AmpLink::Retrying(_)
        );
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!scanning && !busy, egui::Button::new("Scan"))
                .on_hover_text("Look for Bluetooth devices for about 6 seconds")
                .on_disabled_hover_text("Disconnect the amp before scanning")
                .clicked()
            {
                self.amp.scan();
            }
            if busy && ui.button("Disconnect").clicked() {
                self.amp.disconnect();
                self.config.amp_enabled = false;
                self.config.save();
            }
        });

        // Devices found by the last scan; a likely GPA100 (XG_GPA100) in bold, first
        let devices = self.amp.devices();
        for d in &devices {
            ui.horizontal(|ui| {
                let name = d.name.clone().unwrap_or_else(|| "(no name)".to_string());
                let mut text = egui::RichText::new(format!(
                    "{}  {}{}",
                    name,
                    d.address,
                    d.rssi.map(|r| format!("  {} dBm", r)).unwrap_or_default()
                ));
                if d.likely_amp {
                    text = text.strong();
                }
                ui.label(text);
                if ui.add_enabled(!scanning, egui::Button::new("Connect")).clicked() {
                    self.config.amp_address = Some(d.address.clone());
                    self.config.amp_enabled = true;
                    self.config.save();
                    self.amp.connect(&d.address);
                }
            });
        }

        if let Some(addr) = self.config.amp_address.clone() {
            ui.horizontal(|ui| {
                ui.label(format!("Linked amp: {}", addr));
                if ui
                    .small_button("Forget")
                    .on_hover_text("Disconnect, and stop reconnecting to this amp")
                    .clicked()
                {
                    self.amp.disconnect();
                    self.config.amp_address = None;
                    self.config.amp_enabled = false;
                    self.config.save();
                }
            });
        } else if devices.is_empty() {
            ui.label(
                egui::RichText::new("No amp linked: click Scan, then Connect next to XG_GPA100.")
                    .small()
                    .dim(),
            );
        }

        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label("Most drive while on:");
            let r = ui.add(egui::DragValue::new(&mut self.config.gpa_drive).range(0.5..=10.0).speed(0.1).suffix(" W"));
            if r.changed() {
                self.config.save();
            }
            r.on_hover_text(
                "While the AMP button is on, no power above this reaches the radio. A higher power \
                 is lowered to half of it (5 W: 2.5 W).",
            );
        });
        if ui
            .checkbox(&mut self.config.amp_ptt_ble, "PTT over Bluetooth (amp keys with TX)")
            .changed()
        {
            self.amp.set_report_ptt(self.config.amp_ptt_ble);
            self.config.save();
        }
        ui.label(
            egui::RichText::new(
                "Bluetooth PTT arrives a little after the radio keys, so the amp's relays can \
                 switch with RF present. For digital modes and anything timing critical, wire \
                 the amp's KEY jack to the radio's PTT output and leave this off.",
            )
            .small()
            .dim(),
        );

        ui.add_space(4.0);
        egui::CollapsingHeader::new("Amplifier activity log")
            .default_open(false)
            .show(ui, |ui| {
                if ui.small_button("Clear").clicked() {
                    self.amp.clear_log();
                }
                egui::ScrollArea::vertical()
                    .id_salt("amp_log_scroll")
                    .max_height(140.0)
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        for line in self.amp.log_lines() {
                            ui.label(egui::RichText::new(line).monospace().size(11.0));
                        }
                    });
            });
    }

    /// Setup's rows for a radio at another PC. Returns whether that was turned on or off.
    fn remote_setup(&mut self, ui: &mut egui::Ui) -> bool {
        ui.label("The radio is:");
        let mut on = self.config.remote_on;
        ui.horizontal(|ui| {
            ui.radio_value(&mut on, false, "at this PC");
            ui.radio_value(&mut on, true, "at another PC").on_hover_text(
                "On your home network, with this program running there and sharing turned on in \
                 its Setup. Save it as a rig to switch between the two.",
            );
        });
        ui.end_row();
        let changed = on != self.config.remote_on;
        if changed {
            self.cw_stop();
            self.stop_tune_if_active();
            self.config.set_remote(on);
            if on {
                self.base.stop();
            } else if self.config.share_enabled {
                self.start_sharing();
            }
            let _ = self.serial_tx.send(SerialCmd::Reconnect(self.config.cat_target()));
        }
        if !self.config.remote_on {
            return changed;
        }
        let mut reconnect = false;
        ui.label("Its address:");
        ui.horizontal(|ui| {
            let r = ui.add(
                egui::TextEdit::singleline(&mut self.config.remote_host).hint_text("192.168.1.20").desired_width(130.0),
            );
            r.clone().on_hover_text("As the Setup window there shows it, or that PC's name");
            reconnect |= r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.label("Port:");
            ui.add(egui::DragValue::new(&mut self.config.remote_port).range(1024..=65535));
        });
        ui.end_row();
        ui.label("Password:");
        let r = ui.add(
            egui::TextEdit::singleline(&mut self.config.remote_password).password(true).desired_width(130.0),
        );
        reconnect |= r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        ui.end_row();
        if reconnect {
            self.config.save();
            let _ = self.serial_tx.send(SerialCmd::Reconnect(self.config.cat_target()));
        }
        if self.out_devices.is_empty() {
            self.out_devices = audio::output_devices();
        }
        let was = (self.config.remote_speaker.clone(), self.config.remote_feed.clone());
        for (label, none, tip, feed) in [
            ("Speaker:", "Default output", "Where you hear the radio. Volume and Mute are at the bottom of the window.", false),
            (
                "Sound to WSJT-X:",
                "None",
                "A second copy at full level for a program on this PC, through a virtual audio cable: \
                 pick \"CABLE Input\" here, and \"CABLE Output\" as the program's sound input.",
                true,
            ),
        ] {
            ui.label(label);
            ui.horizontal(|ui| {
                let pick = if feed { &mut self.config.remote_feed } else { &mut self.config.remote_speaker };
                let shown = if pick.is_empty() { none.to_string() } else { pick.clone() };
                egui::ComboBox::from_id_salt(label)
                    .width(190.0)
                    .selected_text(fit_name(ui, &shown))
                    .show_ui(ui, |ui| {
                        ui.selectable_value(pick, String::new(), none);
                        for d in &self.out_devices {
                            ui.selectable_value(pick, d.clone(), d);
                        }
                    })
                    .response
                    .on_hover_text(tip);
                if !feed && ui.button("Rescan").clicked() {
                    self.out_devices = audio::output_devices();
                    self.iq_devices = iq::input_devices();
                }
            });
            ui.end_row();
        }
        if self.iq_devices.is_empty() {
            self.iq_devices = iq::input_devices();
        }
        let had = (self.config.remote_mic.clone(), self.config.remote_programs.clone());
        for (label, none, tip, programs) in [
            ("Microphone:", "Default input", "For SSB, AM and FM. It is open in those modes, so the bar beside PTT shows its level, but \
                 nothing is sent unless PTT is on.", false),
            (
                "Sound from WSJT-X:",
                "None",
                "What a program on this PC sends while it has PTT on. The same virtual cable does: \
                 pick \"CABLE Output\" here, and \"CABLE Input\" as the program's sound output.",
                true,
            ),
        ] {
            ui.label(label);
            let pick = if programs { &mut self.config.remote_programs } else { &mut self.config.remote_mic };
            let shown = if pick.is_empty() { none.to_string() } else { pick.clone() };
            egui::ComboBox::from_id_salt(label)
                .width(190.0)
                .selected_text(shown)
                .show_ui(ui, |ui| {
                    ui.selectable_value(pick, String::new(), none);
                    for d in &self.iq_devices {
                        ui.selectable_value(pick, d.clone(), d);
                    }
                })
                .response
                .on_hover_text(tip);
            ui.end_row();
        }
        if had != (self.config.remote_mic.clone(), self.config.remote_programs.clone()) {
            self.config.save();
        }
        if cfg!(windows) {
            ui.label("");
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("WSJT-X and VARA need a virtual cable:").small().dim());
                ui.hyperlink_to(egui::RichText::new("get VB-CABLE").small(), "https://vb-audio.com/Cable/");
            });
            ui.end_row();
        }
        ui.label("N3FJP:");
        ui.vertical(|ui| {
            if ui
                .checkbox(&mut self.config.remote_logger, "The one at the shack PC")
                .on_hover_text(
                    "It then answers at 127.0.0.1 on this PC, for this program's N3FJP link and for \
                     WSJT-X (UDP 2237), as if it ran here. Turn it off to use an N3FJP on this PC.",
                )
                .changed()
            {
                self.config.save();
            }
            let p = self.link.logger_problem();
            if !p.is_empty() && self.config.remote_logger {
                ui.label(egui::RichText::new(p).small().color(widgets::readable(egui::Color32::from_rgb(230, 170, 40))));
            }
        });
        ui.end_row();
        ui.label("Spectrum:");
        let was_spectrum = self.config.remote_spectrum;
        let name = |n: u32| match n {
            0 => "Off: sound and control only",
            1..=3 => "Slow: 2 a second",
            4..=99 => "Less: 8 a second",
            _ => "All the shack PC makes",
        };
        egui::ComboBox::from_id_salt("remote_spectrum_combo")
            .width(220.0)
            .selected_text(name(was_spectrum))
            .show_ui(ui, |ui| {
                for n in [100, 8, 2, 0] {
                    ui.selectable_value(&mut self.config.remote_spectrum, n, name(n));
                }
            })
            .response
            .on_hover_text(
                "On a slow or crowded network, fewer pictures leave more room for the sound. With Off, \
                 the deck shows in place of the panadapter. The sound is the same in every case.",
            );
        if was_spectrum != self.config.remote_spectrum {
            self.config.save();
        }
        ui.end_row();
        ui.label("Sound:");
        let was_rate = self.config.remote_sound_rate;
        let rate_name = |n: u32| match n {
            0 => "Full: as the sound cards run",
            16_000 => "16 kHz: about a third",
            _ => "8 kHz: about a sixth, up to 3.6 kHz",
        };
        egui::ComboBox::from_id_salt("remote_sound_rate_combo")
            .width(220.0)
            .selected_text(rate_name(was_rate))
            .show_ui(ui, |ui| {
                for n in [0, 16_000, 8_000] {
                    ui.selectable_value(&mut self.config.remote_sound_rate, n, rate_name(n));
                }
            })
            .response
            .on_hover_text(
                "Both ways. 16 kHz keeps everything up to 7 kHz: voice, CW and the digital modes sound \
                 the same. 8 kHz keeps up to 3.6 kHz: SSB and digital modes fit, but music and AM sound \
                 thin. Try your digital program before relying on 8 kHz.",
            );
        if was_rate != self.config.remote_sound_rate {
            self.config.save();
        }
        ui.end_row();
        ui.label("Sidetone:");
        if ui
            .checkbox(&mut self.config.remote_sidetone, "Made here, for CW and TUNE")
            .on_hover_text(
                "A tone at the radio's pitch and keyer speed, once the radio transmits. Turn it off if \
                 the radio's own sidetone comes with its sound.",
            )
            .changed()
        {
            self.config.save();
        }
        ui.end_row();
        if was != (self.config.remote_speaker.clone(), self.config.remote_feed.clone()) {
            self.config.save();
        }
        ui.label("");
        ui.vertical(|ui| {
            ui.set_max_width(280.0);
            let (text, color) = if self.link.is_connected() {
                let radio = self.link.info().map_or("", |i| i.radio.label());
                (format!("Connected: {}", radio), egui::Color32::from_rgb(60, 190, 110))
            } else {
                (self.rig_state.lock().unwrap().status_msg.clone(), egui::Color32::from_rgb(230, 170, 40))
            };
            status_line(ui, color, &text);
            ui.label(
                egui::RichText::new(
                    "WSJT-X and VARA here: rig Hamlib NET rigctl at 127.0.0.1, port and switch at the \
                     right; PTT by CAT.",
                )
                .small()
                .dim(),
            );
        });
        ui.end_row();
        changed
    }

    /// The remote's volume and mute, in the status row.
    fn sound_controls(&mut self, ui: &mut egui::Ui) {
        ui.separator();
        let r = ui.add(egui::Button::new(egui::RichText::new("Mute").small()).selected(self.config.remote_mute).small());
        let tip = if self.config.remote_on {
            "The radio's sound on this PC's speaker. WSJT-X still gets it while muted."
        } else {
            "The radio's sound on this PC (Setup: Sound to this PC)"
        };
        if r.on_hover_text(tip).clicked() {
            self.config.remote_mute = !self.config.remote_mute;
            self.config.save();
        }
        ui.scope(|ui| {
            ui.spacing_mut().slider_width = 110.0;
            let r = ui
                .add(egui::Slider::new(&mut self.config.remote_volume, 0.0..=1.0).show_value(false))
                .on_hover_text("Volume of the radio's sound on this PC");
            if r.drag_stopped() || r.lost_focus() {
                self.config.save();
            }
        });
        // (one thing at a time: the row is full)
        if let Some(p) = self.sound_problem().filter(|_| self.link.note().is_none()) {
            ui.label(egui::RichText::new(format!("⚠ {}", p)).small().color(widgets::readable(egui::Color32::from_rgb(230, 170, 40))));
        }
    }

    /// Why the remote has no sound, when it should have.
    fn sound_problem(&self) -> Option<String> {
        if !self.link.is_connected() {
            return None; // (the status says so already)
        }
        let base = self.link.info()?.sound_problem;
        let wanted = !self.config.remote_mute || !self.config.remote_feed.is_empty();
        if self.speaker_is_cable && !self.config.remote_mute {
            return Some(
                if self.config.remote_speaker.is_empty() {
                    "Windows' default speaker is the cable: pick your own Speaker in Setup"
                } else {
                    "Speaker is set to the cable: pick your own in Setup"
                }
                .to_string(),
            );
        }
        [base, self.speaker.problem(), self.feed.problem()]
            .into_iter()
            .find(|p| !p.is_empty())
            .or_else(|| (!self.link.hears()).then(|| "waiting for sound".to_string()))
            .filter(|_| wanted)
    }

    /// Setup: share this PC's radio with a remote.
    fn share_setup(&mut self, ui: &mut egui::Ui) {
        ui.label(egui::RichText::new("Remote: use this radio from another PC (optional)").strong());
        ui.label(
            egui::RichText::new(
                "For a laptop on your home network running this program, with \"at another PC\" \
                 chosen in its Setup. One at a time.",
            )
            .small()
            .dim(),
        );
        ui.add_space(4.0);
        let mut on = self.base.is_running();
        let mut restart = false;
        ui.horizontal(|ui| {
            ui.label("Password:");
            ui.add(egui::TextEdit::singleline(&mut self.config.share_password).password(true).desired_width(120.0))
                .on_hover_text("Any words you like; the same at both ends. It is kept in the settings file.");
            ui.label("Port:");
            ui.add(egui::DragValue::new(&mut self.config.share_port).range(1024..=65535));
            if on && ui.button("Apply").clicked() {
                restart = true;
            }
        });
        if ui.checkbox(&mut on, "Share this radio").changed() || restart {
            if on {
                self.start_sharing();
            } else {
                self.base.stop();
            }
            self.config.share_enabled = self.base.is_running();
            self.config.save();
        }
        ui.horizontal(|ui| {
            if ui
                .checkbox(&mut self.config.share_tx, "The remote may transmit")
                .on_hover_text("Off: it can tune and listen only")
                .changed()
            {
                self.config.save();
            }
            let r = ui
                .add_enabled(
                    self.config.share_tx,
                    egui::DragValue::new(&mut self.config.share_watchdog_ms).range(300..=1000).speed(10).suffix(" ms"),
                )
                .on_hover_text(
                    "Watchdog: when nothing is heard from the remote for this long while it transmits, \
                     the radio goes back to receive and stays there until it is keyed again. Longer \
                     for a poor Wi-Fi.",
                );
            if r.drag_stopped() || r.lost_focus() {
                self.config.save();
            }
        });
        ui.label(
            egui::RichText::new("The remote hears \"Sound from the radio\" and talks through \"Sound to the radio\", both under Radio and video, at left.")
                .small()
                .dim(),
        );
        if self.base.is_running() {
            let c = &self.config;
            let missing = match (c.cw_audio_in.is_empty(), c.share_tx && c.radio_sound_out.is_empty()) {
                (true, true) => "No sound is picked: the remote hears nothing, and sends only TUNE and CW",
                (true, false) => "No sound from the radio is picked: the remote hears nothing",
                (false, true) => "No sound to the radio is picked: the remote sends only TUNE and CW",
                (false, false) => "",
            };
            if !missing.is_empty() {
                ui.label(egui::RichText::new(format!("\u{26a0} {}", missing)).small().color(widgets::readable(egui::Color32::from_rgb(230, 150, 40))));
            }
        }
        let (status, ok) = self.base.status();
        let color = if ok { egui::Color32::from_rgb(60, 190, 110) } else { egui::Color32::from_rgb(230, 70, 70) };
        if self.base.is_running() {
            let at = remote::my_address().map_or(String::new(), |ip| format!("   |   this PC is {}", ip));
            status_line(ui, color, &format!("{}{}", status, at));
        } else if !status.is_empty() {
            status_line(ui, color, &status);
        }
    }

    /// The App Audio Interface is in use here (at the shack)
    fn app_audio_on(&self) -> bool {
        !self.config.remote_on && !self.config.app_sound_to.is_empty()
    }

    /// What is wrong with the App Audio Interface ("" = nothing)
    fn app_audio_problem(&self) -> String {
        match self.app_audio_unfinished() {
            p if p.is_empty() => {
                let job = |j: &Option<(String, remote::SoundJob)>| j.as_ref().map_or(String::new(), |j| j.1.problem());
                [self.radio_out.problem(), self.app_out.problem(), job(&self.app_radio_in), job(&self.app_in)]
                    .into_iter()
                    .find(|p| !p.is_empty())
                    .unwrap_or_default()
            }
            p => p,
        }
    }

    /// Which of its settings is missing or wrong ("" = none). Then it carries no sound, and an
    /// app's PTT goes straight to the radio, as without it: the app may well have its sound on
    /// the radio's interface itself.
    fn app_audio_unfinished(&self) -> String {
        let c = &self.config;
        if c.app_sound_to == c.radio_sound_out || c.app_sound_from == c.cw_audio_in {
            "the apps and the radio have the same sound device in Setup: apps get the cable".into()
        } else if c.cw_audio_in.is_empty() {
            "choose \"Sound from the radio\" in Setup".into()
        } else if c.radio_sound_out.is_empty() {
            "choose \"Sound to the radio\" in Setup".into()
        } else if c.app_sound_from.is_empty() {
            "choose \"Sound from apps\" in Setup".into()
        } else {
            String::new()
        }
    }

    /// Why the radio would not send a program's sound now ("" = it would). PTT goes with the
    /// radio's input: the line or rear input is for programs, the mic for its own PTT.
    fn app_tx_refused(&self) -> String {
        let source = self.rig_state.lock().unwrap().tx_sound;
        match (self.config.radio, source) {
            (Radio::K3 | Radio::KX3, _) if self.config.mic_line_in == Some(false) => {
                format!("the {} is in MIC, click it to LINE", self.config.radio.label())
            }
            (Radio::FT891, Some(0)) if !self.config.app_on_mic => "the FT-891 is in MIC, click it to REAR".into(),
            (Radio::FT710, Some(0)) => "the FT-710's MOD SOURCE is MIC, set it to AUTO".into(),
            (Radio::FT710, Some(2)) => "the FT-710's MOD SOURCE is REAR, set it to AUTO".into(),
            _ => String::new(),
        }
    }

    /// At the shack: carry the sound between the radio and the apps' cable
    fn app_audio_frame(&mut self) {
        if !self.app_audio_on() {
            self.programs.set(false, "");
            self.app_out.set(None);
            self.app_radio_in = None;
            self.app_in = None;
            return;
        }
        let c = &self.config;
        // (never a loop: the cable is not the radio)
        let loops = c.app_sound_to == c.radio_sound_out || c.app_sound_from == c.cw_audio_in;
        self.app_out.set((!loops).then_some(c.app_sound_to.as_str()));
        let reads = |was: &mut Option<(String, remote::SoundJob)>, device: &str, start: &dyn Fn(&str) -> remote::SoundJob| {
            if loops || device.is_empty() {
                *was = None;
            } else if was.as_ref().is_none_or(|(d, _)| d != device) {
                *was = None; // (closed before the next is opened)
                *was = Some((device.to_string(), start(device)));
            }
        };
        let player = &self.app_out.player;
        reads(&mut self.app_radio_in, &c.cw_audio_in, &|d| {
            let player = Arc::clone(player);
            player.lock().unwrap().least(programs::WAIT);
            remote::SoundJob::start(d, move |block, rate| player.lock().unwrap().push(block.iter().copied(), rate))
        });
        let p = &self.programs;
        reads(&mut self.app_in, &c.app_sound_from, &|d| {
            let p = p.clone();
            remote::SoundJob::start(d, move |block, rate| p.sound(block, rate))
        });
        let refuse = match self.app_audio_problem() {
            p if p.is_empty() => self.app_tx_refused(),
            p => p,
        };
        self.programs.set(self.app_audio_unfinished().is_empty(), &refuse);
    }

    /// At the shack: how the apps are connected, piece by piece
    fn app_audio_row(&mut self, ui: &mut egui::Ui) {
        let amber = egui::Color32::from_rgb(230, 170, 40);
        let green = egui::Color32::from_rgb(60, 190, 110);
        let small = |t: String| egui::RichText::new(t).small();
        let v = self.programs.view();
        ui.horizontal(|ui| {
            ui.label(small("Apps:".into()).strong())
                .on_hover_text("App Audio Interface (Setup): WSJT-X, VARA and the like, through the cable");
            let clients = self.rigctl.client_count();
            if !self.rigctl.is_running() {
                ui.label(small("Hamlib server is off (Setup)".into()).color(widgets::readable(amber)));
            } else if clients == 0 {
                ui.label(small(format!("no app on Hamlib :{}", self.config.hamlib_port)).color(widgets::readable(amber)));
            } else {
                ui.label(small(format!("{} on Hamlib", clients)).color(widgets::readable(green)));
            }
            ui.separator();
            ui.label(small("receive".into())).on_hover_text("The radio's sound going into the cable");
            let peak = self.app_out.player.lock().unwrap().peak;
            Self::level_bar(ui, peak, 70.0);
            ui.separator();
            ui.label(small("send".into())).on_hover_text(
                "What is heard at the cable's other end. In receive that is the radio's sound coming \
                 round: it shows that the cable works. While an app has PTT on it is the app's own \
                 sound, going to the radio.",
            );
            Self::level_bar(ui, v.level, 70.0);
            if v.keyed {
                ui.label(small("PTT on, sending".into()).color(widgets::readable(widgets::TX_COLOR)));
            } else {
                ui.label(small("PTT off".into()).dim());
            }
            // In receive what goes into the cable must come out of it
            if v.keyed || v.level > 0.001 || peak < 0.003 {
                self.app_silent = None;
            }
            let silent = !v.keyed && peak >= 0.003 && v.level <= 0.001;
            let dead = silent && self.app_silent.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(4);
            let elecraft = !self.config.radio.is_yaesu();
            let said = if dead {
                "sound goes into the cable but none comes out: restart Windows, or reinstall the cable".into()
            } else if !v.note.is_empty() {
                v.note
            } else if !v.refuse.is_empty() {
                match self.app_audio_unfinished() {
                    p if p.is_empty() => format!("apps cannot transmit: {}", v.refuse),
                    p => format!("apps have PTT, but Radio Head carries no sound for them: {}", p),
                }
            } else if elecraft && self.config.mic_line_in.is_none() {
                "MIC / LINE not known: click it to LINE for apps".into()
            } else {
                return;
            };
            ui.separator();
            ui.label(small(format!("\u{26a0} {}", said)).color(widgets::readable(amber)));
        });
    }

    /// Setup: the App Audio Interface
    fn app_audio_setup(&mut self, ui: &mut egui::Ui) {
        if self.out_devices.is_empty() {
            self.out_devices = audio::output_devices();
        }
        let was = (self.config.app_sound_to.clone(), self.config.app_sound_from.clone(), self.config.app_on_mic);
        ui.label(egui::RichText::new("App Audio Interface").strong());
        ui.label(egui::RichText::new("for WSJT-X, VARA, fldigi...").small().dim()).on_hover_text(
            "The apps stay on a virtual cable whatever rig is in use; Radio Head carries the sound \
             to and from the radio's own sound devices, above. With None the apps use those devices \
             themselves, as before.",
        );
        ui.end_row();
        ui.label("Sound to apps:");
        ui.horizontal(|ui| {
            let none = "None (apps use the radio's)";
            egui::ComboBox::from_id_salt("app_to_combo")
                .width(190.0)
                .selected_text(fit_name(ui, if was.0.is_empty() { none } else { &was.0 }))
                .show_ui(ui, |ui| {
                    let pick = &mut self.config.app_sound_to;
                    ui.selectable_value(pick, String::new(), none);
                    for d in self.out_devices.iter().filter(|d| **d != self.config.radio_sound_out) {
                        ui.selectable_value(pick, d.clone(), d);
                    }
                })
                .response
                .on_hover_text("The output that the apps hear: with VB-CABLE, CABLE Input");
            if ui.button("Rescan").clicked() {
                self.out_devices = audio::output_devices();
                self.iq_devices = iq::input_devices();
            }
        });
        ui.end_row();
        if self.config.app_sound_to != was.0 {
            // The other end goes with it
            if self.iq_devices.is_empty() {
                self.iq_devices = iq::input_devices();
            }
            if self.config.app_sound_to.is_empty() {
                self.config.app_sound_from.clear();
            } else if let Some(d) = programs::other_end(&self.config.app_sound_to, &self.iq_devices) {
                self.config.app_sound_from = d;
            }
        }
        if !self.config.app_sound_to.is_empty() {
            if self.iq_devices.is_empty() {
                self.iq_devices = iq::input_devices();
            }
            ui.label("Sound from apps:");
            let shown = if self.config.app_sound_from.is_empty() { "None" } else { &self.config.app_sound_from }.to_string();
            egui::ComboBox::from_id_salt("app_from_combo")
                .width(190.0)
                .selected_text(fit_name(ui, &shown))
                .show_ui(ui, |ui| {
                    let pick = &mut self.config.app_sound_from;
                    ui.selectable_value(pick, String::new(), "None");
                    for d in self.iq_devices.iter().filter(|d| **d != self.config.cw_audio_in) {
                        ui.selectable_value(pick, d.clone(), d);
                    }
                })
                .response
                .on_hover_text("The input at which the apps are heard: with VB-CABLE, CABLE Output. It goes to the radio only while an app has PTT on.");
            ui.end_row();
            // (it changes nothing on REAR)
            if self.config.radio == Radio::FT891 && self.rig_state.lock().unwrap().tx_sound == Some(0) {
                ui.label("");
                ui.checkbox(&mut self.config.app_on_mic, "FT-891: apps may transmit on MIC too").on_hover_text(
                    "For an interface on the mic jack. Off: apps may transmit only with the radio on REAR, where \
                     a SignaLink or DigiRig is on the RTTY/DATA jack.",
                );
                ui.end_row();
            }
        }
        ui.label("");
        ui.vertical(|ui| {
            if self.config.app_sound_to.is_empty() {
                ui.hyperlink_to(egui::RichText::new("get VB-CABLE").small(), "https://vb-audio.com/Cable/");
            } else {
                ui.label(
                    egui::RichText::new(format!(
                        "In every app: input {}, output {}, radio and PTT by Hamlib NET rigctl 127.0.0.1:{}",
                        self.config.app_sound_from, self.config.app_sound_to, self.config.hamlib_port
                    ))
                    .small()
                    .dim(),
                );
            }
        });
        ui.end_row();
        if was != (self.config.app_sound_to.clone(), self.config.app_sound_from.clone(), self.config.app_on_mic) {
            self.config.save();
        }
    }

    /// At the shack: play "Sound from the radio" on this PC's speaker, always: what the radio
    /// puts out while it transmits (its sidetone, MON) is its own business, and QSK needs it
    fn pc_speaker_frame(&mut self) {
        let c = &self.config;
        let on = !c.remote_on
            && !c.pc_speaker.is_empty()
            && !c.cw_audio_in.is_empty()
            // never back into the radio, nor into the apps' cable
            && c.pc_speaker != c.radio_sound_out
            && (c.app_sound_to.is_empty()
                || !audio::into_cable(
                    if c.pc_speaker == DEFAULT_SPEAKER { &self.default_out.0 } else { &c.pc_speaker },
                    &c.app_sound_to,
                    &c.app_sound_from,
                ));
        if !on {
            self.pc_out.set(None);
            self.pc_in = None;
            return;
        }
        let speaker = if c.pc_speaker == DEFAULT_SPEAKER { String::new() } else { c.pc_speaker.clone() };
        self.pc_out.set(Some(&speaker));
        let input = c.cw_audio_in.clone();
        if self.pc_in.as_ref().is_none_or(|(d, _)| *d != input) {
            let player = Arc::clone(&self.pc_out.player);
            let job = remote::SoundJob::start(&input, move |block, rate| {
                player.lock().unwrap().push(block.iter().copied(), rate);
            });
            self.pc_in = Some((input, job));
        }
        let volume = if self.config.remote_mute { 0.0 } else { self.config.remote_volume };
        self.pc_out.player.lock().unwrap().volume = volume;
    }

    /// Setup: where the radio's sound is played on this PC
    fn pc_speaker_pick(&mut self, ui: &mut egui::Ui) {
        if self.out_devices.is_empty() {
            self.out_devices = audio::output_devices();
        }
        let none = "None (not played here)";
        let was = self.config.pc_speaker.clone();
        let shown = match was.as_str() {
            "" => none,
            DEFAULT_SPEAKER => "This PC's default output",
            d => d,
        }
        .to_string();
        egui::ComboBox::from_id_salt("pc_speaker_combo")
            .width(190.0)
            .selected_text(fit_name(ui, &shown))
            .show_ui(ui, |ui| {
                let pick = &mut self.config.pc_speaker;
                ui.selectable_value(pick, String::new(), none);
                ui.selectable_value(pick, DEFAULT_SPEAKER.to_string(), "This PC's default output");
                for d in self.out_devices.iter().filter(|d| **d != self.config.radio_sound_out) {
                    ui.selectable_value(pick, d.clone(), d);
                }
            })
            .response
            .on_hover_text(
                "Plays \"Sound from the radio\" on this PC's speaker or headphones, in transmit too: \
                 the radio's sidetone and MON come through as it puts them out. Volume and Mute: in the bottom bar. Never the output that feeds the radio.",
            );
        if was != self.config.pc_speaker {
            self.config.save();
        }
        let p = self.pc_out.problem();
        if !p.is_empty() && !self.config.pc_speaker.is_empty() {
            ui.label(egui::RichText::new(format!("\u{26a0} {}", p)).small().color(widgets::readable(egui::Color32::from_rgb(230, 150, 40))));
        }
    }

    /// The sound output that feeds the radio (the remote's voice, its programs)
    fn radio_out_pick(&mut self, ui: &mut egui::Ui) {
        if self.out_devices.is_empty() {
            self.out_devices = audio::output_devices();
        }
        ui.horizontal(|ui| {
            let none = "None (TUNE and CW only)";
            let was = self.config.radio_sound_out.clone();
            egui::ComboBox::from_id_salt("radio_out_combo")
                .width(190.0)
                .selected_text(fit_name(ui, if was.is_empty() { none } else { &was }))
                .show_ui(ui, |ui| {
                    let pick = &mut self.config.radio_sound_out;
                    ui.selectable_value(pick, String::new(), none);
                    for d in &self.out_devices {
                        ui.selectable_value(pick, d.clone(), d);
                    }
                })
                .response
                .on_hover_text(
                    "The sound output that feeds the radio, for the remote's voice and WSJT-X. FT-710: \
                     its USB cable brings one, usually \"USB Audio CODEC\". Use the same one as \
                     WSJT-X does on this PC. Its level is set in Windows' sound settings.",
                );
            if was != self.config.radio_sound_out {
                self.config.save();
            }
        });
    }

    /// Setup window: radio serial port, video source and the optional Hamlib server.
    fn show_setup_window(&mut self, ctx: &egui::Context) {
        if !self.setup_open {
            return;
        }
        let mut open = true;
        let mut p3_changed = false;
        let mut radio_changed = false;
        let mut use_rig = None;
        // Drag it by its title or any empty part, also partly off the window, to see what is
        // under it. The title always stays in reach.
        let screen = ctx.screen_rect();
        let bounds = egui::Rect::from_min_max(
            screen.min - egui::vec2(700.0, 0.0),
            screen.max + egui::vec2(700.0, (screen.height() - 40.0).max(0.0)),
        );
        egui::Window::new("Setup")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            // Scrolls when taller than the screen (small laptop screens)
            .vscroll(true)
            .max_height((screen.height() - 60.0).max(200.0))
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(screen.center())
            .constrain_to(bounds)
            .show(ctx, |ui| {
                use_rig = self.show_rig_row(ui);
                ui.separator();
                // Two columns: radio / panadapter on the left, the network links on the right,
                // so the window is wide and short rather than taller than most screens.
                ui.horizontal_top(|ui| {
                    ui.vertical(|ui| {
                        // ---- Radio / video ----
                        ui.label(egui::RichText::new("Radio and video").strong());
                        egui::Grid::new("setup_radio_grid")
                            .num_columns(2)
                            .max_col_width(SETUP_COL_W)
                            .spacing([10.0, 6.0])
                            .show(ui, |ui| {
                                p3_changed |= self.remote_setup(ui);
                                if self.config.remote_on {
                                    return;
                                }
                                ui.label("Radio:");
                                let before = self.config.radio;
                                let mut radio = before;
                                egui::ComboBox::from_id_salt("radio_combo")
                                    .width(90.0)
                                    .selected_text(self.config.radio.label())
                                    .show_ui(ui, |ui| {
                                        for r in [Radio::K3, Radio::KX3, Radio::FT710, Radio::FT891] {
                                            ui.selectable_value(&mut radio, r, r.label());
                                        }
                                    })
                                    .response
                                    .on_hover_text(
                                        "KX3: its own switch codes, power from PO (0-15 W meter), \
                                         dual watch in place of SUB, MIC/LINE through its MIC BIAS and \
                                         mic PTT settings, and no SPKRS button.",
                                    );
                                if radio != before {
                                    if self.config.set_radio(radio) {
                                        p3_changed = true;
                                        let _ = self
                                            .serial_tx
                                            .send(SerialCmd::Reconnect(self.config.cat_target()));
                                    }
                                    radio_changed = true;
                                }
                                ui.end_row();

                                let yaesu = self.config.radio.is_yaesu();
                                if !yaesu {
                                ui.label("Also has:");
                                ui.horizontal(|ui| {
                                    let vhf = ui
                                        .checkbox(&mut self.config.has_2m, "2 m")
                                        .on_hover_text(
                                            "A KX3-2M or K144XV module, or a 2 m transverter set up \
                                             in the radio. Adds 2 M to the band buttons and lets \
                                             WSJT-X, N3FJP and typed frequencies go there.",
                                        )
                                        .changed();
                                    if vhf {
                                        self.rig_state.lock().unwrap().has_2m = self.config.has_2m;
                                        self.config.save();
                                    }
                                });
                                ui.end_row();
                                }

                                ui.label("Video source:");
                                egui::ComboBox::from_id_salt("vid_combo")
                                    .width(70.0)
                                    .selected_text(format!("{}", self.config.video_source))
                                    .show_ui(ui, |ui| {
                                        for &cam in &self.available_cameras {
                                            ui.selectable_value(
                                                &mut self.config.video_source,
                                                cam,
                                                format!("{}", cam),
                                            );
                                        }
                                    });
                                ui.end_row();

                                if self.config.pan_shown() {
                                    ui.label("Band edges:");
                                    ui.checkbox(&mut self.config.band_edges, "Show in the panadapter").on_hover_text(
                                        "Red: the end of the band. Orange, dashed: where phone begins. Pale yellow: on 60 m, \
                                         where transmitting is not allowed. US limits, for an Extra class license.",
                                    );
                                    ui.end_row();
                                }

                                ui.label("Panadapter:");
                                // 0 = P3 video, 1 = I/Q sound card, 2 = RTL-SDR on the IF output, 3 = none,
                                // 4 = the FT-710's scope
                                let before = if self.config.p3_present {
                                    0
                                } else if self.config.iq_pan {
                                    match self.config.iq_source {
                                        IqSource::Sound => 1,
                                        IqSource::Rtl => 2,
                                        IqSource::Scope => 4,
                                    }
                                } else {
                                    3
                                };
                                let names = [
                                    "P3 (video)",
                                    "I/Q (sound card)",
                                    if yaesu { "RTL-SDR (IF tap)" } else { "RTL-SDR (K3 IF out)" },
                                    "None",
                                    "FT-710 scope (USB)",
                                ];
                                let offered: &[usize] = match self.config.radio {
                                    Radio::K3 | Radio::KX3 => &[0, 1, 2, 3],
                                    Radio::FT710 => &[4, 2, 3],
                                    Radio::FT891 => &[2, 3],
                                };
                                let mut pick = before;
                                egui::ComboBox::from_id_salt("p3_combo")
                                    .width(150.0)
                                    .selected_text(names[before])
                                    .show_ui(ui, |ui| {
                                        for &i in offered {
                                            ui.selectable_value(&mut pick, i, names[i]);
                                        }
                                    });
                                if pick != before {
                                    self.config.p3_present = pick == 0;
                                    self.config.iq_pan = matches!(pick, 1 | 2 | 4);
                                    if self.config.iq_pan {
                                        self.config.iq_source = match pick {
                                            2 => IqSource::Rtl,
                                            4 => IqSource::Scope,
                                            _ => IqSource::Sound,
                                        };
                                    }
                                    if pick == 1 && self.iq_devices.is_empty() {
                                        self.iq_devices = iq::input_devices();
                                    }
                                    p3_changed = true;
                                }
                                ui.end_row();

                                let rtl = self.config.iq_source == IqSource::Rtl;
                                let scope = self.config.iq_source == IqSource::Scope;
                                if self.config.iq_pan && !self.config.p3_present && rtl {
                                    ui.label("rtl_tcp:");
                                    ui.add(egui::TextEdit::singleline(&mut self.config.rtl_addr).desired_width(150.0))
                                        .on_hover_text(if cfg!(windows) {
                                            "Where rtl_tcp is running (host:port). Start it with the \
                                             dongle plugged in, e.g. rtl_tcp -a 127.0.0.1. The dongle needs \
                                             the WinUSB driver (install it once with Zadig)."
                                        } else {
                                            "Where rtl_tcp is running (host:port). Start it with the \
                                             dongle plugged in, e.g. rtl_tcp -a 127.0.0.1. Install the \
                                             rtl-sdr package; it brings rtl_tcp and the udev rules, and \
                                             blacklists the DVB-T driver."
                                        });
                                    ui.end_row();

                                    ui.label("Start rtl_tcp:");
                                    ui.vertical(|ui| {
                                        ui.checkbox(&mut self.config.rtl_autostart, "Automatically, when it is not running")
                                            .on_hover_text(
                                                "Starts rtl_tcp (with no window) if nothing answers at the \
                                                 address above, and closes it again when the panadapter \
                                                 stops. Only for an address on this PC.",
                                            );
                                        if self.config.rtl_autostart {
                                            ui.horizontal(|ui| {
                                                ui.add(
                                                    egui::TextEdit::singleline(&mut self.config.rtl_tcp_path)
                                                        .hint_text(if cfg!(windows) {
                                                            "rtl-sdr\\rtl_tcp.exe beside the program"
                                                        } else {
                                                            "rtl_tcp on the PATH, or beside the program"
                                                        })
                                                        .desired_width(230.0),
                                                )
                                                .on_hover_text(if cfg!(windows) {
                                                    "Full path to rtl_tcp.exe, or leave empty to look in an \
                                                     rtl-sdr folder beside the program, then beside the \
                                                     program. Keep its DLLs (rtlsdr.dll, libusb-1.0.dll, ...) \
                                                     in the same folder."
                                                } else {
                                                    "Full path to rtl_tcp, or leave empty to look in an \
                                                     rtl-sdr folder beside the program, beside the program, \
                                                     then on the PATH (the rtl-sdr package)."
                                                });
                                            });
                                            let found = iq::rtl::find_rtl_tcp(&self.config.rtl_tcp_path);
                                            match found {
                                                Some(p) => ui.label(
                                                    egui::RichText::new(format!("Found: {}", p.display())).small().dim(),
                                                ),
                                                None => ui.colored_label(
                                                    widgets::readable(egui::Color32::from_rgb(230, 150, 40)),
                                                    egui::RichText::new(format!(
                                                        "{} not found. Looked for:\n{}",
                                                        crate::platform::RTL_TCP_NAME,
                                                        iq::rtl::rtl_tcp_candidates(&self.config.rtl_tcp_path)
                                                            .iter()
                                                            .map(|p| format!("  {}", p.display()))
                                                            .collect::<Vec<_>>()
                                                            .join("\n")
                                                    ))
                                                    .small(),
                                                ),
                                            };
                                        }
                                    });
                                    ui.end_row();

                                    ui.label("IF frequency:");
                                    ui.horizontal(|ui| {
                                        ui.add(
                                            egui::DragValue::new(&mut self.config.rtl_if_hz)
                                                .range(1_000_000..=500_000_000)
                                                .speed(10.0)
                                                .suffix(" Hz"),
                                        )
                                        .on_hover_text(
                                            "The radio's IF centre: 8,215,000 Hz for the K3's IF OUT, \
                                             69,450,000 Hz for a tap on the FT-891's first IF. \
                                             Small errors (the dongle's crystal) are taken up by the \
                                             per-mode offset below.",
                                        );
                                        let (name, mhz, hz) = if self.config.radio == Radio::FT891 {
                                            ("FT-891", "69.450 MHz", config::FT891_IF_HZ)
                                        } else {
                                            ("K3", "8.215 MHz", config::K3_IF_HZ)
                                        };
                                        if ui.small_button(name).on_hover_text(mhz).clicked() {
                                            self.config.rtl_if_hz = hz;
                                        }
                                        if ui
                                            .button("Calibrate on carrier")
                                            .on_hover_text(
                                                "Select a narrow CW filter first, 400 Hz or so: a radio may put its IF elsewhere for a wide one. \
                                                 (Not 250 Hz: a K3 may treat that one differently on WWV.)\n\n\
                                                 Tune VFO A exactly to a steady carrier (WWV, a beacon), \
                                                 ideally in CW, then click: the IF frequency is corrected \
                                                 so the carrier sits on the centre line. This takes up \
                                                 the radio's and the dongle's frequency errors for every mode \
                                                 at once, and puts the per-mode offsets back to their \
                                                 defaults.",
                                            )
                                            .clicked()
                                        {
                                            self.iq_note = self.calibrate_rtl_if();
                                        }
                                    });
                                    ui.end_row();

                                    ui.label("");
                                    ui.label(
                                        egui::RichText::new("Calibrate on WWV in CW, with a narrow filter: 400 Hz, not 250.")
                                            .small()
                                            .color(widgets::dim()),
                                    );
                                    ui.end_row();

                                    ui.label("Dongle:");
                                    ui.horizontal(|ui| {
                                        let names = ["Tuner (V4)", "Direct I", "Direct Q (V3)"];
                                        egui::ComboBox::from_id_salt("rtl_direct_combo")
                                            .width(110.0)
                                            .selected_text(names[self.config.rtl_direct.min(2) as usize])
                                            .show_ui(ui, |ui| {
                                                for (i, n) in names.iter().enumerate() {
                                                    ui.selectable_value(&mut self.config.rtl_direct, i as u8, *n);
                                                }
                                            })
                                            .response
                                            .on_hover_text(
                                                "Direct sampling. An RTL-SDR Blog V3 reaches HF through \
                                                 direct sampling on the Q branch; a V4 tunes HF with its \
                                                 own tuner (no direct sampling). Above 28 MHz, as for \
                                                 the FT-891's IF, every dongle uses its tuner.",
                                            );
                                        ui.checkbox(&mut self.config.rtl_agc, "RTL AGC")
                                            .on_hover_text("The RTL2832's own AGC (helps with direct sampling)");
                                    });
                                    ui.end_row();

                                    ui.label("");
                                    ui.label(
                                        egui::RichText::new(
                                            "⚠ Keep the dongle's bias tee off: it would put DC on the \
                                             radio's IF output. This app always turns it off.",
                                        )
                                        .small()
                                        .color(widgets::readable(egui::Color32::from_rgb(230, 150, 40))),
                                    );
                                    ui.end_row();
                                }
                                if self.config.iq_pan && !self.config.p3_present && !rtl && !scope {
                                    if self.iq_devices.is_empty() {
                                        self.iq_devices = iq::input_devices();
                                    }
                                    ui.label("I/Q input:");
                                    ui.horizontal(|ui| {
                                        let shown = if self.config.iq_device.is_empty() {
                                            "Default input".to_string()
                                        } else {
                                            self.config.iq_device.clone()
                                        };
                                        egui::ComboBox::from_id_salt("iq_dev_combo")
                                            .width(190.0)
                                            .selected_text(fit_name(ui, &shown))
                                            .show_ui(ui, |ui| {
                                                ui.selectable_value(
                                                    &mut self.config.iq_device,
                                                    String::new(),
                                                    "Default input",
                                                );
                                                for d in &self.iq_devices {
                                                    ui.selectable_value(&mut self.config.iq_device, d.clone(), d);
                                                }
                                            })
                                            .response
                                            .on_hover_text(
                                                "A stereo line input: left = I, right = Q. \
                                                 Mic inputs are usually mono and will not work.",
                                            );
                                        if ui.button("Rescan").clicked() {
                                            self.iq_devices = iq::input_devices();
                                        }
                                    });
                                    ui.end_row();

                                    ui.label("Sample rate:");
                                    egui::ComboBox::from_id_salt("iq_rate_combo")
                                        .width(150.0)
                                        .selected_text(if self.config.iq_rate == 0 {
                                            "Device default".to_string()
                                        } else {
                                            format!("{} Hz", self.config.iq_rate)
                                        })
                                        .show_ui(ui, |ui| {
                                            ui.selectable_value(&mut self.config.iq_rate, 0, "Device default");
                                            for r in [48_000u32, 96_000, 192_000] {
                                                ui.selectable_value(&mut self.config.iq_rate, r, format!("{} Hz", r));
                                            }
                                        })
                                        .response
                                        .on_hover_text(
                                            "The display is as wide as the sample rate: 48 kHz shows \
                                             about 48 kHz. Windows usually needs the input's format \
                                             (Sound settings > Recording > Properties > Advanced) to \
                                             match.",
                                        );
                                    ui.end_row();
                                }
                                if self.config.iq_pan && !self.config.p3_present && !scope {
                                    ui.label("I/Q trims:");
                                    ui.vertical(|ui| {
                                        ui.checkbox(self.config.iq_swap_mut(), "Swap I and Q")
                                            .on_hover_text("Use if signals move the wrong way when you tune.");
                                        ui.horizontal(|ui| {
                                            let mode = self.config.mode.clone();
                                            ui.label(format!("Offset ({})", self.config.radio.mode_label(&mode)));
                                            // (without what the wide filter adds, which is set below)
                                            let wide = if rtl { self.config.rtl_wide_now } else { 0 };
                                            let mut off = self.config.iq_offset() - wide;
                                            if ui
                                                .add(
                                                    egui::DragValue::new(&mut off)
                                                        .range(-20_000..=20_000)
                                                        .suffix(" Hz"),
                                                )
                                                .on_hover_text(
                                                    "Where the I/Q centre sits relative to VFO A, kept \
                                                     for each mode (the radio may shift its oscillator by \
                                                     the CW pitch). Adjust until a signal you are tuned \
                                                     to sits on the centre line.",
                                                )
                                                .changed()
                                            {
                                                self.config.set_iq_offset(&mode, off + wide);
                                                self.config.save();
                                            }
                                            if ui
                                                .button("Centre on carrier")
                                                .on_hover_text(
                                                    "Tune VFO A exactly to a steady carrier (WWV, a \
                                                     beacon, a signal generator), then click: the offset \
                                                     for this mode is set so the carrier sits on the \
                                                     centre line.",
                                                )
                                                .clicked()
                                            {
                                                self.iq_note = match self.iq.spectrum() {
                                                    None => "No I/Q signal yet.".into(),
                                                    Some(sp) => {
                                                        let floor = sp.median_db();
                                                        match sp.strongest(-3_000.0, 3_000.0, 40.0) {
                                                            Some((f, db)) if db > floor + 15.0 => {
                                                                let off = -(f.round() as i32);
                                                                self.config.set_iq_offset(&mode, off);
                                                                self.config.save();
                                                                format!(
                                                                    "{}: carrier {:+.0} Hz from the I/Q centre, \
                                                                     {:.0} dB over the noise; offset set to {:+} Hz.",
                                                                    mode, f, db - floor, off
                                                                )
                                                            }
                                                            _ => "No clear carrier within 3 kHz of VFO A.".into(),
                                                        }
                                                    }
                                                };
                                            }
                                        });
                                        if !self.iq_note.is_empty() {
                                            ui.label(egui::RichText::new(&self.iq_note).small());
                                        }
                                        if rtl {
                                            self.wide_filter_setup(ui);
                                            return;
                                        }
                                        ui.horizontal(|ui| {
                                            ui.label("Gain");
                                            ui.add(
                                                egui::DragValue::new(&mut self.config.iq_gain)
                                                    .range(0.5..=2.0)
                                                    .speed(0.001)
                                                    .fixed_decimals(3),
                                            );
                                            ui.label("Phase");
                                            ui.add(
                                                egui::DragValue::new(&mut self.config.iq_phase_deg)
                                                    .range(-20.0..=20.0)
                                                    .speed(0.02)
                                                    .fixed_decimals(2)
                                                    .suffix("°"),
                                            );
                                        })
                                        .response
                                        .on_hover_text(
                                            "Image balance: with a strong signal on screen, adjust \
                                             Gain then Phase until its mirror image on the other side \
                                             of the centre is as weak as you can get it.",
                                        );
                                    });
                                    ui.end_row();

                                }
                                if self.config.iq_pan && !self.config.p3_present && !rtl && !scope {
                                    ui.label("Input check:");
                                    match self.iq.levels() {
                                        None => {
                                            ui.label(egui::RichText::new("no audio yet").small().dim());
                                        }
                                        Some(lv) => {
                                            ui.vertical(|ui| {
                                                // Narrow: a long line here would widen the window
                                                ui.set_max_width(240.0);
                                                ui.label(
                                                    egui::RichText::new(format!(
                                                        "Left (I)    {:.0} dBFS\nRight (Q)   {:.0} dBFS\nCorrelation {:+.2}",
                                                        lv.i_db, lv.q_db, lv.corr
                                                    ))
                                                    .small()
                                                    .monospace(),
                                                )
                                                .on_hover_text(
                                                    "Real I/Q: both channels at about the same level, \
                                                     correlation near 0. Near +1 or -1 means both \
                                                     channels carry the same signal (a mono input or \
                                                     cable), and no trim can remove the mirror images.",
                                                );
                                                match lv.problem() {
                                                    Some(pr) => ui.add(
                                                        egui::Label::new(
                                                            egui::RichText::new(format!("⚠ {}", pr))
                                                                .color(widgets::readable(egui::Color32::from_rgb(230, 150, 40))),
                                                        )
                                                        .wrap(),
                                                    ),
                                                    None => ui.colored_label(
                                                        widgets::readable(egui::Color32::from_rgb(50, 205, 50)),
                                                        "Looks like I/Q",
                                                    ),
                                                };
                                            });
                                        }
                                    }
                                    ui.end_row();
                                }

                                if !yaesu {
                                ui.label("Radio connection:");
                                ui.horizontal(|ui| {
                                    ui.radio_value(&mut self.config.cat_link, CatLink::Hamlib, "Hamlib")
                                        .on_hover_text(
                                            "Through a Hamlib rigctld server that has the radio \
                                             (rig model Elecraft K3 or KX3)",
                                        );
                                    ui.radio_value(&mut self.config.cat_link, CatLink::ComPort, "Comm Port")
                                        .on_hover_text("This app opens the radio's COM port itself");
                                });
                                ui.end_row();
                                }

                                if self.config.cat_link == CatLink::Hamlib && !yaesu {
                                    ui.label("rigctld host:");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.config.rigctld_host)
                                            .desired_width(120.0),
                                    );
                                    ui.end_row();

                                    ui.label("rigctld port:");
                                    ui.horizontal_wrapped(|ui| {
                                        ui.add(
                                            egui::DragValue::new(&mut self.config.rigctld_port)
                                                .range(1024..=65535),
                                        );
                                        // This app's own Hamlib server on the same port would be
                                        // talking to itself
                                        let host = self.config.rigctld_host.trim();
                                        let local = host == "127.0.0.1"
                                            || host.eq_ignore_ascii_case("localhost");
                                        if local
                                            && self.config.hamlib_enabled
                                            && self.config.rigctld_port == self.config.hamlib_port
                                        {
                                            ui.colored_label(
                                                widgets::readable(egui::Color32::from_rgb(255, 165, 0)),
                                                "Same port as this app's own Hamlib server",
                                            );
                                        }
                                    });
                                    ui.end_row();
                                } else {
                                ui.label("Radio COM port:");
                                ui.horizontal(|ui| {
                                    egui::ComboBox::from_id_salt("port_combo")
                                        .width(90.0)
                                        .selected_text(&self.config.comm_port)
                                        .show_ui(ui, |ui| {
                                            for port in &self.available_ports {
                                                ui.selectable_value(
                                                    &mut self.config.comm_port,
                                                    port.clone(),
                                                    port,
                                                );
                                            }
                                        });
                                    if ui.button("Rescan").clicked() {
                                        self.available_ports = serialport::available_ports()
                                            .unwrap_or_default()
                                            .into_iter()
                                            .map(|p| p.port_name)
                                            .collect();
                                    }
                                });
                                ui.end_row();

                                ui.label("Baud rate:");
                                egui::ComboBox::from_id_salt("baud_combo")
                                    .width(90.0)
                                    .selected_text(format!("{}", self.config.comm_rate))
                                    .show_ui(ui, |ui| {
                                        for &rate in &[4800, 9600, 19200, 38400, 57600, 115200] {
                                            ui.selectable_value(
                                                &mut self.config.comm_rate,
                                                rate,
                                                format!("{}", rate),
                                            );
                                        }
                                    });
                                ui.end_row();
                                }
                                self.cw_decode_setup(ui);
                            });
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                        if ui.button("Apply & Save").clicked() {
                            self.config.save();
                            if self.config.iq_active() {
                                // New input or rate: restart the capture
                                self.start_iq();
                            }
                            let _ = self.video_source_tx.send(self.config.video_source);
                            let _ = self
                                .serial_tx
                                .send(SerialCmd::Reconnect(self.config.cat_target()));
                        }
                        if ui
                            .button("Gather windows")
                            .on_hover_text(
                                "Brings this window and those of the antenna switch, amplifier and tuners to the top left of the \
                                 main screen: for when one is lost on a screen no longer there.",
                            )
                            .clicked()
                        {
                            self.gather_windows(ctx);
                        }
                        });

                        // N3FJP under Radio and video; narrow, so its text (and the
                        // separator) cannot widen the window
                        ui.add_space(8.0);
                        ui.scope(|ui| {
                            ui.set_max_width(380.0);
                            ui.separator();
                            ui.add_space(4.0);
                            // ---- N3FJP logger link (N3FJP TCP API) ----
                            ui.label(egui::RichText::new("N3FJP logger link (optional)").strong());
                            ui.label(
                                egui::RichText::new(
                                    "Sends the radio's frequency and mode to N3FJP, and tunes VFO A when you \
                                     click a spot in N3FJP. In N3FJP, check \"TCP API Enabled\" and leave \
                                     its rig interface set to None.",
                                )
                                .small()
                                .dim(),
                            );
                            ui.add_space(4.0);

                            let mut link_on = self.n3fjp.is_running();
                            if ui.checkbox(&mut link_on, "Enable N3FJP link").changed() {
                                self.config.n3fjp_enabled = link_on;
                                if link_on {
                                    self.start_n3fjp();
                                } else {
                                    self.shutdown_n3fjp();
                                }
                                self.config.save();
                            }
                            if ui
                                .checkbox(&mut self.config.log_line_shown, "Show log line")
                                .on_hover_text(
                                    "N3FJP's entry boxes (call, RST, exchange, name, state, county, \
                                     country, mode, power, comments) under the panadapter / meters, with the \
                                     call's bearing, distance and continent. Tab / Shift+Tab move \
                                     between boxes, Enter logs, Esc clears.",
                                )
                                .changed()
                            {
                                self.config.save();
                            }
                            if ui
                                .add_enabled(self.config.log_line_shown, egui::Checkbox::new(&mut self.config.log_power_auto, "Fill in POWER from the radio or amplifier"))
                                .on_hover_text(
                                    "The radio's power setting, or with a KPA500 or KPA1500 in OPER the most it gave in \
                                     the last transmission. A power you type stays for that contact. Turn it \
                                     off for a contest in which the power is part of the exchange.",
                                )
                                .changed()
                            {
                                self.config.save();
                            }
                            ui.horizontal(|ui| {
                                ui.label("Host:");
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.config.n3fjp_host)
                                        .desired_width(110.0),
                                );
                                ui.label("Port:");
                                ui.add(egui::DragValue::new(&mut self.config.n3fjp_port).range(1..=65535));
                            });
                            if self.n3fjp.is_running()
                                && ui.button("Apply host / port (reconnects)").clicked()
                            {
                                self.start_n3fjp();
                                self.config.save();
                            }

                            ui.add_space(4.0);
                            let n3_color = if self.n3fjp.is_connected() {
                                egui::Color32::from_rgb(60, 190, 110)
                            } else if self.n3fjp.is_running() {
                                egui::Color32::from_rgb(230, 170, 40)
                            } else {
                                egui::Color32::GRAY
                            };
                            status_line(ui, n3_color, &self.n3fjp.status());

                            // DX spots: N3FJP is one of several feeds, set up in their own window
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                if ui.button("DX spot feeds & filters…").clicked() {
                                    self.spot_settings_open = true;
                                }
                                ui.label(
                                    egui::RichText::new(format!("{} spot(s) held", self.spots.len()))
                                        .small()
                                        .dim(),
                                );
                            });

                            ui.add_space(4.0);
                            egui::CollapsingHeader::new("N3FJP activity log")
                                .default_open(false)
                                .show(ui, |ui| {
                                    if ui.small_button("Clear").clicked() {
                                        self.n3fjp.clear_log();
                                    }
                                    egui::ScrollArea::vertical()
                                        .id_salt("n3fjp_log_scroll")
                                        .max_height(140.0)
                                        .stick_to_bottom(true)
                                        .show(ui, |ui| {
                                            for line in self.n3fjp.log_lines() {
                                                ui.label(egui::RichText::new(line).monospace().size(11.0));
                                            }
                                        });
                                });
                        });
                    });
                    // A divider only as tall as the columns (ui.separator() here would
                    // stretch the window to the full height available)
                    ui.add_space(8.0);
                    let divider_x = ui.cursor().left();
                    ui.add_space(8.0);
                    let right = ui.vertical(|ui| {
                        ui.set_max_width(400.0);
                        if !self.config.remote_on {
                            self.share_setup(ui);
                            ui.add_space(8.0);
                            ui.separator();
                            ui.add_space(4.0);
                        }
                        // ---- Hamlib-compatible network server ----
                        ui.label(egui::RichText::new("Hamlib network server (optional)").strong());
                        ui.label(
                            egui::RichText::new(
                                "Lets WSJT-X, N3FJP and other programs share the radio over TCP. \
                                 This app keeps the only serial connection to the radio.",
                            )
                            .small()
                            .dim(),
                        );
                        ui.add_space(4.0);

                        let mut enabled = self.rigctl.is_running();
                        if ui
                            .checkbox(&mut enabled, "Enable Hamlib (rigctld-compatible) server")
                            .changed()
                        {
                            self.config.hamlib_enabled = enabled;
                            if enabled {
                                self.start_rigctl();
                            } else {
                                self.shutdown_rigctl();
                            }
                            // stays unchecked (and shows the error) if the port could not be opened
                            self.config.hamlib_enabled = self.rigctl.is_running();
                            self.config.save();
                        }

                        ui.horizontal(|ui| {
                            ui.label("Port:");
                            ui.add(egui::DragValue::new(&mut self.config.hamlib_port).range(1024..=65535));
                            if ui
                                .checkbox(
                                    &mut self.config.hamlib_allow_lan,
                                    "Allow other computers on the network",
                                )
                                .changed()
                                && self.rigctl.is_running()
                            {
                                self.start_rigctl();
                                self.config.save();
                            }
                        });
                        if self.rigctl.is_running()
                            && ui.button("Apply port (restarts the server)").clicked()
                        {
                            self.start_rigctl();
                            self.config.save();
                        }

                        ui.add_space(4.0);
                        let status = self.rigctl.status();
                        let ok = self.rigctl.is_running();
                        let color = if ok {
                            egui::Color32::from_rgb(60, 190, 110)
                        } else if status.starts_with("Cannot") {
                            egui::Color32::from_rgb(230, 70, 70)
                        } else {
                            egui::Color32::GRAY
                        };
                        let status = if ok {
                            format!("{}   |   clients: {}", status, self.rigctl.client_count())
                        } else {
                            status
                        };
                        status_line(ui, color, &status);
                        ui.label(
                            egui::RichText::new(format!(
                                "WSJT-X: Settings > Radio > Rig = \"Hamlib NET rigctl\", \
                                 Network Server = 127.0.0.1:{}, PTT Method = CAT.",
                                self.config.hamlib_port
                            ))
                            .small()
                            .dim(),
                        );

                        ui.add_space(4.0);
                        egui::CollapsingHeader::new("Activity log")
                            .default_open(false)
                            .show(ui, |ui| {
                                if ui.small_button("Clear").clicked() {
                                    self.rigctl.clear_log();
                                }
                                egui::ScrollArea::vertical()
                                    .max_height(140.0)
                                    .stick_to_bottom(true)
                                    .show(ui, |ui| {
                                        for line in self.rigctl.log_lines() {
                                            ui.label(egui::RichText::new(line).monospace().size(11.0));
                                        }
                                    });
                            });

                        ui.add_space(4.0);
                        ui.separator();
                        ui.add_space(4.0);
                        // The rotator above the amplifier, whose section is the taller one
                        self.rotator_setup(ui);

                        ui.add_space(4.0);
                        ui.separator();
                        ui.add_space(4.0);
                        self.station_setup(ui);
                        self.kpa_setup(ui);
                        ui.add_space(8.0);
                        self.kpa15_setup(ui);
                        ui.add_space(8.0);
                        self.amp_setup(ui);
                        ui.add_space(8.0);
                        self.atu_setup(ui);
                    });
                    let top = right.response.rect.top();
                    let bottom = right.response.rect.bottom().max(ui.min_rect().bottom());
                    ui.painter().vline(
                        divider_x,
                        top..=bottom,
                        ui.visuals().widgets.noninteractive.bg_stroke,
                    );
                });
            });
        if !open {
            self.setup_open = false;
            self.rig_name = None;
        }
        if let Some(i) = use_rig {
            self.use_rig(i);
            return;
        }
        if p3_changed {
            self.apply_p3_present();
        }
        if radio_changed {
            // Takes effect at once: meter reads, switch codes and buttons follow the setting
            self.sync_display_flags();
            self.config.save();
        }
    }

    /// The top of Setup: the saved rigs, and buttons to save, rename and delete them.
    /// Returns the rig just picked.
    fn show_rig_row(&mut self, ui: &mut egui::Ui) -> Option<usize> {
        let mut pick = None;
        let current = self.config.rig.filter(|&i| i < self.config.rigs.len());
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Rig:").strong());
            // Not while transmitting: the radio must be unkeyed over its own connection
            let tx = self.rig_state.lock().map_or(false, |s| s.connected && s.is_tx);
            ui.add_enabled_ui(!self.config.rigs.is_empty() && !tx, |ui| {
                egui::ComboBox::from_id_salt("rig_combo")
                    .width(230.0)
                    .selected_text(fit_name(ui, match current {
                        Some(i) => self.config.rigs[i].name.as_str(),
                        None if self.config.rigs.is_empty() => "(none saved yet)",
                        None => "(not saved)",
                    }))
                    .show_ui(ui, |ui| {
                        for (i, r) in self.config.rigs.iter().enumerate() {
                            if ui.selectable_label(current == Some(i), &r.name).clicked() && current != Some(i) {
                                pick = Some(i);
                            }
                        }
                    })
                    .response
                    .on_hover_text(
                        "Switches radio, connection and panadapter at once. Each rig keeps what you \
                         change while it is in use; the logger, spots, CW messages and the rest are \
                         shared by all of them.",
                    );
            });
            if ui
                .button("Save as...")
                .on_hover_text("Keep the radio, connection and panadapter settings below as a new rig")
                .clicked()
            {
                self.rig_name = Some((self.config.next_rig_name(), true));
            }
            if let Some(i) = current {
                if ui.button("Rename").clicked() {
                    self.rig_name = Some((self.config.rigs[i].name.clone(), false));
                }
                ui.menu_button("Delete", |ui| {
                    if ui.button(format!("Delete \"{}\"", self.config.rigs[i].name)).clicked() {
                        self.config.delete_rig();
                        self.config.save();
                        self.rig_name = None;
                        ui.close_menu();
                    }
                })
                .response
                .on_hover_text("Forget this rig. The settings in use stay as they are.");
            }
        });
        if let Some((mut name, new)) = self.rig_name.take() {
            let mut done = false;
            ui.horizontal(|ui| {
                ui.label(if new { "New rig's name:" } else { "Name:" });
                let edit = ui.add(egui::TextEdit::singleline(&mut name).desired_width(260.0).char_limit(60));
                let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if !enter && ui.memory(|m| m.focused().is_none()) {
                    edit.request_focus();
                }
                let ok = ui.add_enabled(!name.trim().is_empty(), egui::Button::new("Save")).clicked();
                if (ok || enter) && !name.trim().is_empty() {
                    if new {
                        self.config.save_rig_as(&name);
                    } else if let Some(r) = self.config.rig.and_then(|i| self.config.rigs.get_mut(i)) {
                        r.name = name.trim().to_string();
                    }
                    self.config.save();
                    done = true;
                }
                done |= ui.button("Cancel").clicked();
            });
            if !done {
                self.rig_name = Some((name, new));
            }
        } else if self.config.rig_radio_differs() {
            ui.horizontal(|ui| {
                ui.colored_label(
                    widgets::readable(egui::Color32::from_rgb(230, 160, 40)),
                    "Radio changed and not saved: use Save as for a new rig, or",
                );
                if ui.small_button("change this rig").clicked() {
                    self.config.update_rig();
                    self.config.save();
                }
            });
        }
        pick
    }

    /// Change to a saved rig: leave the old radio receiving, then reconnect with the new one's
    /// settings.
    fn use_rig(&mut self, i: usize) {
        self.cw_stop();
        self.stop_tune_if_active();
        if !self.config.use_rig(i) {
            return;
        }
        if self.config.remote_on {
            self.base.stop();
        } else if self.config.share_enabled && !self.base.is_running() {
            self.start_sharing();
        }
        self.rig_name = None;
        self.scope_avg.store(self.config.scope_avg, Ordering::Relaxed);
        self.rig_state.lock().unwrap().has_2m = self.config.has_2m;
        self.sync_display_flags();
        let _ = self.serial_tx.send(SerialCmd::Reconnect(self.config.cat_target()));
        let _ = self.video_source_tx.send(self.config.video_source);
        self.apply_p3_present();
        self.config.save();
    }

    /// Switch between the P3 panadapter and the K3 display (no P3) right away.
    fn apply_p3_present(&mut self) {
        let p3 = self.config.p3_present;
        self.p3_active.store(p3, Ordering::Relaxed);
        self.sync_display_flags();
        if !p3 {
            // Markers and the video picture belong to the P3
            self.active_marker = ActiveMarker::None;
            self.iq_mkr_shown = [false, false];
            self.hover_freq = None;
            self.drag_anchor = None;
            self.drag_wanted = None;
            self.video_texture = None;
        }
        if self.config.iq_active() {
            self.start_iq();
        } else if self.iq.is_running() {
            self.iq.stop();
            self.iq_view.clear();
        }
        // Read the new set of status values (P3 sliders, or the K3 display's annunciators)
        self.send_cat(if p3 { "#SPN;#SCL;#REF;" } else { comms::LCD_STATUS_QUERY });
        self.config.save();
    }

    /// The I/Q display's level sliders: RANGE (left, dB top to bottom) and REF (right, the
    /// level at the top in dBFS), with AUTO to put the noise floor near the bottom.
    fn iq_sliders(&mut self, ctx: &egui::Context) {
        let mut changed = false;
        egui::SidePanel::left("left_slider_panel")
            .resizable(false)
            .exact_width(54.0)
            .show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new("RANGE").small().strong());
                    ui.label(egui::RichText::new(format!("{:.0}", self.config.iq_range_db)).small());
                    let h = (ui.available_height() - 16.0).max(80.0);
                    ui.spacing_mut().slider_width = h;
                    changed |= ui
                        .add(
                            egui::Slider::new(&mut self.config.iq_range_db, 20.0..=120.0)
                                .vertical()
                                .show_value(false),
                        )
                        .on_hover_text("dB from the top of the spectrum to the bottom")
                        .drag_stopped();
                });
            });
        egui::SidePanel::right("right_slider_panel")
            .resizable(false)
            .exact_width(58.0)
            .show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new("REF").small().strong());
                    ui.label(egui::RichText::new(format!("{:.0}", self.config.iq_ref_db)).small());
                    if ui
                        .small_button("AUTO")
                        .on_hover_text("Put the noise floor near the bottom of the spectrum")
                        .clicked()
                    {
                        if let Some(s) = self.iq.spectrum() {
                            let floor = s.median_db();
                            self.config.iq_ref_db =
                                (floor + self.config.iq_range_db - 10.0).clamp(-160.0, 0.0).round();
                            changed = true;
                        }
                    }
                    let h = (ui.available_height() - 16.0).max(80.0);
                    ui.spacing_mut().slider_width = h;
                    changed |= ui
                        .add(
                            egui::Slider::new(&mut self.config.iq_ref_db, -160.0..=0.0)
                                .vertical()
                                .show_value(false),
                        )
                        .on_hover_text("Level at the top of the spectrum, dBFS")
                        .drag_stopped();
                });
            });
        if changed {
            self.config.save();
        }
    }

    /// Tell the serial worker what the screen now needs polled (meters, LCD annunciators).
    fn sync_display_flags(&self) {
        self.meter_poll_active
            .store(self.config.meters_polled() || self.base_wants.meters, Ordering::Relaxed);
        self.kx3_active
            .store(self.config.radio != Radio::K3, Ordering::Relaxed);
        let lcd = self.config.lcd_shown() || self.base_wants.lcd;
        let lcd_was = self.lcd_active.swap(lcd, Ordering::Relaxed);
        if lcd && !lcd_was {
            self.send_cat(comms::LCD_STATUS_QUERY);
        }
        let iq = self.config.iq_active()
            || self.config.audio_shown()
            || self.config.skimmer_shown()
            || self.base_wants.passband;
        let passband_was = self.passband_active.swap(iq, Ordering::Relaxed);
        if iq && !passband_was && !lcd {
            self.send_cat(comms::PASSBAND_QUERY);
        }
    }

    /// Send the minimum window size for the current view to the OS when it changes, and grow
    /// the window if it is now below it (e.g. the P3 or meters were just turned back on).
    fn apply_min_window_size(&mut self, ctx: &egui::Context) {
        let want = self.min_win_h;
        if (want - self.min_win_h_sent).abs() < 0.5 {
            return;
        }
        self.min_win_h_sent = want;
        ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(egui::vec2(MIN_WIN_W, want)));
        let screen = ctx.screen_rect();
        if screen.height() < want - 0.5 {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
                screen.width().max(MIN_WIN_W),
                want,
            )));
        }
    }

    /// The K3-style LCD (and, when on, larger analog meters) in place of the P3 video.
    fn draw_k3_display(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        readings: &meters::MeterReadings,
        live: Live,
    ) {
        let area = ui.available_rect_before_wrap().shrink(8.0);
        let gap = 8.0;
        let deck = self.config.deck_view();
        let screen = ctx.screen_rect();
        let chrome_w = screen.width() - area.width();
        let chrome_h = screen.height() - area.height();
        match deck {
            // Nothing: the window may shrink to just the controls
            DeckView::None => {
                self.min_win_h = MIN_WIN_H_FLOOR;
                return;
            }
            // Meters alone, as large as the width allows, centred in the space
            DeckView::Meters => {
                let col_w = (area.width() - 2.0 * ui.spacing().item_spacing.x) / 3.0;
                let max_h = (meters::METER_HEIGHT * col_w / 170.0).max(90.0);
                let meter_h = area.height().clamp(90.0, max_h);
                self.min_win_h = (chrome_h + 90.0).ceil().clamp(MIN_WIN_H_FLOOR, MIN_WIN_H);
                let meter_rect = egui::Rect::from_center_size(
                    area.center(),
                    egui::vec2(area.width(), meter_h),
                );
                let mut meter_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(meter_rect)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                );
                meters::draw_meter_row_sized(
                    &mut meter_ui,
                    self.config.dark_mode,
                    &self.meters,
                    readings,
                    meter_h,
                );
                return;
            }
            _ => {}
        }
        if deck == DeckView::Audio {
            self.min_win_h = (chrome_h + DECK_AUDIO_H).ceil().clamp(MIN_WIN_H_FLOOR, MIN_WIN_H);
            self.audio_deck(ui, ctx, area, live.is_tx);
            return;
        }
        if deck == DeckView::Skimmer {
            self.min_win_h = (chrome_h + DECK_SKIM_H).ceil().clamp(MIN_WIN_H_FLOOR, MIN_WIN_H);
            self.skimmer_deck(ui, area, live.is_tx);
            return;
        }
        let with_meters = deck == DeckView::LcdMeters;
        // The meters grow with the window, up to what their column width allows; the LCD
        // takes the rest.
        let meter_h = if with_meters {
            let col_w = (area.width() - 2.0 * ui.spacing().item_spacing.x) / 3.0;
            let max_h = meters::METER_HEIGHT * col_w / 170.0;
            let lcd_natural_h = area.width() * 0.24 + 20.0;
            (area.height() - lcd_natural_h - gap).clamp(90.0, max_h.max(90.0))
        } else {
            0.0
        };
        let lcd_h = if with_meters {
            (area.height() - meter_h - gap).max(60.0)
        } else {
            // LCD alone: let the window shrink until the glass fills the height at the
            // minimum width, so the margins above and below match those at the sides.
            let lcd_min_h = lcd::natural_height(MIN_WIN_W - chrome_w);
            self.min_win_h = (chrome_h + lcd_min_h).ceil().clamp(MIN_WIN_H_FLOOR, MIN_WIN_H);
            area.height()
        };

        let lcd_rect = egui::Rect::from_min_size(area.min, egui::vec2(area.width(), lcd_h));
        self.lcd_widget(ui, ctx, lcd_rect, live);

        if with_meters {
            let meter_rect = egui::Rect::from_min_max(
                egui::pos2(area.left(), lcd_rect.bottom() + gap),
                area.max,
            );
            let mut meter_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(meter_rect)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            );
            meters::draw_meter_row_sized(
                &mut meter_ui,
                self.config.dark_mode,
                &self.meters,
                readings,
                meter_h,
            );
        }
    }

    /// The Audio deck: read the radio's sound while it is on screen
    fn sync_scope(&mut self, ctx: &egui::Context) {
        let on = self.config.audio_shown() && !self.minimized;
        let far = on && self.config.remote_on;
        let input = Some(self.config.cw_audio_in.as_str()).filter(|_| on && !far);
        self.scope.set(input, &self.rig_state, ctx);
        if far != self.scope_on_link {
            self.scope_on_link = far;
            self.link.set_scope(far.then(|| {
                self.scope.sink = Default::default();
                let (sink, rig, ctx) = (self.scope.sink.clone(), Arc::clone(&self.rig_state), ctx.clone());
                Box::new(move |sound: &[f32], rate: u32| {
                    let is_tx = rig.lock().unwrap().is_tx;
                    if sink.push(sound, rate, is_tx) {
                        ctx.request_repaint();
                    }
                }) as remote::Scoped
            }));
        }
    }

    /// The CW skimmer: let it listen while its deck is on screen, here or at the remote. To
    /// the I/Q where there is some, else to the radio's sound.
    fn sync_skimmer(&mut self, ctx: &egui::Context) {
        let here = !self.config.remote_on;
        let on = here && ((self.config.skimmer_shown() && !self.minimized) || self.base_wants.skim);
        let ear = if !on {
            None
        } else if self.config.has_iq() {
            Some(skimmer::Ear::Iq)
        } else {
            Some(self.config.cw_audio_in.clone()).filter(|d| !d.is_empty()).map(skimmer::Ear::Sound)
        };
        self.skimmer.set_offset(self.config.iq_offset(), if self.config.iq_source == IqSource::Rtl { self.config.rtl_drift } else { 0 });
        if on && self.skim_spots.elapsed() >= Duration::from_secs(1) {
            // The spots it can use (whichever flags are hidden on the panadapter)
            self.skim_spots = Instant::now();
            let vfo = self.rig_state.lock().unwrap().frequency;
            let age = self.config.spot_max_age().min(skimmer::SPOT_AGE);
            let known = self.spots.current(self.config.spot_max_age()).into_iter().filter_map(|s| {
                let old = s.received.elapsed();
                ((s.freq_hz - vfo).abs() < 50_000 && old < age && spot_mode(&s).eq_ignore_ascii_case("CW"))
                    .then_some(skimmer::Known { call: s.call, hz: s.freq_hz, age: old })
            });
            self.skimmer.set_known(known.collect());
        }
        let is_iq = ear == Some(skimmer::Ear::Iq);
        let deaf = on && ear.is_none();
        if let Some(feed) = self.skimmer.set(ear, &self.rig_state, ctx) {
            self.iq.set_skimmer(feed);
        }
        let note = if deaf {
            "Pick \"Sound from the radio\" in Setup".to_string()
        } else if is_iq {
            let (text, ok) = self.iq.status();
            if ok { String::new() } else { text }
        } else {
            return;
        };
        let mut st = self.rig_state.lock().unwrap();
        if st.skim_note.as_deref() != Some(note.as_str()) {
            st.skim_note = Some(note);
        }
    }

    /// Setup: how far the picture jumps when the radio takes a wide filter in CW and CW-R.
    /// (A K3 puts its IF elsewhere for it, one way in CW and the other in CW-R.)
    fn wide_filter_setup(&mut self, ui: &mut egui::Ui) {
        /// No filter moves signals farther than this, Hz
        const WIDE_MAX: f64 = 1_000.0;
        let c = &mut self.config;
        let values = |c: &AppConfig| {
            (c.rtl_wide_above, c.rtl_wide_cw, c.rtl_wide_cwr, c.rtl_narrow_upto, c.rtl_narrow_cw, c.rtl_narrow_cwr)
        };
        let before = values(c);
        const TIP: &str = "A radio may move its IF when it changes from a narrow crystal filter to a wide \
            one, and the whole picture jumps (a K3 does). Enter how far signals jump, to the right \
            is +, and the picture stays where it is.\n\nCalibrate with the 400 Hz filter first.";
        ui.horizontal(|ui| {
            ui.label("CW filter wider than").on_hover_text(TIP);
            ui.add(egui::DragValue::new(&mut c.rtl_wide_above).range(50..=4_000).speed(10).suffix(" Hz"))
                .on_hover_text("The widest setting at which the narrow filter is still in use");
            ui.label("moves signals:");
        });
        ui.horizontal(|ui| {
            ui.label(c.radio.mode_label("CW"));
            ui.add(egui::DragValue::new(&mut c.rtl_wide_cw).range(-3_000..=3_000).suffix(" Hz")).on_hover_text(TIP);
            ui.label(c.radio.mode_label("CW-R"));
            ui.add(egui::DragValue::new(&mut c.rtl_wide_cwr).range(-3_000..=3_000).suffix(" Hz")).on_hover_text(TIP);
        });
        let bw = self.rig_state.lock().unwrap().bw_hz;
        let mode = self.config.mode.clone();
        let wide = matches!(mode.as_str(), "CW" | "CW-R") && bw.is_some_and(|b| b > self.config.rtl_wide_above);
        let measure = ui
            .add_enabled(wide, egui::Button::new("Measure the jump"))
            .on_hover_text(
                "Tuned exactly to the carrier the 400 Hz filter was calibrated on (WWV): fills in the \
                 jump for this mode. Not for a station on the band: it takes the strongest signal \
                 within 1 kHz.",
            )
            .on_disabled_hover_text("In CW, with the filter wider than the width set here");
        if measure.clicked() {
            let found = self.iq.spectrum().and_then(|sp| {
                let floor = sp.median_db();
                // (as far as a filter can move it, about where the VFO is without this correction)
                let at = -((self.config.iq_offset() - self.config.rtl_wide_now) as f64);
                sp.strongest(at - WIDE_MAX, at + WIDE_MAX, 0.0).filter(|&(_, db)| db > floor + 15.0)
            });
            self.iq_note = match found {
                None => "No clear carrier within 1 kHz of VFO A. Tune exactly to a steady one, such as WWV.".into(),
                Some((f, _)) => {
                    // Where it would be drawn without this correction
                    let jump = (f + (self.config.iq_offset() - self.config.rtl_wide_now) as f64).round() as i32;
                    *(if mode == "CW" { &mut self.config.rtl_wide_cw } else { &mut self.config.rtl_wide_cwr }) = jump;
                    self.config.save();
                    format!("{}: the wide filter moves signals by {:+} Hz.", self.config.radio.mode_label(&mode), jump)
                }
            };
        }
        const NARROW: &str = "The narrowest crystal filter may have its own place too. To find how far it \
            moves signals: untick Compensate and set the number here to 0. On a band (not on WWV, \
            where a K3 may differ), click ZERO with the filter above it, change to this one, wait \
            20 s and read Drift. Enter that number with the sign \
            turned round.\n\nCompensate waits while this filter is in use, and ZERO is greyed out.";
        let c = &mut self.config;
        ui.horizontal(|ui| {
            ui.label("CW filter of").on_hover_text(NARROW);
            ui.add(egui::DragValue::new(&mut c.rtl_narrow_upto).range(0..=2_000).speed(10).suffix(" Hz"))
                .on_hover_text("The widest setting at which the narrowest filter is in use");
            ui.label("or less moves signals:").on_hover_text(NARROW);
        });
        ui.horizontal(|ui| {
            ui.label(c.radio.mode_label("CW"));
            ui.add(egui::DragValue::new(&mut c.rtl_narrow_cw).range(-3_000..=3_000).suffix(" Hz")).on_hover_text(NARROW);
            ui.label(c.radio.mode_label("CW-R"));
            ui.add(egui::DragValue::new(&mut c.rtl_narrow_cwr).range(-3_000..=3_000).suffix(" Hz")).on_hover_text(NARROW);
        });
        if before != values(c) {
            c.save();
        }
    }

    /// The RTL-SDR's drift: measured against the radio's sound in CW and SSB, and taken up
    /// step by step when that is wanted.
    fn sync_drift(&mut self, ctx: &egui::Context) {
        let c = &self.config;
        // (in data modes the sound input is left to the program that uses it)
        let mode = self.vfo_band_mode(TuneTarget::A).1;
        let on = c.has_iq() && c.iq_source == IqSource::Rtl && matches!(mode, Some(1) | Some(2) | Some(3) | Some(7));
        let device = Some(c.cw_audio_in.as_str()).filter(|_| on);
        let range = (c.rtl_if_hz as f64 * 40e-6).clamp(330.0, 1000.0) as i32;
        self.drift.set_offset(c.iq_offset(), c.rtl_drift);
        if let Some(feed) = self.drift.set(device, range, &self.rig_state, ctx) {
            self.iq.set_drift_meter(feed);
        }
        // By itself only from CW, where the radio's IF does not depend on the filter
        let Some(d) = self.drift.result().0.filter(|d| d.cw && d.number != self.drift_used) else { return };
        self.drift_used = d.number;
        // (nor on the narrowest filter when that has its own place: a K3 does not put it in the
        // same one everywhere, and that would be taken for drift)
        if self.on_own_place() {
            return;
        }
        if self.config.rtl_drift_auto {
            if let Some(hz) = drift::next_step(self.config.rtl_drift, d.hz) {
                self.config.rtl_drift = hz; // (saved at the end)
            }
        }
    }

    /// In CW on the narrowest filter, when that has its own numbers in Setup
    fn on_own_place(&self) -> bool {
        let c = &self.config;
        let bw = self.rig_state.lock().unwrap().bw_hz.unwrap_or(0);
        matches!(self.vfo_band_mode(TuneTarget::A).1, Some(3) | Some(7))
            && (c.rtl_narrow_cw != 0 || c.rtl_narrow_cwr != 0)
            && bw <= c.rtl_narrow_upto
    }

    /// The drift, ZERO and continuous compensation, in the SPAN row
    fn drift_row(&mut self, ui: &mut egui::Ui) {
        ui.separator();
        let (now, trouble) = self.drift.result();
        let applied = self.config.rtl_drift;
        let old = |d: &drift::Drift| d.at.elapsed() > Duration::from_secs(60);
        let (text, color) = match &now {
            Some(d) => (
                // (always as wide, so ZERO stays in its place)
                match (d.hz - applied as f32).round() as i32 {
                    0 => "Drift:    0 Hz".to_string(),
                    hz => format!("Drift: {:>+4} Hz", hz),
                },
                if old(d) { widgets::dim() } else { ui.visuals().text_color() },
            ),
            None => ("Drift:   -- Hz".to_string(), widgets::dim()),
        };
        let mut tip = String::from(
            "How far the RTL-SDR shows signals from where the radio hears them, measured on \
             whatever is in the radio's filter, in CW and SSB.",
        );
        if self.config.cw_audio_in.is_empty() {
            tip += "\n\nIt needs \"Sound from the radio\" in Setup.";
        } else if !trouble.is_empty() {
            tip += &format!("\n\n{}", trouble);
        } else if let Some(d) = &now {
            tip += &format!("\n\nMeasured {} s ago, in {}.", d.at.elapsed().as_secs(), if d.cw { "CW" } else { "SSB" });
        } else {
            tip += "\n\nNothing sure yet: it takes about 20 s on one frequency, with the passband not shifted.";
        }
        tip += &format!("\nCorrection in use: {:+} Hz.", applied);
        ui.label(egui::RichText::new(text).monospace().color(color)).on_hover_text(tip);
        let narrow = self.on_own_place();
        let zero = ui
            .add_enabled(now.is_some() && !narrow, egui::Button::new("ZERO"))
            .on_hover_text("Put the display right by the drift shown, now")
            .on_disabled_hover_text(if narrow {
                format!("Not with a CW filter of {} Hz or less: use a wider one, such as 400 Hz", self.config.rtl_narrow_upto)
            } else {
                "Nothing measured yet".to_string()
            });
        if let Some(d) = now.filter(|_| zero.clicked()) {
            self.config.rtl_drift = d.hz.round() as i32;
            self.config.save();
        }
        if ui
            .checkbox(&mut self.config.rtl_drift_auto, "Compensate")
            .on_hover_text("Keep the display right by itself, a little at a time, from what is measured in CW")
            .changed()
        {
            self.config.save();
        }
        if applied != 0 {
            let r = ui
                .add(egui::Label::new(egui::RichText::new(format!("(corrected {:+} Hz)", applied)).small().color(widgets::dim())).sense(egui::Sense::click()))
                .on_hover_text("Click to take the correction out again")
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            if r.clicked() {
                self.config.rtl_drift = 0;
                self.config.rtl_drift_auto = false;
                self.config.save();
            }
        }
    }

    /// The CW skimmer's deck: a line for each signal. A click tunes to it; on a call it also
    /// goes into the log line.
    fn skimmer_deck(&mut self, ui: &mut egui::Ui, rect: egui::Rect, is_tx: bool) {
        let (lines, note, vfo) = {
            let st = self.rig_state.lock().unwrap();
            let vfo = if self.tune_target == TuneTarget::B { st.frequency_b } else { st.frequency };
            (st.skim.clone(), st.skim_note.clone(), vfo)
        };
        ui.allocate_rect(rect, egui::Sense::hover());
        let dark = self.config.dark_mode;
        let pick = |d: egui::Color32, l: egui::Color32| if dark { d } else { l };
        let rgb = egui::Color32::from_rgb;
        let p = ui.painter().with_clip_rect(rect);
        p.rect_filled(rect, 6.0, pick(rgb(16, 18, 22), rgb(230, 234, 240)));
        let small = egui::FontId::proportional(12.0);
        let head = rect.top() + 12.0;
        p.text(egui::pos2(rect.left() + 10.0, head), egui::Align2::LEFT_CENTER, "CW skimmer", small.clone(), widgets::dim());
        let mode = self.vfo_band_mode(TuneTarget::A).1;
        let from_iq = self.config.has_iq() || (self.config.remote_on && self.config.iq_active() && self.config.iq_source != IqSource::Scope);
        let trouble = match &note {
            _ if self.config.remote_on && !self.link.is_connected() => Some("Not connected to the shack PC".to_string()),
            None if self.config.remote_on => Some("Waiting for the shack PC (it needs v2.8.0 or later)".into()),
            Some(n) if !n.is_empty() => Some(n.clone()),
            _ if is_tx => Some("Transmitting: held".into()),
            _ if !from_iq && !matches!(mode, None | Some(1) | Some(2) | Some(3) | Some(6) | Some(7) | Some(9)) => {
                Some("In AM and FM the radio's sound does not tell the frequency".into())
            }
            _ => None,
        };
        let reach = if from_iq { "10 kHz each side of the VFO" } else { "within the radio's filter" };
        p.text(egui::pos2(rect.right() - 10.0, head), egui::Align2::RIGHT_CENTER, reach, small.clone(), widgets::dim());
        let any = lines.iter().any(|l| l.is_some());
        if let Some(t) = trouble.or_else(|| (!any).then(|| "Listening for CW...".to_string())) {
            let amber = widgets::readable(rgb(230, 170, 40));
            p.text(egui::pos2(rect.center().x, head), egui::Align2::CENTER_CENTER, t, small, amber);
        }

        let fresh = pick(rgb(110, 235, 150), rgb(15, 100, 45));
        // (larger where the deck fills the window)
        let row_h = ((rect.height() - 30.0) / skimmer::LINES as f32).clamp(SKIM_ROW_H, SKIM_ROW_H * 1.6);
        let k = row_h / SKIM_ROW_H;
        let mut todo = None;
        for (i, line) in lines.iter().enumerate() {
            let Some(l) = line else { continue };
            let row = egui::Rect::from_min_size(
                egui::pos2(rect.left() + 4.0, rect.top() + 22.0 + row_h * i as f32),
                egui::vec2(rect.width() - 8.0, row_h),
            );
            let hot = ui.rect_contains_pointer(row);
            // The one tuned in, and the one under the mouse
            if (l.hz - vfo).abs() <= 60 {
                p.rect_filled(row, 4.0, pick(rgb(28, 44, 60), rgb(200, 220, 240)));
            }
            if hot {
                p.rect_stroke(row.shrink(0.5), 4.0, egui::Stroke::new(1.0_f32, widgets::dim()));
            }
            let (left, text) = row.shrink2(egui::vec2(8.0, 0.0)).split_left_right_at_x(row.left() + 178.0 * k);
            let (who, text) = text.split_left_right_at_x(text.left() + 96.0 * k);
            let color = if l.quiet { fresh.gamma_multiply(0.62) } else { fresh };
            let mono = egui::FontId::monospace(15.0 * k);
            let khz = format!("{}.{:02}", l.hz / 1000, l.hz % 1000 / 10);
            p.text(egui::pos2(left.left() + 88.0 * k, row.center().y), egui::Align2::RIGHT_CENTER, khz, mono, if dark { egui::Color32::WHITE } else { egui::Color32::BLACK });
            let wpm = l.wpm.map_or(String::new(), |w| format!("{} WPM", w));
            p.text(egui::pos2(left.right() - 14.0 * k, row.center().y), egui::Align2::RIGHT_CENTER, wpm, egui::FontId::monospace(12.0 * k), widgets::dim());
            let id = ui.id().with(("skim", i));
            let tuned = ui.interact(left, id.with("hz"), egui::Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
            if tuned.clicked() {
                todo = Some((l.hz, None));
            }
            // Who it is: from a spot in blue, yellow like the calls beside it once read
            if let Some(call) = &l.who {
                let color = widgets::readable(if l.read { rgb(255, 196, 70) } else { rgb(70, 180, 255) });
                let area = who.with_max_x(who.right() - 6.0);
                let r = ui.interact(area, id.with("who"), egui::Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
                if r.hovered() {
                    p.rect_filled(area.expand2(egui::vec2(3.0, -1.0)), 3.0, color.gamma_multiply(0.28));
                }
                let mut font = egui::FontId::monospace(15.0 * k);
                font.size *= (9.0 / call.chars().count().max(9) as f32).max(0.6);
                p.with_clip_rect(area).text(area.left_center(), egui::Align2::LEFT_CENTER, call, font, color);
                let r = if l.read { r } else { r.on_hover_text("From a spot. It turns yellow once the call has been copied.") };
                if r.clicked() {
                    todo = Some((l.hz, Some(call.clone())));
                }
            }
            match widgets::cw_line(ui, text, id, &l.text, 15.0 * k, color, true, true) {
                Some(widgets::Clicked::Call(c)) => todo = Some((l.hz, Some(c))),
                Some(widgets::Clicked::Elsewhere) => todo = Some((l.hz, None)),
                None => {}
            }
        }
        if let Some((hz, call)) = todo {
            self.tune_to_cw(hz);
            if let Some(c) = call {
                self.log_call(&c);
            }
        }
    }

    /// Tune to a CW signal, in CW (the radio stays in CW-R if it is)
    fn tune_to_cw(&mut self, hz: i64) {
        if self.mouse_target_locked() {
            return;
        }
        if matches!(self.vfo_band_mode(self.tune_target).1, Some(3) | Some(7)) {
            self.pan_tune(hz);
            return;
        }
        let mut spot = spots::Spot::new(spots::SpotSource::Cluster, String::new(), hz, Instant::now());
        spot.mode = "CW".into();
        self.tune_to_spot(&spot);
    }

    /// What N3FJP's log says of the country of the call in the log line, on this band and mode
    fn log_line_country(&self) -> Option<needed::Status> {
        if self.config.needed_alert == 0 {
            return None;
        }
        let l = self.n3fjp.lookup().filter(|l| !l.call.is_empty() && l.call == self.log_line.call())?;
        let mode = self.n3fjp.field("TXTENTRYMODE")?.0;
        let hz = self.rig_state.lock().unwrap().frequency;
        self.n3fjp.needed().entity_status(&l.entity()?, hz, &mode)
    }

    /// A call clicked in decoded CW: into N3FJP's call field and so into the log line
    fn log_call(&mut self, call: &str) {
        let mode = self.vfo_band_mode(TuneTarget::A).1.filter(|m| *m == 7).or(Some(3));
        self.pick_call(call, "CW", mode);
    }

    /// A spot's or decoded call: a clean entry (unless it is that call's already), then the call,
    /// which N3FJP looks up
    fn pick_call(&mut self, call: &str, mode: &str, k3_mode: Option<u8>) {
        if self.n3fjp.clear_for(call) {
            self.log_line.reset();
            self.serial_unsend();
        }
        self.n3fjp.send_call(call, mode, k3_mode);
        self.cw_last_call = call.to_string();
    }

    fn audio_deck(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, rect: egui::Rect, is_tx: bool) {
        let mode = self.vfo_band_mode(TuneTarget::A).1;
        let view = {
            let st = self.rig_state.lock().unwrap();
            scope::View::new(mode, st.center_hz, st.bw_hz, st.cw_pitch_hz)
        };
        let missing = if self.config.remote_on {
            (!self.link.is_connected()).then_some("Not connected to the shack PC")
        } else {
            self.config.cw_audio_in.is_empty().then_some("Pick \"Sound from the radio\" in Setup")
        };
        let r = ui.allocate_rect(rect, egui::Sense::hover());
        let corner = egui::Rect::from_min_size(rect.right_top() - egui::vec2(100.0, 0.0), egui::vec2(100.0, 26.0));
        ui.interact(corner, ui.id().with("audio_secs"), egui::Sense::hover())
            .on_hover_text("Mouse wheel over this deck: more or less time, from 20 seconds down to a tenth");
        let notches = if r.hovered() { wheel_notches(ctx) } else { 0 };
        if notches != 0 {
            let now = scope::SECONDS.iter().position(|&s| s == self.config.audio_secs).unwrap_or(3) as i64;
            let to = (now - notches.signum()).clamp(0, scope::SECONDS.len() as i64 - 1);
            self.config.audio_secs = scope::SECONDS[to as usize]; // (saved at the end)
        }
        self.scope.draw(ui, rect, view, self.config.audio_secs, is_tx, missing);
    }

    /// The K3 LCD in `rect`, with mouse-wheel tuning and double-click entry on its digits.
    fn lcd_widget(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, rect: egui::Rect, live: Live) {
        let Live {
            freq,
            freq_b,
            is_tx,
            s_bars,
            pwr_bars,
        } = live;
        let (ant, agc_slow, preamp, atten, bw_hz, tx_on_b, vox, nb, full_qsk, center_hz, pitch) = {
            let st = self.rig_state.lock().unwrap();
            (
                st.ant, st.agc_slow, st.preamp, st.atten, st.bw_hz, st.tx_vfo_b, st.vox, st.nb,
                st.full_qsk, st.center_hz, st.cw_pitch_hz,
            )
        };
        // The passband's unshifted centre for the mode: CW pitch (TONE), 2.2 kHz in DATA,
        // 1.5 kHz in voice modes
        let nominal_hz = match self.vfo_band_mode(TuneTarget::A).1 {
            Some(3) | Some(7) => pitch.unwrap_or(700),
            Some(6) | Some(9) => 2200,
            _ => 1500,
        };
        // QSK only means something in CW (modes 3 = CW, 7 = CW-R)
        let cw = matches!(self.vfo_band_mode(TuneTarget::A).1, Some(3) | Some(7));
        let mode = self.config.radio.mode_label(comms::mode_name_of(self.vfo_band_mode(TuneTarget::A).1).unwrap_or(""));

        let lcd_rect = rect;
        let resp = ui.allocate_rect(lcd_rect, egui::Sense::click());
        let hover = lcd::draw_k3_lcd(
            ui.painter(),
            lcd_rect,
            resp.hover_pos(),
            &lcd::LcdData {
                freq_a: freq,
                freq_b,
                mode,
                tx_on_b,
                is_tx,
                sub_on: self.sub_on,
                s_bars,
                pwr_bars,
                // (the radio's own display: its SWR, with an amplifier too)
                swr: self.rig_state.lock().unwrap().swr_val,
                ant,
                agc_slow,
                preamp,
                atten,
                bw_hz,
                vox,
                nb,
                qsk: full_qsk.filter(|_| cw && !self.config.radio.is_yaesu()),
                center_hz,
                nominal_hz,
                adjust_shift: self.filter_adjust_shift,
                lock_a: self.lock_a,
                lock_b: self.lock_b,
            },
        );

        // Mouse wheel over a digit tunes that digit; double-click a frequency to type one
        if let Some(step) = hover.a_step {
            self.wheel_tune_vfo(ctx, TuneTarget::A, freq, Some(step));
        } else if let Some(step) = hover.b_step {
            self.wheel_tune_vfo(ctx, TuneTarget::B, freq_b, Some(step));
        }
        if resp.double_clicked() {
            let target = if hover.a_step.is_some() {
                Some((TuneTarget::A, freq))
            } else if hover.b_step.is_some() {
                Some((TuneTarget::B, freq_b))
            } else {
                None
            };
            if let Some((t, f)) = target {
                let (band, mode) = self.vfo_band_mode(t);
                self.freq_dialog = Some(FreqDialog::new(t, f, band, mode));
            }
        }
        if hover.a_step.is_some()
            || hover.b_step.is_some()
            || hover.passband
            || hover.lock_a
            || hover.lock_b
        {
            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
        }

        // Padlocks lock / unlock their VFO
        if resp.clicked() {
            if hover.lock_a {
                self.toggle_lock(TuneTarget::A);
            } else if hover.lock_b {
                self.toggle_lock(TuneTarget::B);
            }
        }

        // Passband: the wheel adjusts WIDTH or SHIFT, a click swaps which (like pushing the
        // K3's knob), a double-click re-centres the passband
        if hover.passband {
            if resp.clicked() {
                self.filter_adjust_shift = !self.filter_adjust_shift;
            }
            if resp.double_clicked() {
                self.filter_pending = None;
                self.send_cat("IS 9999;IS;");
            }
            self.wheel_filter(ctx, bw_hz, center_hz);
        }
    }

    /// One wheel notch moves the filter width or shift by 50 Hz. The rig may round or limit
    /// the value for the mode; BW;/IS; read it back.
    fn wheel_filter(&mut self, ctx: &egui::Context, bw_hz: Option<u32>, center_hz: Option<u32>) {
        let notches = wheel_notches(ctx);
        if notches == 0 {
            return;
        }
        let shift = self.filter_adjust_shift;
        let Some(current) = (if shift { center_hz } else { bw_hz }) else {
            return; // not read from the rig yet
        };
        let base = match self.filter_pending {
            Some((s, v, when)) if s == shift && when.elapsed() < Duration::from_millis(600) => v,
            _ => current,
        };
        let new = (base as i64 + notches * 50).clamp(50, 9990) as u32;
        self.filter_pending = Some((shift, new, Instant::now()));
        {
            let mut st = self.rig_state.lock().unwrap();
            if shift {
                st.center_hz = Some(new);
            } else {
                st.bw_hz = Some(new);
            }
        }
        if shift {
            self.send_cat(&format!("IS {:04};IS;", new));
        } else {
            self.send_cat(&format!("BW{:04};BW;IS;", new / 10));
        }
    }

    /// Run `cmds` with the K3 in BSET (VFO B's settings): straight away if it is in BSET
    /// already, otherwise once it reports BSET on (see BsetJob).
    fn bset_run(&mut self, cmds: &str) {
        let now = Instant::now();
        if let Some(j) = &mut self.bset_job {
            j.last = now;
            if j.entered {
                self.send_cat(cmds);
            } else {
                j.pending.push_str(cmds);
            }
            return;
        }
        let in_bset = {
            let mut st = self.rig_state.lock().unwrap();
            let v = st.bset == Some(true);
            if !v {
                // Wait for the IC reply after the hold, not an older one
                st.bset = None;
            }
            v
        };
        if in_bset {
            // BSET put on at the radio: use it, and leave it to the operator
            self.send_cat(cmds);
        } else {
            self.send_cat("SWH11;IC;");
            self.bset_job = Some(BsetJob {
                pending: cmds.to_string(),
                entered: false,
                started: now,
                last: now,
            });
        }
    }

    /// Move a BSET spell along (each frame): send what waits once BSET is on, and leave
    /// BSET when nothing more has come for a moment and the B filter is not being dragged.
    fn bset_tick(&mut self) {
        let Some(j) = &mut self.bset_job else { return };
        let bset = self.rig_state.lock().unwrap().bset;
        if !j.entered {
            if bset == Some(true) {
                j.entered = true;
                j.last = Instant::now();
                let cmds = std::mem::take(&mut j.pending);
                if !cmds.is_empty() {
                    self.send_cat(&cmds);
                }
            } else if j.started.elapsed() > Duration::from_millis(2500) {
                // BSET never came on (transmitting, busy): nothing to undo
                self.bset_job = None;
            }
        } else if bset == Some(false) {
            // Taken out of BSET at the radio
            self.bset_job = None;
        } else if self.pb_drag[1].is_none() && j.last.elapsed() > Duration::from_millis(1200) {
            self.bset_job = None;
            self.rig_state.lock().unwrap().bset = None;
            self.send_cat("SWT11;IC;");
        }
    }

    /// Read VFO B's filter (K3): the width directly, the shift through BSET.
    fn read_filter_b(&mut self) {
        self.send_cat("BW$;");
        let mode = self.vfo_b_mode;
        let pitch = self.rig_state.lock().unwrap().cw_pitch_hz;
        if nominal_center_hz(mode, pitch) > 0.0 {
            self.bset_run("IS;");
        }
    }

    /// Copy VFO A's filter to VFO B (K3), after A>B.
    fn copy_filter_a_to_b(&mut self) {
        let (bw, is_hz) = {
            let st = self.rig_state.lock().unwrap();
            (st.bw_hz, st.center_hz)
        };
        if let Some(bw) = bw {
            self.rig_state.lock().unwrap().bw_b_hz = Some(bw);
            self.send_cat(&format!("BW${:04};BW$;", bw / 10));
        }
        let mode = self.vfo_band_mode(TuneTarget::A).1;
        let pitch = self.rig_state.lock().unwrap().cw_pitch_hz;
        if let Some(c) = is_hz.filter(|_| nominal_center_hz(mode, pitch) > 0.0) {
            self.rig_state.lock().unwrap().center_b_hz = Some(c);
            self.bset_run(&format!("IS {:04};IS;", c));
        }
    }

    /// Filter control under a VFO card (shown when the K3 LCD is not): the receive passband
    /// as a bar. Drag the middle to shift it, drag an edge to move that edge, the wheel
    /// makes it wider (up) or narrower (down), a double-click re-centres it. Like the K3's
    /// own display it shows audio, higher to the right, in every mode. VFO B's (K3 only)
    /// sets the width with BW$ and the shift through BSET.
    fn filter_control(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        rect: egui::Rect,
        dark: bool,
        target: TuneTarget,
    ) {
        const EDGE_GRAB_PX: f32 = 6.0;
        const MIN_BW: f64 = 50.0;
        let ib = target == TuneTarget::B;
        let i = ib as usize;

        let mode = self.vfo_band_mode(target).1;
        let (bw, is_hz, pitch) = {
            let st = self.rig_state.lock().unwrap();
            if ib {
                (st.bw_b_hz, st.center_b_hz, st.cw_pitch_hz)
            } else {
                (st.bw_hz, st.center_hz, st.cw_pitch_hz)
            }
        };
        let nominal = nominal_center_hz(mode, pitch);
        let cw = matches!(mode, Some(3) | Some(7));
        let span = if cw { 2000.0 } else { 4000.0 };
        let sign = 1.0;
        let hz_per_px = span / rect.width().max(1.0) as f64;
        // AM / FM have no shift: centre the scale on the passband instead
        let axis_mid = if nominal > 0.0 { nominal } else { 0.0 };
        let x_of = |hz: f64| rect.center().x + (sign * (hz - axis_mid) / hz_per_px) as f32;

        let known = bw.is_some();
        let (lo, hi) = match &self.pb_drag[i] {
            Some(d) => (d.lo, d.hi),
            None => {
                let w = bw.map(|v| v as f64).unwrap_or(default_bw_hz(mode));
                let c = is_hz.map(|v| v as f64).filter(|_| nominal > 0.0).unwrap_or(nominal);
                (c - w / 2.0, c + w / 2.0)
            }
        };
        let (xa, xb) = (x_of(lo), x_of(hi));
        let (x_left, x_right) = (xa.min(xb), xa.max(xb));

        let resp = ui.interact(rect, ui.id().with(("filter_control", i)), egui::Sense::click_and_drag());

        // Which part is under the pointer (or was taken hold of)
        let grab_at = |x: f32| {
            if (x - x_left).abs() <= EDGE_GRAB_PX {
                if sign > 0.0 { PbGrab::Lo } else { PbGrab::Hi }
            } else if (x - x_right).abs() <= EDGE_GRAB_PX {
                if sign > 0.0 { PbGrab::Hi } else { PbGrab::Lo }
            } else {
                PbGrab::Mid
            }
        };
        if known {
            if let Some(p) = resp.hover_pos() {
                ctx.set_cursor_icon(match self.pb_drag[i].as_ref().map(|d| d.grab).unwrap_or(grab_at(p.x)) {
                    PbGrab::Mid if self.pb_drag[i].is_some() => egui::CursorIcon::Grabbing,
                    PbGrab::Mid => egui::CursorIcon::Grab,
                    _ => egui::CursorIcon::ResizeHorizontal,
                });
            }
        }

        // Send a passband to the radio: width (10 Hz steps) and centre, then read both back.
        // VFO B: the width only when it changed, the centre only when it moved (BSET).
        let send = |app: &mut Self, lo: f64, hi: f64| {
            let w = ((hi - lo) / 10.0).round().clamp(5.0, 999.0) as u32;
            let c = (((lo + hi) / 2.0) / 10.0).round().clamp(0.0, 999.0) as u32 * 10;
            if ib {
                let (old_w, old_c) = {
                    let mut st = app.rig_state.lock().unwrap();
                    let old = (st.bw_b_hz, st.center_b_hz);
                    st.bw_b_hz = Some(w * 10);
                    if nominal > 0.0 {
                        st.center_b_hz = Some(c);
                    }
                    old
                };
                if old_w != Some(w * 10) {
                    app.send_cat(&format!("BW${:04};BW$;", w));
                }
                if nominal > 0.0 && old_c != Some(c) {
                    app.bset_run(&format!("IS {:04};IS;", c));
                }
            } else {
                {
                    let mut st = app.rig_state.lock().unwrap();
                    st.bw_hz = Some(w * 10);
                    if nominal > 0.0 {
                        st.center_hz = Some(c);
                    }
                }
                if nominal > 0.0 {
                    app.send_cat(&format!("BW{:04};IS {:04};BW;IS;", w, c));
                } else {
                    app.send_cat(&format!("BW{:04};BW;", w));
                }
            }
            app.pb_last_send = Instant::now();
        };

        if known {
            if resp.drag_started() {
                if let Some(p) = resp.interact_pointer_pos() {
                    let mut grab = grab_at(p.x);
                    if nominal <= 0.0 && grab == PbGrab::Mid {
                        grab = if p.x < rect.center().x { PbGrab::Lo } else { PbGrab::Hi };
                    }
                    self.pb_drag[i] = Some(PbDrag { grab, x0: p.x, lo0: lo, hi0: hi, lo, hi });
                }
            }
            if let Some(mut d) = self.pb_drag[i].take() {
                if resp.dragged() {
                    if let Some(p) = resp.interact_pointer_pos() {
                        let dhz = sign * (p.x - d.x0) as f64 * hz_per_px;
                        match d.grab {
                            PbGrab::Mid => (d.lo, d.hi) = (d.lo0 + dhz, d.hi0 + dhz),
                            PbGrab::Lo => d.lo = (d.lo0 + dhz).min(d.hi0 - MIN_BW),
                            PbGrab::Hi => d.hi = (d.hi0 + dhz).max(d.lo0 + MIN_BW),
                        }
                        // AM / FM: the passband stays centred, so an edge sets the width
                        if nominal <= 0.0 {
                            let half = match d.grab {
                                PbGrab::Lo => -d.lo,
                                _ => d.hi,
                            }
                            .max(MIN_BW / 2.0);
                            (d.lo, d.hi) = (-half, half);
                        }
                        if self.pb_last_send.elapsed() >= Duration::from_millis(80) {
                            send(self, d.lo, d.hi);
                        }
                    }
                    self.pb_drag[i] = Some(d);
                } else {
                    // Released: send the final passband exactly
                    send(self, d.lo, d.hi);
                }
            }

            if resp.double_clicked() && nominal > 0.0 {
                self.pb_drag[i] = None;
                if ib {
                    self.bset_run("IS 9999;IS;");
                } else {
                    self.send_cat("IS 9999;IS;");
                }
            }

            // Wheel: up wider, down narrower (50 Hz a notch), around the same centre
            if resp.hovered() && self.pb_drag[i].is_none() {
                if ib {
                    let notches = wheel_notches(ctx);
                    if notches != 0 {
                        if let Some(cur) = bw {
                            let new = (cur as i64 + notches * 50).clamp(50, 9990) as u32;
                            self.rig_state.lock().unwrap().bw_b_hz = Some(new);
                            self.send_cat(&format!("BW${:04};BW$;", new / 10));
                        }
                    }
                } else {
                    let was = self.filter_adjust_shift;
                    self.filter_adjust_shift = false;
                    self.wheel_filter(ctx, bw, is_hz);
                    self.filter_adjust_shift = was;
                }
            }
        } else if resp.clicked() {
            if ib {
                self.read_filter_b();
            } else {
                self.send_cat(comms::PASSBAND_QUERY);
            }
        }

        // Draw: a track with a tick at the unshifted centre, and the passband on it
        let painter = ui.painter_at(rect.expand(1.0));
        let (track, tick, text) = if dark {
            (egui::Color32::from_gray(34), egui::Color32::from_gray(90), egui::Color32::from_gray(225))
        } else {
            (egui::Color32::from_gray(222), egui::Color32::from_gray(150), egui::Color32::from_gray(25))
        };
        let colour = if ib {
            egui::Color32::from_rgb(255, 80, 255)
        } else {
            egui::Color32::from_rgb(80, 225, 130)
        };
        painter.rect_filled(rect, 4.0, track);
        let tx = x_of(axis_mid);
        painter.vline(tx, rect.shrink(3.0).y_range(), egui::Stroke::new(1.0_f32, tick));
        if !known {
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "Filter: not read yet (click to read)",
                egui::FontId::proportional(11.0),
                tick,
            );
            return;
        }
        let band = egui::Rect::from_x_y_ranges(
            x_left.max(rect.left())..=x_right.min(rect.right()).max(x_left.max(rect.left()) + 2.0),
            rect.shrink2(egui::vec2(0.0, 3.0)).y_range(),
        );
        let active = resp.hovered() || self.pb_drag[i].is_some();
        painter.rect_filled(band, 3.0, colour.gamma_multiply(if active { 0.55 } else { 0.4 }));
        painter.rect_stroke(band, 3.0, egui::Stroke::new(1.0_f32, colour.gamma_multiply(0.9)));

        // The width, in the bar when it fits, otherwise beside it
        let label = format!("{:.2} kHz", (hi - lo) / 1000.0);
        let galley = painter.layout_no_wrap(label, egui::FontId::proportional(11.0), text);
        let pos = if galley.size().x + 6.0 <= band.width() {
            band.center()
        } else if band.right() + galley.size().x + 6.0 <= rect.right() {
            egui::pos2(band.right() + 4.0 + galley.size().x / 2.0, band.center().y)
        } else {
            egui::pos2(band.left() - 4.0 - galley.size().x / 2.0, band.center().y)
        };
        painter.galley(pos - galley.size() / 2.0, galley, text);

        // VFO B: show when the radio is in BSET for it
        if ib && self.bset_job.is_some() {
            painter.text(
                egui::pos2(rect.right() - 4.0, rect.center().y),
                egui::Align2::RIGHT_CENTER,
                "BSET",
                egui::FontId::proportional(10.0),
                egui::Color32::from_rgb(255, 190, 60),
            );
        }

        resp.on_hover_text(format!(
            "{}: {:.2} kHz wide{}\n\
             Drag the middle to shift it, drag an edge to move that edge.\n\
             Wheel: up wider, down narrower. Double-click to re-centre.{}",
            if ib { "VFO B filter" } else { "Filter" },
            (hi - lo) / 1000.0,
            if nominal > 0.0 {
                format!(", centred at {:.2} kHz audio", (lo + hi) / 2000.0)
            } else {
                String::new()
            },
            if ib {
                "\nThe shift is set through BSET, which the radio leaves a moment after the last change."
            } else {
                ""
            }
        ));
    }

    fn apply_theme(ctx: &egui::Context, dark_mode: bool) {
        widgets::set_dark(dark_mode);
        if dark_mode {
            let mut visuals = egui::Visuals::dark();
            visuals.panel_fill = egui::Color32::from_rgb(24, 26, 30);
            visuals.window_fill = egui::Color32::from_rgb(24, 26, 30);
            visuals.widgets.inactive.bg_fill = egui::Color32::from_rgb(44, 48, 56);
            visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(62, 68, 80);
            visuals.widgets.active.bg_fill = egui::Color32::from_rgb(0, 120, 215);
            // (egui's own text is a mid gray)
            visuals.widgets.noninteractive.fg_stroke.color = egui::Color32::from_gray(212);
            visuals.widgets.inactive.fg_stroke.color = egui::Color32::from_gray(222);
            ctx.set_visuals(visuals);
        } else {
            let mut visuals = egui::Visuals::light();
            visuals.panel_fill = egui::Color32::from_rgb(240, 243, 247);
            visuals.widgets.inactive.bg_fill = egui::Color32::from_rgb(222, 226, 233);
            visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(202, 209, 220);
            visuals.widgets.noninteractive.fg_stroke.color = egui::Color32::from_gray(38);
            visuals.hyperlink_color = egui::Color32::from_rgb(0, 90, 170);
            visuals.widgets.inactive.fg_stroke.color = egui::Color32::from_gray(30);
            ctx.set_visuals(visuals);
        }
    }

    fn send_cat(&self, cmd: &str) {
        let _ = self.serial_tx.send(SerialCmd::Write(cmd.to_string()));
    }

    /// Never leave the transmitter keyed: if TUNE is on, drop back to receive.
    fn stop_tune_if_active(&mut self) {
        if self.ana.stage != AnaStage::Idle {
            self.ana.live.cancel();
            let t0 = Instant::now();
            while self.ana.live.is_running() && self.ana.stage == AnaStage::Sweep && t0.elapsed() < Duration::from_secs(4) {
                thread::sleep(Duration::from_millis(20));
            }
            self.ana_frame();
        }
        if self.tune_on {
            self.link.set_key(None);
            self.send_cat("RX;");
            self.tune_on = false;
            self.tune_seen_tx = false;
            // give the serial thread a moment to write it before it is shut down (on a Yaesu,
            // to put the mode and power back too)
            let ms = if self.config.radio.is_yaesu() { 900 } else { 150 };
            thread::sleep(Duration::from_millis(ms));
        }
    }

    /// (band, mode) ids currently reported for a VFO.
    fn vfo_band_mode(&self, target: TuneTarget) -> (Option<u8>, Option<u8>) {
        match target {
            TuneTarget::A => (
                comms::band_id_of(&self.config.band),
                comms::mode_id_of(&self.config.mode),
            ),
            TuneTarget::B => (self.vfo_b_band, self.vfo_b_mode),
        }
    }

    /// "20 M  ·  USB" for the VFO cards and the pop-up.
    fn vfo_info_text(&self, target: TuneTarget) -> String {
        let (band, mode) = self.vfo_band_mode(target);
        format!(
            "{}  ·  {}",
            comms::band_name_of(band).unwrap_or("--"),
            self.config.radio.mode_label(comms::mode_name_of(mode).unwrap_or("--"))
        )
    }

    /// Send the changes chosen in the pop-up. Order matters on the K3: band first, then
    /// frequency, then mode (the K3 recalls the last mode used on a band when the band changes).
    fn apply_vfo_change(&self, target: TuneTarget, ch: &VfoChange) {
        let mut cmds: Vec<SerialCmd> = Vec::new();
        let mut settle = false;
        match target {
            TuneTarget::A => {
                // 2 m has no band code of its own: go there by frequency
                let vhf = ch.band.filter(|&b| comms::is_vhf(Some(b)));
                if let Some(b) = ch.band.filter(|_| vhf.is_none()) {
                    queue_cat(&mut cmds, &mut settle, format!("BN{:02};", b), true);
                }
                let vhf_hz = vhf.map(|b| self.rig_state.lock().unwrap().vhf_start_hz(b));
                if let Some(f) = ch.freq.or(vhf_hz) {
                    queue_cat(&mut cmds, &mut settle, format!("FA{:011};", f), true);
                }
                if let Some(m) = ch.mode {
                    queue_cat(&mut cmds, &mut settle, format!("MD{};", m), false);
                }
                queue_cat(&mut cmds, &mut settle, "FA;BN;MD;".to_string(), false);
            }
            TuneTarget::B => {
                // The K3 cannot set VFO B's band directly: it follows the frequency. A typed
                // frequency wins; otherwise a picked band moves B to a typical frequency in it.
                let freq = ch.freq.or(ch.band.map(comms::band_default_hz));
                if let Some(f) = freq {
                    queue_cat(&mut cmds, &mut settle, format!("FB{:011};", f), true);
                }
                if let Some(m) = ch.mode {
                    queue_cat(&mut cmds, &mut settle, format!("MD${};", m), false);
                }
                queue_cat(&mut cmds, &mut settle, "FB;BN$;MD$;".to_string(), false);
            }
        }
        for c in cmds {
            let _ = self.serial_tx.send(c);
        }
    }

    /// Pop-up for a VFO: type a frequency (kHz), pick a band and/or a mode. OK (or Enter) applies
    /// whatever was set, Cancel (or Esc) skips.
    fn show_freq_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dlg) = self.freq_dialog.take() else {
            return;
        };
        let mut action = DialogAction::Keep;
        let mut submit = false;
        let current_info = format!(
            "{}  ·  {}",
            comms::band_name_of(dlg.current_band).unwrap_or("--"),
            self.config.radio.mode_label(comms::mode_name_of(dlg.current_mode).unwrap_or("--"))
        );

        egui::Window::new(format!("{}: frequency, band and mode", dlg.target.label()))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(format!(
                    "Current: {} MHz   {}",
                    widgets::format_freq(dlg.current_hz),
                    current_info
                ));
                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    ui.label("Frequency:");
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut dlg.text)
                            .desired_width(120.0)
                            .hint_text("e.g. 14074.5"),
                    );
                    ui.label("kHz  (optional)");
                    if dlg.first_frame {
                        resp.request_focus();
                        dlg.first_frame = false;
                    }
                    if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        submit = true;
                    }
                });

                ui.add_space(8.0);
                ui.label(egui::RichText::new("Band").strong());
                let bands: Vec<(&str, u8)> = comms::all_bands()
                    .filter(|&(_, id)| id != comms::BAND_2M || self.config.has_2m)
                    .collect();
                for row in bands.chunks(6) {
                    ui.horizontal(|ui| {
                        for &(name, id) in row {
                            let active = dlg.pending_band == Some(id);
                            let resp = widgets::pill_button_w(
                                ui,
                                name,
                                active,
                                64.0,
                                "Click to select (click again to clear)\nDouble-click to apply now",
                            );
                            if resp.double_clicked() {
                                // Double-click = select + OK, for speed
                                dlg.pending_band = Some(id);
                                submit = true;
                            } else if resp.clicked() {
                                dlg.pending_band = if active { None } else { Some(id) };
                            }
                        }
                    });
                }
                if dlg.target == TuneTarget::B {
                    ui.label(
                        egui::RichText::new(
                            "VFO B's band follows its frequency: a band pick moves B to a typical \
                             frequency in that band unless you type one above.",
                        )
                        .small()
                        .dim(),
                    );
                }

                ui.add_space(8.0);
                ui.label(egui::RichText::new("Mode").strong());
                for row in comms::mode_list().chunks(4) {
                    ui.horizontal(|ui| {
                        for &(name, id) in row {
                            let active = dlg.pending_mode == Some(id);
                            let resp = widgets::pill_button_w(
                                ui,
                                self.config.radio.mode_label(name),
                                active,
                                64.0,
                                "Click to select (click again to clear)\nDouble-click to apply now",
                            );
                            if resp.double_clicked() {
                                // Double-click = select + OK, for speed
                                dlg.pending_mode = Some(id);
                                submit = true;
                            } else if resp.clicked() {
                                dlg.pending_mode = if active { None } else { Some(id) };
                            }
                        }
                    });
                }

                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new("Tip: double-click a band or mode to apply it right away.")
                        .small()
                        .dim(),
                );

                if let Some(err) = &dlg.error {
                    ui.add_space(4.0);
                    ui.colored_label(widgets::readable(egui::Color32::from_rgb(230, 70, 70)), err);
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("   OK   ").clicked() {
                        submit = true;
                    }
                    if ui.button(" Cancel ").clicked() {
                        action = DialogAction::Cancel;
                    }
                });
                if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    action = DialogAction::Cancel;
                }
            });

        if submit {
            let typed = dlg.text.trim().to_string();
            let freq = if typed.is_empty() {
                Ok(None)
            } else {
                {
                    let st = self.rig_state.lock().unwrap();
                    parse_khz(&typed, |hz| st.can_tune(hz)).map(Some)
                }
            };
            match freq {
                Ok(f) => {
                    if f.is_none() && dlg.pending_band.is_none() && dlg.pending_mode.is_none() {
                        action = DialogAction::Cancel; // nothing was set
                    } else {
                        action = DialogAction::Apply(VfoChange {
                            freq: f,
                            band: dlg.pending_band,
                            mode: dlg.pending_mode,
                        });
                    }
                }
                Err(msg) => dlg.error = Some(msg),
            }
        }

        match action {
            DialogAction::Apply(change) => self.apply_vfo_change(dlg.target, &change),
            DialogAction::Cancel => {}
            DialogAction::Keep => self.freq_dialog = Some(dlg),
        }
    }

    /// Sideband offset for the VFO the mouse is tuning: -1.5 kHz for USB/DATA, +1.5 kHz for
    /// LSB/DATA-R, 0 otherwise. VFO B uses its own mode; VFO A and the markers use VFO A's.
    fn mode_offset_hz(&self) -> i64 {
        let mode_name: &str =
            if self.active_marker == ActiveMarker::None && self.tune_target == TuneTarget::B {
                comms::mode_name_of(self.vfo_b_mode).unwrap_or("")
            } else {
                self.config.mode.as_str()
            };
        match mode_name {
            "USB" | "DATA" => -1_500,
            "LSB" | "DATA-R" => 1_500,
            _ => 0, // CW, CW-R, AM, FM
        }
    }

    /// Mouse wheel over a VFO card.
    ///
    /// Over a digit (`step` = that digit's place value in Hz), each wheel notch moves the
    /// VFO by that step with an exact FA/FB set; elsewhere on the card it falls back to one
    /// K3 tuning step. Quick notches build on the last frequency sent rather than waiting
    /// for the rig to report back, so none are lost when spinning fast.
    fn wheel_tune_vfo(
        &mut self,
        ctx: &egui::Context,
        target: TuneTarget,
        current: i64,
        step: Option<i64>,
    ) {
        if self.vfo_locked(target) {
            return;
        }
        let notches = wheel_notches(ctx);
        if notches == 0 {
            return;
        }
        let Some(step) = step else {
            match (target, notches > 0) {
                (TuneTarget::A, true) => self.send_cat("UP3;FA;"),
                (TuneTarget::A, false) => self.send_cat("DN3;FA;"),
                (TuneTarget::B, true) => self.send_cat("UPB3;FB;"),
                (TuneTarget::B, false) => self.send_cat("DNB3;FB;"),
            }
            return;
        };
        let base = match self.wheel_pending {
            Some((t, f, when)) if t == target && when.elapsed() < Duration::from_millis(600) => f,
            _ => current,
        };
        let new = (base + notches * step).clamp(0, 999_999_999);
        // Never from one side of 100 MHz to the other: that digit is not a tuning step
        if (new >= 100_000_000) != (base >= 100_000_000) {
            return;
        }
        self.wheel_pending = Some((target, new, Instant::now()));
        // Show the new frequency at once; the FA;/FB; read-back confirms it
        {
            let mut st = self.rig_state.lock().unwrap();
            match target {
                TuneTarget::A => st.frequency = new,
                TuneTarget::B => st.frequency_b = new,
            }
        }
        match target {
            TuneTarget::A => self.send_cat(&format!("FA{:011};FA;", new)),
            TuneTarget::B => self.send_cat(&format!("FB{:011};FB;", new)),
        }
    }

    /// Mic input: LINE IN or the mic, through the radio's menu. The radio does not report
    /// it here, so the button shows what was sent.
    ///   K3: MIC+LIN off, then MIC SEL stepped to the end of its list.
    ///   KX3: LINE turns MICBIAS (menu 135, bit 4) and the mic's PTT (MIC BTN, menu 082,
    ///   bit 0) off; MIC turns both on. MP sets only the entry's own bits, but MIC BTN's
    ///   own bits include its UP/DN buttons (bit 2), which this leaves off.
    fn set_mic_line_in(&mut self, line_in: bool) {
        if self.config.remote_on {
            return self.link.set_note("MIC / LINE is set at the base");
        }
        self.send_cat(match (self.config.radio, line_in) {
            (Radio::K3, true) => "MN015;MP000;MN053;UP;UP;UP;MN255;MG;",
            (Radio::K3, false) => "MN015;MP000;MN053;DN;DN;DN;MN255;MG;",
            (Radio::KX3, true) => "MN135;MP000;MN082;MP000;MN255;MG;",
            (Radio::KX3, false) => "MN135;MP016;MN082;MP001;MN255;MG;",
            (Radio::FT710 | Radio::FT891, _) => return, // (no such button)
        });
        self.config.mic_line_in = Some(line_in);
        self.level_pending[Level::Mic as usize] = None;
        self.config.save();
    }

    /// NR, NB and NTCH toggles, lit from the radio's own readings (read on connecting, on
    /// every band / mode change, and after each click). NB is set directly (NB0 / NB1); NR
    /// and NTCH press the radio's button (K3: tap NR / NTCH; KX3: hold PRE / APF) and are
    /// read back with DS (see comms::NR_NTCH_QUERY).
    fn noise_buttons(&mut self, ui: &mut egui::Ui) {
        let sw = self.config.radio.switches();
        let (nr, nb, ntch, dual_pb) = {
            let st = self.rig_state.lock().unwrap();
            (st.nr, st.nb, st.ntch, st.dual_pb)
        };

        if widgets::pill_button(ui, "NR", nr == Some(true), "Noise reduction on/off").clicked() {
            self.rig_state.lock().unwrap().nr = Some(nr != Some(true));
            self.send_cat(sw.nr);
            self.send_cat(comms::NR_NTCH_QUERY);
        }

        if widgets::pill_button(ui, "NB", nb == Some(true), "Noise blanker on/off").clicked() {
            let on = nb != Some(true);
            self.rig_state.lock().unwrap().nb = Some(on);
            self.send_cat(if on { "NB1;NB;" } else { "NB0;NB;" });
        }

        // In CW: XFIL (K3) or APF (the others) in NTCH's place, as an on/off for DUAL PB
        // (XFIL held at the K3) or APF (tapped at the KX3), lit from the radio's own reading (IC byte c bit 5)
        let peak = self.cw_decode_mode();
        if peak {
            let kx3 = self.config.radio != Radio::K3;
            if widgets::pill_button(
                ui,
                if kx3 { "APF" } else { "XFIL" },
                dual_pb == Some(true),
                if kx3 {
                    "APF on/off: the radio's CW audio peaking filter. Lit while it is on."
                } else {
                    "DUAL PB on/off (holds XFIL on the K3): the CW dual passband filter. Lit while it is on."
                },
            )
            .clicked()
            {
                self.rig_state.lock().unwrap().dual_pb = Some(dual_pb != Some(true));
                self.send_cat(if kx3 { "SWT20;IC;" } else { "SWH29;IC;" });
                self.send_cat(comms::PASSBAND_QUERY);
            }
        } else if widgets::pill_button(
            ui,
            "NTCH",
            ntch == Some(true),
            "Notch on/off (lit for the auto or the manual notch)",
        )
        .clicked()
        {
            self.rig_state.lock().unwrap().ntch = Some(ntch != Some(true));
            self.send_cat(sw.ntch);
            self.send_cat(comms::NR_NTCH_QUERY);
        }

        // Yaesu: the attenuator, lit while it is on
        if let Some(model) = self.config.radio.yaesu() {
            let att = self.rig_state.lock().unwrap().front_end.map(|(_, att)| att);
            let name = att.map_or("ATT --", |a| crate::yaesu::attenuator_name(model, a));
            let tip = match model {
                crate::yaesu::Model::Ft710 => "Attenuator, as the radio has it. Click for the next of 18, 12, 6 dB, off.",
                crate::yaesu::Model::Ft891 => "Attenuator (12 dB), as the radio has it. Click to turn it on or off.",
            };
            if widgets::pill_button_w(ui, name, att > Some(0), ATT_W, tip).clicked() {
                self.send_cat("RA+;");
            }
        }
    }

    /// The width of the top row: the VFO cards and the buttons between and beside them.
    fn top_group_w(&self, gap: f32) -> f32 {
        // MIC, four centre columns (the 4th: PRE, ATT, power) and SPKRS on a K3; the KX3
        // has no SPKRS menu entry; a Yaesu has three centre columns (the FT-891 MIC / REAR too), and its
        // ATT and power readout under VFO B. The sound levels are in MIC's column.
        let pills = match self.config.radio {
            Radio::K3 => 6.0,
            Radio::KX3 => 5.0,
            Radio::FT891 => 4.0, // (MIC / REAR)
            Radio::FT710 => 4.0, // (GAIN, LVL, CMP)
        };
        2.0 * widgets::VFO_CARD_W + pills * widgets::PILL_W + (pills + 1.0) * gap
    }

    /// The line between the I/Q spectrum and waterfall: drag it up or down to share the
    /// height between them (saved). It sits over the tuning area, so it takes the drag
    /// only right at the line.
    fn iq_split_handle(&mut self, ui: &mut egui::Ui, rect: egui::Rect) {
        let frac = self
            .config
            .iq_spectrum_frac
            .clamp(iq::SPECTRUM_FRAC_MIN, iq::SPECTRUM_FRAC_MAX);
        let y = rect.top() + rect.height() * frac;
        let grab = egui::Rect::from_x_y_ranges(rect.x_range(), (y - 4.0)..=(y + 4.0));
        let resp = ui
            .interact(grab, ui.id().with("iq_split"), egui::Sense::click_and_drag())
            .on_hover_cursor(egui::CursorIcon::ResizeVertical)
            .on_hover_text("Drag to share the height between spectrum and waterfall. Double-click: back to the default.");
        if resp.hovered() || resp.dragged() {
            ui.painter().line_segment(
                [egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)],
                egui::Stroke::new(2.0_f32, egui::Color32::from_white_alpha(140)),
            );
        }
        if resp.dragged() {
            if let Some(p) = resp.interact_pointer_pos() {
                self.config.iq_spectrum_frac = ((p.y - rect.top()) / rect.height().max(1.0))
                    .clamp(iq::SPECTRUM_FRAC_MIN, iq::SPECTRUM_FRAC_MAX);
            }
        }
        if resp.double_clicked() {
            self.config.iq_spectrum_frac = iq::SPECTRUM_FRAC;
        }
        if resp.drag_stopped() || resp.double_clicked() {
            self.config.save();
        }
    }

    /// Earlier QSOs with the call in the log line (N3FJP's SEARCH), newest first, in a frame
    /// centred at the top of the spectrum. The call is searched for once it has stopped
    /// changing for a moment; the frame goes when the CALL box empties.
    fn call_history_frame(&mut self, ctx: &egui::Context) {
        const SETTLE: Duration = Duration::from_millis(400);
        if !(self.config.log_line_shown && self.n3fjp.is_connected()) {
            self.history_asked.clear();
            return;
        }
        let call = self.log_line.call();
        if call != self.history_seen.0 {
            self.history_seen = (call.clone(), Instant::now());
            self.history_closed.clear();
        }
        if call.len() < 3 {
            self.history_asked.clear();
            return;
        }
        if call != self.history_asked {
            if self.history_seen.1.elapsed() >= SETTLE {
                // More than are shown: N3FJP gives them in log order, not by date
                self.n3fjp.search_history(&call, CALL_HISTORY_ASK);
                self.history_asked = call.clone();
            } else {
                ctx.request_repaint_after(SETTLE);
            }
            return;
        }
        if self.history_closed == call {
            return;
        }
        let Some(h) = self.n3fjp.history().filter(|h| h.call == call && !h.qsos.is_empty()) else {
            return;
        };
        let Some(area) = self.central_rect else { return };

        let dark = self.config.dark_mode;
        let accent = if dark {
            egui::Color32::from_rgb(110, 200, 255)
        } else {
            egui::Color32::from_rgb(0, 90, 160)
        };
        // Newest first, by date then time ("2026/11/29", "03:03" or "19:59:40")
        let mut qsos = h.qsos.clone();
        qsos.sort_by(|a, b| (&b.date, &b.time).cmp(&(&a.date, &a.time)));
        let total = qsos.len();
        qsos.truncate(CALL_HISTORY_MAX);
        let title = if total > CALL_HISTORY_MAX {
            let of = if total >= CALL_HISTORY_ASK {
                format!("{}+", total)
            } else {
                total.to_string()
            };
            format!("Worked before: {}  (latest {} of {})", h.call, qsos.len(), of)
        } else {
            format!(
                "Worked before: {}  ({} QSO{})",
                h.call,
                total,
                if total == 1 { "" } else { "s" }
            )
        };
        const X: f32 = 24.0;
        let frame = egui::Area::new(egui::Id::new("call_history"))
            .order(egui::Order::Foreground)
            // Clicks go through to the spectrum underneath
            .interactable(false)
            // Centred at the top of the spectrum
            .pivot(egui::Align2::CENTER_TOP)
            .fixed_pos(area.center_top() + egui::vec2(0.0, 26.0))
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style())
                    .fill(ui.visuals().panel_fill.gamma_multiply(0.93))
                    .inner_margin(egui::Margin::symmetric(10.0, 6.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(title).size(15.0).strong().color(widgets::readable(accent)));
                            ui.add_space(X);
                        });
                        ui.add_space(2.0);
                        egui::Grid::new("call_history_grid")
                            .num_columns(5)
                            .spacing([16.0, 2.0])
                            .striped(true)
                            .show(ui, |ui| {
                                for head in ["Call", "Date", "UTC", "Band", "Mode"] {
                                    ui.label(egui::RichText::new(head).small().dim());
                                }
                                ui.end_row();
                                let cell = |ui: &mut egui::Ui, t: &str| {
                                    ui.label(egui::RichText::new(t).monospace().size(14.0));
                                };
                                for q in &qsos {
                                    cell(ui, &q.call);
                                    cell(ui, &q.date);
                                    // "19:59:40" -> "19:59"
                                    cell(ui, q.time.get(..5).unwrap_or(&q.time));
                                    let band = if !q.band.is_empty()
                                        && q.band.chars().all(|c| c.is_ascii_digit() || c == '.')
                                    {
                                        format!("{}m", q.band)
                                    } else {
                                        q.band.clone()
                                    };
                                    cell(ui, &band);
                                    cell(ui, &q.mode);
                                    ui.end_row();
                                }
                            });
                    });
            });
        // The X that closes it, for this call; the log line keeps what it has
        let corner = frame.response.rect.right_top() + egui::vec2(-X - 3.0, 3.0);
        egui::Area::new(egui::Id::new("call_history_x"))
            .order(egui::Order::Foreground)
            .fixed_pos(corner)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(egui::Vec2::splat(X), egui::Sense::click());
                let color = if resp.hovered() {
                    ui.painter().rect_filled(rect, 4.0, egui::Color32::from_rgb(200, 50, 50));
                    egui::Color32::WHITE
                } else {
                    widgets::dim()
                };
                let c = egui::Rect::from_center_size(rect.center(), egui::Vec2::splat(9.0));
                for ends in [[c.left_top(), c.right_bottom()], [c.right_top(), c.left_bottom()]] {
                    ui.painter().line_segment(ends, egui::Stroke::new(1.8_f32, color));
                }
                if resp.on_hover_text("Close this list. The log line stays as it is.").clicked() {
                    self.history_closed = call.clone();
                }
            });
    }

    /// The bearing N3FJP looked up for the call being logged: (call, degrees).
    fn n3fjp_bearing(&self) -> Option<(String, u32)> {
        if !self.n3fjp.is_connected() {
            return None;
        }
        let l = self.n3fjp.lookup()?;
        // The leading number, e.g. "47", "47.3" or "47 deg"
        let num: String = l
            .bearing
            .trim()
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        let deg = num.parse::<f32>().ok()?;
        Some((l.call, (deg.round() as u32) % 360))
    }

    /// VFO A's band, from its frequency (else the radio's BN, else the last band known).
    fn rotator_band(&self) -> Option<u8> {
        self.rig_state
            .lock()
            .ok()
            .filter(|st| st.connected)
            .and_then(|st| rigctl::band_of_hz(st.frequency).or(st.band_a))
            .or_else(|| comms::band_id_of(&self.config.band))
    }

    /// VFO A is on a band ticked for the rotator in Setup.
    fn rotator_band_ok(&self) -> bool {
        self.rotator_band()
            .is_some_and(|b| self.config.rotator_bands.contains(&b))
    }

    /// Show the compass: on the rotator's bands, and on any other until a turn under way
    /// has ended, so that STOP stays in reach.
    fn rotator_shown(&self) -> bool {
        self.rotator.is_running()
    }

    /// Rotator: AUTO turns to each new bearing N3FJP looks up; the compass, with
    /// AUTO/MAN, GO and STOP, is drawn in the space kept at the right edge. On a band not
    /// ticked for the rotator nothing turns, and the compass is greyed out (still lit while
    /// the antenna is turning, so STOP stays in reach).
    fn rotator_frame(&mut self, ctx: &egui::Context) {
        if !self.rotator.is_running() {
            return;
        }
        // Keep the needles moving while the rotator turns, and follow band changes
        ctx.request_repaint_after(Duration::from_millis(250));
        // (saved with the rest, at the end)
        if let Some(az) = self.rotator.azimuth() {
            self.config.rotator_last = self.rotator.overlap().map(|o| (az, o));
        }
        let band_ok = self.rotator_band_ok();
        let n3_bearing = self.n3fjp_bearing();
        // A clicked bearing holds until N3FJP looks up a new one
        if matches!(&self.rotator_click, Some((_, at)) if *at != n3_bearing) {
            self.rotator_click = None;
        }
        let bearing = match &self.rotator_click {
            Some((d, _)) => Some(("compass".to_string(), *d)),
            None => n3_bearing.clone(),
        };
        let may_turn = self.rotator_off_band.may_turn(band_ok, bearing.as_ref(), Instant::now());
        if self.config.rotator_auto && may_turn {
            if let Some(b) = bearing.clone() {
                if self.rotator_auto_sent.as_ref() != Some(&b) {
                    self.rotator.turn_to(b.1);
                    self.rotator_auto_sent = Some(b);
                }
            }
        }
        let Some(slot) = self.compass_slot else { return };

        let az = self.rotator.azimuth();
        // Green: where GO would turn (a clicked or N3FJP's bearing), else where the rotator
        // is going
        let target = bearing
            .as_ref()
            .map(|(_, d)| *d as f32)
            .or_else(|| self.rotator.target());
        let status = format!(
            "{}\nAntenna, as PstRotatorAz gives it: {}{}\nBearing: {}\n{}",
            self.rotator.status(),
            self.rotator.azimuth_as_sent().map_or("nothing".to_string(), |a| format!("{}°", a)),
            match self.rotator.overlap() {
                Some(true) => ", in the overlap",
                None if self.rotator.azimuth().is_some() => ", in the overlap or not: known once it turns out of this quarter",
                _ => "",
            },
            match &bearing {
                Some((call, d)) => format!("{}° ({})", d, call),
                None => "none".to_string(),
            },
            self.rotator.last_sent().unwrap_or_else(|| "Nothing sent yet".to_string())
        );
        let dark = self.config.dark_mode;
        let grey = !band_ok && !self.rotator.is_moving();
        // The compass, headings and buttons sit in one frame, styled like the VFO cards
        let (frame_bg, frame_border) = if dark {
            (egui::Color32::from_rgb(31, 34, 40), egui::Color32::from_rgb(56, 61, 71))
        } else {
            (egui::Color32::from_rgb(252, 253, 255), egui::Color32::from_rgb(198, 205, 216))
        };
        if self.config.rotator_meter {
            self.rotator_meter(ctx, slot, az, target, &bearing, &n3_bearing, band_ok, grey, &status);
            return;
        }
        egui::Area::new(egui::Id::new("rotator_compass"))
            .order(egui::Order::Foreground)
            .fixed_pos(slot.min)
            .show(ctx, |ui| {
                if grey {
                    ui.disable();
                }
                egui::Frame::none()
                    .fill(frame_bg)
                    .stroke(egui::Stroke::new(1.0_f32, frame_border))
                    .rounding(8.0)
                    .inner_margin(egui::Margin::same(COMPASS_PAD))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(6.0, 3.0);
                            let (rect, resp) =
                                ui.allocate_exact_size(egui::vec2(COMPASS_D, COMPASS_D), egui::Sense::click());
                            rotator::paint_compass(ui.painter(), rect, dark, az, target);
                            // The bearing under the mouse: 0 = N, clockwise
                            let under = resp.hover_pos().and_then(|p| {
                                let v = p - rect.center();
                                (v.length() > 4.0).then(|| {
                                    (v.x.atan2(-v.y).to_degrees().rem_euclid(360.0).round() as u32) % 360
                                })
                            });
                            if let Some(d) = under {
                                let a = (d as f32).to_radians();
                                let r = COMPASS_D / 2.0 - 1.0;
                                ui.painter().line_segment(
                                    [rect.center(), rect.center() + egui::vec2(a.sin(), -a.cos()) * r * 0.9],
                                    egui::Stroke::new(1.0_f32, rotator::TARGET.gamma_multiply(0.5)),
                                );
                            }
                            let clicked = resp.clicked();
                            let right = resp.secondary_clicked();
                            resp.on_hover_text(format!(
                                "{}Click to set the bearing (GO turns to it; AUTO turns at once). \
                                 Right-click: back to N3FJP's bearing.\n\
                                 Orange: antenna heading. Green: the bearing to turn to \
                                 (or the rotator's target).\n{}",
                                under.map_or(String::new(), |d| format!("{:03}°\n", d)),
                                status
                            ));
                            self.rotator_clicked(under.filter(|_| clicked && band_ok), right, &n3_bearing);

                            ui.allocate_ui_with_layout(
                                egui::vec2(COMPASS_NUM_W, COMPASS_D),
                                egui::Layout::top_down(egui::Align::Min),
                                |ui| {
                                    ui.set_width(COMPASS_NUM_W);
                                    ui.add_space(COMPASS_D / 2.0 - 30.0);
                                    ui.label(
                                        egui::RichText::new(rotator::fmt_heading(az))
                                            .monospace()
                                            .size(15.0)
                                            .color(widgets::readable(rotator::ACTUAL)),
                                    )
                                    .on_hover_text("Antenna heading");
                                    ui.label(
                                        egui::RichText::new(rotator::fmt_heading(target))
                                            .monospace()
                                            .size(15.0)
                                            .color(widgets::readable(rotator::TARGET)),
                                    )
                                    .on_hover_text("Bearing to turn to");
                                    if az.is_none() {
                                        ui.label(egui::RichText::new("no data").small().dim())
                                            .on_hover_text(&status);
                                    } else if self.rotator.in_overlap() {
                                        let amber = widgets::readable(egui::Color32::from_rgb(255, 190, 40));
                                        ui.label(egui::RichText::new("OVLP").small().color(amber))
                                            .on_hover_text("Overlap: past the full circle");
                                    }
                                },
                            );

                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 3.0;
                                let auto = self.config.rotator_auto;
                                if widgets::pill_button(
                                    ui,
                                    if auto { "AUTO" } else { "MAN" },
                                    auto,
                                    "AUTO: turn to each new bearing N3FJP looks up.\n\
                                     MAN: turn only on GO.",
                                )
                                .clicked()
                                {
                                    self.rotator_auto_toggled(&bearing);
                                }
                                let go = ui.add_enabled_ui(band_ok && bearing.is_some(), |ui| {
                                    widgets::pill_button(
                                        ui,
                                        "GO",
                                        false,
                                        &match &bearing {
                                            Some((call, d)) => format!("Turn to {}° ({})", d, call),
                                            None => "No bearing yet: look up a call in N3FJP".to_string(),
                                        },
                                    )
                                });
                                if go.inner.clicked() {
                                    if let Some((_, d)) = &bearing {
                                        self.rotator.turn_to(*d);
                                    }
                                }
                                if widgets::pill_button_colored(
                                    ui,
                                    "STOP",
                                    true,
                                    egui::Color32::from_rgb(200, 50, 50),
                                    "Stop the rotator",
                                )
                                .clicked()
                                {
                                    self.rotator.stop_rotor();
                                }
                            });
                        });
                    })
                    .response
                    .on_disabled_hover_text("The rotator is not used on this band (Setup > Rotator: bands).");
            });
    }

    /// The menu row's View menu, with the twin meters
    fn view_menu(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if ui.checkbox(&mut self.config.stay_on_top, "Stay on Top").changed() {
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(if self.config.stay_on_top {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            }));
            self.config.save();
        }
        let mut dark = self.config.dark_mode;
        ui.radio_value(&mut dark, true, "Dark");
        ui.radio_value(&mut dark, false, "Light");
        if dark != self.config.dark_mode {
            self.config.dark_mode = dark;
            Self::apply_theme(ctx, dark);
            self.config.save();
        }
    }

    /// A click on the compass or the meter at `at`, or a right click
    fn rotator_clicked(&mut self, at: Option<u32>, right: bool, n3_bearing: &Option<(String, u32)>) {
        if let Some(d) = at {
            self.rotator_click = Some((d, n3_bearing.clone()));
            if self.config.rotator_auto {
                self.rotator.turn_to(d);
                self.rotator_auto_sent = Some(("compass".to_string(), d));
            }
        }
        if right && self.rotator_click.take().is_some() {
            // Do not turn back to N3FJP's bearing on its own in AUTO
            self.rotator_auto_sent = n3_bearing.clone();
        }
    }

    fn rotator_auto_toggled(&mut self, bearing: &Option<(String, u32)>) {
        self.config.rotator_auto = !self.config.rotator_auto;
        // A bearing already showing is not turned to on switching to AUTO
        self.rotator_auto_sent = bearing.clone();
        self.rotator.manual_mode();
        self.config.save();
    }

    /// The rotator as a meter, the twin of the S-meter (twin.rs), in place of the compass
    #[allow(clippy::too_many_arguments)]
    fn rotator_meter(
        &mut self,
        ctx: &egui::Context,
        slot: egui::Rect,
        az: Option<f32>,
        target: Option<f32>,
        bearing: &Option<(String, u32)>,
        n3_bearing: &Option<(String, u32)>,
        band_ok: bool,
        grey: bool,
        status: &str,
    ) {
        let mid = if self.config.rotator_mid_south { 180.0 } else { 0.0 };
        // The needle glides to each new heading, but does not sweep across the whole scale
        // when the antenna passes its end
        self.rotator_needle = az.map(|a| {
            let to = twin::needle_place(a, mid, self.rotator_needle);
            match self.rotator_needle {
                Some(n) if (to - n).abs() < 0.5 && (to - n).abs() > 0.0005 => {
                    ctx.request_repaint();
                    n + (to - n) * (1.0 - (-ctx.input(|i| i.stable_dt).min(0.1) / 0.15).exp())
                }
                _ => to,
            }
        });
        let dark = self.config.dark_mode;
        egui::Area::new(egui::Id::new("rotator_meter"))
            .order(egui::Order::Foreground)
            .fixed_pos(slot.min)
            .show(ctx, |ui| {
                if grey {
                    ui.disable();
                }
                let (rect, resp) = ui.allocate_exact_size(twin::SIZE, egui::Sense::click());
                let under = resp.hover_pos().and_then(|p| twin::heading_at(rect, p, mid));
                let look = twin::Rotator {
                    needle: self.rotator_needle,
                    target,
                    under: under.map(|d| d as f32).filter(|_| !grey),
                    mid,
                    overlap: self.rotator.in_overlap(),
                };
                twin::paint_rotator(ui.painter(), rect, dark, &look, widgets::readable(rotator::TARGET));
                let (clicked, right) = (resp.clicked(), resp.secondary_clicked());
                resp.on_hover_text(format!(
                    "{}Click the scale to set the bearing (GO turns to it; AUTO turns at once). \
                     Right-click: back to N3FJP's bearing.\n\
                     Needle: antenna heading. Green: the bearing to turn to \
                     (or the rotator's target).\n{}",
                    under.map_or(String::new(), |d| format!("{:03}°\n", d)),
                    status
                ))
                .on_disabled_hover_text("The rotator is not used on this band (Setup > Rotator: bands).");
                self.rotator_clicked(under.filter(|_| clicked && band_ok), right, n3_bearing);

                // The band: headings, then the buttons at its right
                let band = twin::band(rect);
                let mut row = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(band.shrink2(egui::vec2(7.0, 5.0)))
                        .layout(egui::Layout::right_to_left(egui::Align::Center)),
                );
                let ui = &mut row;
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.spacing_mut().button_padding.x = 2.0;
                let button = |ui: &mut egui::Ui, text: &str, fill: Option<egui::Color32>, tip: String| {
                    let mut t = egui::RichText::new(text).strong().size(11.5);
                    if fill.is_some() {
                        t = t.color(egui::Color32::WHITE);
                    }
                    let mut b = egui::Button::new(t).rounding(5.0);
                    if let Some(f) = fill {
                        b = b.fill(f);
                    }
                    ui.add_sized(egui::vec2(38.0, 21.0), b).on_hover_text(tip).clicked()
                };
                // STOP is red while there is something to stop
                let red = self.rotator.is_moving().then(|| egui::Color32::from_rgb(200, 50, 50));
                if button(ui, "STOP", red, "Stop the rotator".into()) {
                    self.rotator.stop_rotor();
                }
                let tip = match bearing {
                    Some((call, d)) => format!("Turn to {}° ({})", d, call),
                    None => "No bearing yet: look up a call in N3FJP, or click the scale".to_string(),
                };
                let go = ui.add_enabled_ui(band_ok && bearing.is_some(), |ui| button(ui, "GO", None, tip)).inner;
                if let (true, Some((_, d))) = (go, bearing) {
                    self.rotator.turn_to(*d);
                }
                let auto = self.config.rotator_auto;
                let tip = "AUTO: turn to each new bearing N3FJP looks up.\nMAN: turn only on GO.";
                if button(ui, if auto { "AUTO" } else { "MAN" }, auto.then_some(widgets::ACCENT), tip.into()) {
                    self.rotator_auto_toggled(bearing);
                }
                let mut left = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(band.shrink2(egui::vec2(10.0, 5.0)))
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                );
                left.spacing_mut().item_spacing.x = 5.0;
                for (v, size, color, tip) in [
                    (az, 15.0, twin::colors(dark).needle, "Antenna heading"),
                    (target, 12.0, widgets::readable(rotator::TARGET), "Bearing to turn to"),
                ] {
                    left.label(egui::RichText::new(rotator::fmt_heading(v)).monospace().size(size).color(color)).on_hover_text(tip);
                }
            });
    }

    /// Setup: PstRotatorAz (UDP) for the rotator compass
    fn rotator_setup(&mut self, ui: &mut egui::Ui) {
        ui.label(egui::RichText::new("Rotator: PstRotatorAz (UDP, optional)").strong());
        ui.label(
            egui::RichText::new(
                "A compass at the window's right edge shows the antenna heading, with AUTO/MAN, GO and STOP. \
                 In PstRotatorAz: Setup > UDP Control on; Communication > UDP Control Port: port \
                 12000 and IP = this computer (127.0.0.1 if the same one), or the network's \
                 broadcast address (e.g. 192.168.1.255) to use the compass from several \
                 computers. Its reports come back on port + 1, which must be free here.",
            )
            .small()
            .dim(),
        );
        let mut rot_on = self.rotator.is_running();
        if ui.checkbox(&mut rot_on, "Enable rotator compass").changed() {
            self.config.rotator_enabled = rot_on;
            if rot_on {
                self.start_rotator();
            } else {
                self.rotator.stop();
            }
            self.config.save();
        }
        let before = (self.config.rotator_meter, self.config.rotator_mid_south);
        ui.horizontal(|ui| {
            ui.label("Shown as:");
            ui.radio_value(&mut self.config.rotator_meter, false, "Compass");
            ui.radio_value(&mut self.config.rotator_meter, true, "Meter")
                .on_hover_text("A scale and needle that match the gauge at the left (menu row > Gauge)");
        });
        if self.config.rotator_meter {
            ui.checkbox(&mut self.config.rotator_mid_south, "South at the top (middle of the scale)")
                .on_hover_text("Otherwise north is in the middle");
        }
        if before != (self.config.rotator_meter, self.config.rotator_mid_south) {
            self.rotator_needle = None;
            self.config.save();
        }
        let mut from = self.config.rotator_travel_from;
        ui.horizontal(|ui| {
            ui.label("Overlap (450° rotator), stop at:").on_hover_text(
                "Where it stops turning counter-clockwise. The last 90° clockwise repeat the first \
                 ones: OVERLAP lights there, told by the way the antenna turned.",
            );
            ui.selectable_value(&mut from, None, "None");
            ui.selectable_value(&mut from, Some(180), "South");
            ui.selectable_value(&mut from, Some(0), "North");
        });
        if from != self.config.rotator_travel_from {
            self.config.rotator_travel_from = from;
            self.config.rotator_last = None;
            self.rotator.set_travel(from.map(f32::from), None);
            self.config.save();
        }
        ui.label("Bands the rotator is used on:").on_hover_text(
            "On any other band the compass is hidden and nothing turns. If the antenna is \
             still turning when you change band, the compass stays until it stops.",
        );
        let mut bands_changed = false;
        ui.horizontal_wrapped(|ui| {
            // 40 M to 6 M, and 2 M
            for (name, id) in comms::all_bands().filter(|&(_, id)| id >= 3) {
                let mut on = self.config.rotator_bands.contains(&id);
                if ui.checkbox(&mut on, name.trim_end_matches(" M")).changed() {
                    self.config.rotator_bands.retain(|&b| b != id);
                    if on {
                        self.config.rotator_bands.push(id);
                        self.config.rotator_bands.sort_unstable();
                    }
                    bands_changed = true;
                }
            }
        });
        if bands_changed {
            self.config.save();
        }
        let mut rot_changed = false;
        ui.horizontal(|ui| {
            ui.label("PstRotatorAz host:");
            rot_changed |= ui
                .add(egui::TextEdit::singleline(&mut self.config.rotator_host).desired_width(110.0))
                .lost_focus();
            ui.label("UDP port:");
            rot_changed |= ui
                .add(egui::DragValue::new(&mut self.config.rotator_port).range(1..=65534))
                .changed();
        });
        if rot_changed {
            self.config.save();
            if self.rotator.is_running() {
                self.start_rotator();
            }
        }
        if self.rotator.is_running() {
            let ok = self.rotator.azimuth().is_some();
            let col = if ok {
                egui::Color32::from_rgb(60, 190, 110)
            } else {
                egui::Color32::from_rgb(230, 160, 40)
            };
            status_line(ui, col, &self.rotator.status());
            if let Some(sent) = self.rotator.last_sent() {
                ui.label(egui::RichText::new(sent).small().dim());
            }
        }
    }

    /// Speakers: 1 or 2 (CONFIG:SPKRS, stepped to the end of its list through the menu).
    fn set_two_speakers(&mut self, two: bool) {
        if self.config.remote_on {
            return self.link.set_note("SPKRS is set at the base");
        }
        self.send_cat(if two { "MN069;UP;MN255;" } else { "MN069;DN;MN255;" });
        self.config.two_speakers = Some(two);
        self.config.save();
    }

    fn vfo_locked(&self, target: TuneTarget) -> bool {
        match target {
            TuneTarget::A => self.lock_a,
            TuneTarget::B => self.lock_b,
        }
    }

    /// The mouse is set to tune a VFO (not a marker) that is locked.
    fn mouse_target_locked(&self) -> bool {
        self.active_marker == ActiveMarker::None && self.vfo_locked(self.tune_target)
    }

    /// Lock or unlock a VFO at the K3 (LK / LK$), showing the new state at once.
    fn toggle_lock(&mut self, target: TuneTarget) {
        let lock = !self.vfo_locked(target);
        {
            let mut st = self.rig_state.lock().unwrap();
            match target {
                TuneTarget::A => st.lock_a = lock,
                TuneTarget::B => st.lock_b = lock,
            }
        }
        match target {
            TuneTarget::A => self.lock_a = lock,
            TuneTarget::B => self.lock_b = lock,
        }
        let n = u8::from(lock);
        self.send_cat(&match target {
            TuneTarget::A => format!("LK{};LK;", n),
            TuneTarget::B => format!("LK${};LK$;", n),
        });
    }

    /// A spot's country and whether N3FJP's log needs it
    fn spot_country(&self, s: &spots::Spot) -> spots::Country {
        let alert = self.config.needed_alert;
        if alert == 0 || !self.n3fjp.is_connected() {
            return Default::default();
        }
        let n = self.n3fjp.needed();
        let (e, st) = n.call_status(&s.call, s.freq_hz, &spot_mode(s));
        spots::Country {
            name: e.map(|e| e.country).unwrap_or_default(),
            // (an N3FJP program that cannot be asked still says so of the spots it relays)
            mark: match st {
                Some(st) => needed::mark(alert, st),
                None => (n.unanswered() && s.n3_new).then_some(needed::Mark::New),
            },
            note: st.map_or("", |s| s.text()),
        }
    }

    /// A spot's mode name, the K3 mode to use for it and (DATA only) the DATA sub-mode.
    /// Digital modes go to USB instead of DATA when the user runs an external modem.
    fn spot_k3_mode(&self, spot: &spots::Spot) -> (String, Option<u8>, Option<u8>) {
        let mode = spot_mode(spot);
        let k3 = n3fjp::k3_mode(&mode, spot.freq_hz);
        if k3 == Some(6) {
            if self.config.spot_digital_usb {
                return (mode, Some(2), None);
            }
            let sub = n3fjp::k3_data_submode(&mode);
            return (mode, k3, sub);
        }
        (mode, k3, None)
    }

    /// Tune the mouse target to a spot. A VFO also takes the spot's mode (DATA sub-mode too,
    /// on VFO A); a marker only moves. Nothing happens if the target VFO is locked.
    fn tune_to_spot(&mut self, spot: &spots::Spot) {
        if self.mouse_target_locked() {
            return;
        }
        let hz = spot.freq_hz;
        let (_, k3_mode, data_sub) = self.spot_k3_mode(spot);
        if self.active_marker != ActiveMarker::None || k3_mode.is_none() {
            self.pan_tune(hz);
            return;
        }
        // Frequency first, then mode. After a band change the K3 recalls the band's last
        // mode, so give it a moment before setting the spot's.
        let target = self.tune_target;
        let old_hz = {
            let st = self.rig_state.lock().unwrap();
            match target {
                TuneTarget::A => st.frequency,
                TuneTarget::B => st.frequency_b,
            }
        };
        let band_change = rigctl::band_of_hz(old_hz) != rigctl::band_of_hz(hz);
        let mut cmds: Vec<SerialCmd> = Vec::new();
        let mut settle = false;
        queue_cat(&mut cmds, &mut settle, self.tune_cmd(hz), band_change);
        let m = k3_mode.unwrap_or(2);
        let mode_cmd = match target {
            TuneTarget::A => match data_sub {
                Some(dt) => format!("MD{};DT{};MD;DT;", m, dt),
                None => format!("MD{};MD;", m),
            },
            TuneTarget::B => format!("MD${};MD$;", m),
        };
        queue_cat(&mut cmds, &mut settle, mode_cmd, false);
        for c in cmds {
            let _ = self.serial_tx.send(c);
        }
    }

    /// I/Q display: the receive passband of each VFO in use, as (low Hz, high Hz, colour)
    /// for the spectrum's bars, like the P3's. The VFO being tuned always has one (it sits
    /// at the display centre); the other one too when it is in use -- split, or the K3's
    /// sub receiver on -- and on a different frequency. VFO A is green and VFO B violet, as
    /// on the VFO cards. The tuned VFO comes last, so it is drawn on top.
    fn passband_bars(&self, freq_a: i64, freq_b: i64) -> Vec<(f64, f64, egui::Color32)> {
        let (bw, is_hz, bw_b, is_b, pitch, split, sub_on) = {
            let st = self.rig_state.lock().unwrap();
            (st.bw_hz, st.center_hz, st.bw_b_hz, st.center_b_hz, st.cw_pitch_hz, st.is_split(), st.sub_on)
        };
        // VFO B's own filter (K3) when it has been read, otherwise VFO A's
        let (bw_b, is_b) = if self.config.radio == Radio::K3 && bw_b.is_some() {
            (bw_b, is_b.or(is_hz))
        } else {
            (bw, is_hz)
        };
        let vfo = |t: TuneTarget| match t {
            TuneTarget::A => (freq_a, self.vfo_band_mode(TuneTarget::A).1, egui::Color32::from_rgb(80, 225, 130), bw, is_hz),
            TuneTarget::B => (freq_b, self.vfo_b_mode, egui::Color32::from_rgb(255, 80, 255), bw_b, is_b),
        };
        let tuned = vfo(self.tune_target);
        let other = vfo(match self.tune_target {
            TuneTarget::A => TuneTarget::B,
            TuneTarget::B => TuneTarget::A,
        });
        let mut list = Vec::with_capacity(2);
        if (split || sub_on) && other.0 != tuned.0 {
            list.push(other);
        }
        list.push(tuned);
        list.into_iter()
            .map(|(dial, mode, col, bw, is_hz)| {
                let (lo, hi) = passband_edges(mode, bw, is_hz, pitch);
                (dial as f64 + lo, dial as f64 + hi, col)
            })
            .collect()
    }

    /// CAT command that makes the mouse target (marker or selected VFO) go to `freq`.
    /// The P3 is centred on VFO A, so offsets are relative to VFO A either way; only the
    /// thing being set differs.
    /// Click / drag / spot on the panadapter: tune the mouse target, or move the active
    /// marker (on the I/Q display the app keeps the markers itself).
    fn pan_tune(&mut self, freq: i64) {
        if self.config.iq_active() {
            match self.active_marker {
                ActiveMarker::A => return self.iq_mkr[0] = Some(freq),
                ActiveMarker::B => return self.iq_mkr[1] = Some(freq),
                ActiveMarker::None => {}
            }
        }
        let cmd = self.tune_cmd(freq);
        self.send_cat(&cmd);
    }

    fn tune_cmd(&self, freq: i64) -> String {
        let freq = if self.active_marker == ActiveMarker::None {
            freq + PANADAPTER_VFO_TUNE_CORRECTION_HZ
        } else {
            freq
        };
        match self.active_marker {
            ActiveMarker::A => format!("#MFA {:011};", freq),
            ActiveMarker::B => format!("#MFB {:011};", freq),
            ActiveMarker::None => match self.tune_target {
                TuneTarget::A => format!("FA{:011};FA;", freq),
                TuneTarget::B => format!("FB{:011};FB;", freq),
            },
        }
    }
}

/// N3FJP's Call box and (received) Name box, read for {CALL} and {NAME}.
const N3_CALL_BOX: &str = "TXTENTRYCALL";
const N3_NAME_BOX: &str = "TXTENTRYNAMER";
/// N3FJP's Serial Sent box (contest programs): gets the number sent for {NR}.
const N3_SERIAL_SENT_BOX: &str = "TXTENTRYSERIALNOS";

/// The CW row's text and buttons, relative to egui's small size.
const CW_BAR_SCALE: f32 = 1.625;
/// The CW decode line's text and buttons, relative to egui's normal size.
const CW_DECODE_SCALE: f32 = 1.3;
/// The decoded text gets this share of the room there is (Larry: he kept clearing it to have the
/// new text before his eyes)
const CW_DECODE_WIDTH: f32 = 0.6;

/// The rotator compass: 30% taller than the VFO cards plus the row under them (it hangs
/// over the menu row, and the spectrum starts below it).
const COMPASS_D: f32 = (widgets::VFO_CARD_H + 3.0 + widgets::PILL_H) * 1.3;
/// Earlier QSOs with the call to show over the spectrum, at most (the newest), out of
/// up to CALL_HISTORY_ASK asked of N3FJP.
const CALL_HISTORY_MAX: usize = 20;
const CALL_HISTORY_ASK: usize = 200;
/// Headings (actual / target) between the compass and its buttons.
const COMPASS_NUM_W: f32 = 50.0;
/// The narrowest the classic meter is drawn beside the top row
const CLASSIC_MIN_W: f32 = 160.0;
/// What the menu row gains, at least, by leaving out what it can (a little more than it does,
/// so it does not go back and forth)
const MENU_ROW_SAVES: f32 = 255.0;
/// Width of the Yaesu attenuator button ("ATT OFF")
const ATT_W: f32 = 70.0;
/// Width kept in the top row for the compass, its headings and buttons.
const COMPASS_SLOT_W: f32 =
    COMPASS_PAD + COMPASS_D + 6.0 + COMPASS_NUM_W + 6.0 + widgets::PILL_W + COMPASS_PAD;
/// Space between the compass frame's edge and what it holds.
const COMPASS_PAD: f32 = 5.0;

/// SPLIT across two bands is said once it has lasted this long
const SPLIT_SAID: Duration = Duration::from_millis(1000);

/// Wait this long for N3FJP's Call field before sending a {CALL} message with the last
/// call known.
const CW_CALL_WAIT: Duration = Duration::from_millis(600);

impl ElecraftP3App {
    /// VFO A is in a mode the K3 keys KY text in: CW / CW-REV, or DATA / DATA-REV (the
    /// K3 sends the text as RTTY or PSK31 there).
    fn cw_mode_ok(&self) -> bool {
        if self.config.remote_on && !self.remote_may_tx(false) {
            return false;
        }
        let mode = self.rig_state.lock().unwrap().mode_a;
        // (a Yaesu's keyer memories are CW only)
        matches!(mode, Some(3) | Some(7)) || (!self.config.radio.is_yaesu() && matches!(mode, Some(6) | Some(9)))
    }

    /// The input with the radio's received sound, for the CW decoder and for a remote.
    fn radio_sound_pick(&mut self, ui: &mut egui::Ui) {
        let was = self.config.cw_audio_in.clone();
        if self.iq_devices.is_empty() {
            self.iq_devices = iq::input_devices();
        }
        ui.horizontal(|ui| {
            let none = if self.config.radio.is_yaesu() {
                "None (no CW decode)"
            } else {
                "None (radio's own decoder)"
            };
            let shown = if self.config.cw_audio_in.is_empty() { none } else { &self.config.cw_audio_in }.to_string();
            egui::ComboBox::from_id_salt("radio_sound_combo")
                .width(190.0)
                .selected_text(fit_name(ui, &shown))
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.config.cw_audio_in, String::new(), none);
                    for d in &self.iq_devices {
                        ui.selectable_value(&mut self.config.cw_audio_in, d.clone(), d);
                    }
                })
                .response
                .on_hover_text(
                    "The sound input that carries the radio's received audio. FT-710: its USB cable \
                     brings one, usually called \"USB Audio CODEC\". Other radios: the input \
                     their data jack or line output is connected to. It is only listened to, and \
                     other programs (WSJT-X) can use it at the same time. A remote gets its sound \
                     from here too. With None, a K3 or KX3 \
                     shows the text of its own decoder.",
                );
            if ui.button("Rescan").clicked() {
                self.iq_devices = iq::input_devices();
            }
        });
        if was != self.config.cw_audio_in {
            self.config.save();
        }
    }

    /// Setup's rows for the CW decoder: the sound it listens to, and how loud that is.
    fn cw_decode_setup(&mut self, ui: &mut egui::Ui) {
        // The radio's sounds, picked here only (the remote uses them too)
        if !self.config.remote_on {
            ui.label("Sound from the radio:");
            self.radio_sound_pick(ui);
            ui.end_row();
            ui.label("Sound to the radio:");
            self.radio_out_pick(ui);
            ui.end_row();
            ui.label("Sound to this PC:");
            ui.horizontal(|ui| self.pc_speaker_pick(ui));
            ui.end_row();
            self.app_audio_setup(ui);
        }
        ui.label("CW decode:");
        // (vertical: in a Grid's cell a plain scope is laid out sideways, and never wraps)
        ui.vertical(|ui| {
            ui.set_max_width(280.0);
            let from = match (self.config.cw_audio_in.as_str(), self.config.radio.is_yaesu(), self.config.remote_on) {
                (_, _, true) => "from the shack PC".to_string(),
                ("", true, _) => "off: pick Sound from the radio, above".to_string(),
                ("", false, _) => "the radio's own decoder".to_string(),
                (d, ..) => format!("by ear, from {}", d),
            };
            ui.label(egui::RichText::new(from).dim())
                .on_hover_text("It listens to \"Sound from the radio\", above. With None, a K3 or KX3 shows its own decoder's text: turn on text decode (TEXT DEC) at the radio.");
        });
        ui.end_row();

        ui.label("");
        let st = self.cw_listener.status();
        let amber = egui::Color32::from_rgb(230, 150, 40);
        ui.vertical(|ui| {
            // Narrow: a long line here would widen the window
            ui.set_max_width(280.0);
            if self.config.cw_audio_in.is_empty() {
                // nothing to say
            } else if !self.cw_listener.is_running() {
                ui.label(
                    egui::RichText::new("Listens in CW with CW Decode on; the level shows here then")
                        .small()
                        .dim(),
                );
            } else if !st.ok {
                ui.label(egui::RichText::new(st.text).small().color(widgets::readable(amber)));
            } else {
                let db = st.heard.level_db;
                let (note, bad) = match db {
                    _ if db < -75.0 => (": no sound? Wrong input, or its level is at zero", true),
                    _ if db > -6.0 => (": too loud, turn the input's level down", true),
                    _ => (": good", false),
                };
                let text = egui::RichText::new(format!("Level {:.0} dBFS{}", db, note)).small();
                ui.label(if bad { text.color(widgets::readable(amber)) } else { text });
            }
        });
        ui.end_row();
    }

    /// VFO A is in CW or CW-REV: where the CW decode line and the decoder belong.
    fn cw_decode_mode(&self) -> bool {
        matches!(self.rig_state.lock().unwrap().mode_a, Some(3) | Some(7))
    }

    /// CW is decoded here, from the radio's audio: always for a Yaesu (it sends no decoded
    /// text), for an Elecraft once its sound input is chosen in Setup.
    fn cw_from_audio(&self) -> bool {
        self.config.radio.is_yaesu() || !self.config.cw_audio_in.is_empty()
    }

    /// Run a text decoder (the K3's, or ours) only in CW mode, and only when CW Decode is
    /// on: leaving CW turns it off (the K3's: TT0;, no more TB; polls) and clears the line;
    /// coming back turns it on again if it was on before.
    fn sync_cw_decode(&mut self, ctx: &egui::Context) {
        if self.config.remote_on {
            // The base decodes, and its text comes with the radio's state
            self.cw_listener.set(None, &self.rig_state, ctx);
            self.cw_decode_active.store(false, Ordering::SeqCst);
            return;
        }
        let on = (self.config.cw_decode_enabled || self.base_wants.cw_decode) && self.cw_decode_mode();
        let ours = self.cw_from_audio();
        let input = Some(self.config.cw_audio_in.as_str()).filter(|_| on && ours);
        self.cw_listener.set(input, &self.rig_state, ctx);
        if !self.cw_decode_mode() {
            let mut st = self.rig_state.lock().unwrap();
            if !st.cw_text.is_empty() {
                st.cw_text.clear();
            }
        }
        let want = on && !ours;
        if self.cw_decode_active.load(Ordering::SeqCst) == want {
            return;
        }
        self.cw_decode_active.store(want, Ordering::SeqCst);
        if want {
            // Drain stale text from the K3's buffer
            self.send_cat("TT0;TB;");
        } else {
            // Stop any unsolicited K3 text streaming
            self.send_cat("TT0;");
        }
    }

    /// Enter logs the QSO in N3FJP: when turned on, the link is up and no text box or
    /// dialog is taking the key. Any mode.
    fn enter_log_frame(&mut self, ctx: &egui::Context) {
        let enter = ctx.input(|i| i.key_pressed(egui::Key::Enter) && !i.modifiers.any());
        if enter && !self.log_line_took_key && self.log_keys_ok(ctx) && self.n3fjp.enter_qso() {
            self.log_note = Some(("Logging…".to_string(), true, Instant::now()));
        }
        if let Some(n) = self.n3fjp.take_enter_result() {
            if n > 0 {
                // N3FJP clears its boxes after logging: so does the log line (and the
                // bearing it looked up)
                self.log_line.reset();
                self.n3fjp.clear_lookup();
            }
            self.log_note = Some(if n > 0 {
                ("✔ Logged".to_string(), true, Instant::now())
            } else {
                ("Not logged: see N3FJP".to_string(), false, Instant::now())
            });
        }
    }

    /// Enter / Esc go to N3FJP: turned on, the link is up, and no text box or dialog
    /// is taking the key.
    fn log_keys_ok(&self, ctx: &egui::Context) -> bool {
        self.config.enter_logs
            && self.n3fjp.is_connected()
            && self.freq_dialog.is_none()
            && ctx.memory(|m| m.focused().is_none())
    }

    /// "Enter logs QSO" in the top bar, with the outcome of the last Enter beside it.
    fn enter_log_toggle(&mut self, ui: &mut egui::Ui, compact: bool) {
        let connected = self.n3fjp.is_connected();
        if let Some((note, ok, at)) = &self.log_note {
            if at.elapsed() < Duration::from_secs(4) {
                let col = if *ok {
                    egui::Color32::from_rgb(90, 200, 120)
                } else {
                    egui::Color32::from_rgb(230, 160, 40)
                };
                ui.label(egui::RichText::new(note.as_str()).small().color(widgets::readable(col)));
            }
        }
        let r = ui
            .add_enabled(
                connected,
                egui::Checkbox::new(
                    &mut self.config.enter_logs,
                    if compact { "Enter logs" } else { "Enter logs / Esc clears" },
                ),
            )
            .on_hover_text(
                "In this window (when no text box is being typed in):\n\
                 Enter logs the contact in N3FJP, as if Enter were pressed there.\n\
                 Esc clears N3FJP's entry without logging it. If CW is being sent, the \
                 first Esc stops the CW and the next one clears.\nAny mode.",
            )
            .on_disabled_hover_text("Needs the N3FJP link (Setup)");
        if r.changed() {
            self.config.save();
        }
    }

    fn cw_set_note(&mut self, note: &str) {
        self.cw_note = Some((note.to_string(), Instant::now()));
    }

    /// F1-F10 (`n` = 1..=10): send that message, filling in {MYCALL} and {CALL}. {CALL}
    /// comes from N3FJP's Call field when the link is up, else the last call known.
    fn fire_cw_macro(&mut self, n: usize) {
        let Some(m) = self.config.cw_macros.get(n.wrapping_sub(1)).cloned() else {
            return;
        };
        if m.text.trim().is_empty() {
            self.cw_set_note(&format!("F{} has no message (CW messages…)", n));
            return;
        }
        if self.config.remote_on && !self.remote_may_tx(true) {
            return;
        }
        if !self.cw_mode_ok() {
            self.cw_set_note("Messages are sent in CW or DATA mode");
            return;
        }
        // Never call anyone without saying who is calling
        if cw::needs_my_call(&m.text) && self.config.cw_my_call.trim().is_empty() {
            self.cw_set_note("Not sent: your call is not set");
            self.cw_settings_open = true;
            return;
        }
        if (cw::needs_call(&m.text) || cw::needs_name(&m.text)) && self.n3fjp.is_connected() {
            self.n3fjp.request_fields(&[N3_CALL_BOX, N3_NAME_BOX]);
            self.cw_waiting_call = Some((m.text, Instant::now()));
            return;
        }
        let call = self.cw_last_call.clone();
        self.cw_send_text(&m.text, &call, "");
    }

    fn cw_send_text(&mut self, template: &str, call: &str, name: &str) {
        if cw::needs_call(template) && call.trim().is_empty() {
            self.cw_set_note("No call to send for {CALL}: put one in N3FJP's Call field");
        }
        let serial = self.take_serial(template, call);
        // The number sent goes in N3FJP's Serial Sent box, when the log line has it
        if cw::needs_nr(template)
            && self.config.log_exch_boxes.iter().any(|b| b == N3_SERIAL_SENT_BOX)
        {
            self.n3fjp.update_field(N3_SERIAL_SENT_BOX, &serial.to_string());
        }
        let nr = cw::format_serial(
            serial,
            self.config.cw_serial_digits,
            self.config.cw_serial_cut,
        );
        let name = cw::first_name(name);
        let tokens = cw::Tokens {
            my_call: &self.config.cw_my_call,
            call,
            nr: &nr,
            name: &name,
        };
        let text = cw::expand(template, &tokens);
        self.cw.enqueue(&text);
    }

    /// The serial number to send for {NR} in `template` to `call`. The first time in a QSO
    /// it is the current number, and the count moves on to the next one; sending {NR}
    /// to the same call again repeats it. (Without {NR}, the current number, unchanged.)
    fn take_serial(&mut self, template: &str, call: &str) -> u32 {
        if !cw::needs_nr(template) {
            return self.config.cw_serial;
        }
        let call = call.trim().to_ascii_uppercase();
        if let Some((c, nr)) = &self.cw_nr_sent {
            if *c == call {
                return *nr;
            }
        }
        let nr = self.config.cw_serial;
        self.config.cw_serial = nr.saturating_add(1);
        self.cw_nr_sent = Some((call, nr));
        self.config.save();
        nr
    }

    /// The QSO was cleared without logging: give back the number its {NR} used up.
    fn serial_unsend(&mut self) {
        if let Some((_, nr)) = self.cw_nr_sent.take() {
            if self.config.cw_serial == nr.saturating_add(1) {
                self.config.cw_serial = nr;
                self.config.save();
            }
        }
    }

    fn cw_stop(&mut self) {
        let cmd = self.cw.stop();
        self.speaker.player.lock().unwrap().side.clear();
        self.cw_waiting_call = None;
        self.send_cat(&cmd);
    }

    /// Every frame: F-keys (this window and N3FJP's), Esc, the {CALL} wait, and feeding
    /// queued text to the K3.
    fn cw_frame(&mut self, ctx: &egui::Context) {
        use egui::Key;
        const FKEYS: [Key; 10] = [
            Key::F1,
            Key::F2,
            Key::F3,
            Key::F4,
            Key::F5,
            Key::F6,
            Key::F7,
            Key::F8,
            Key::F9,
            Key::F10,
        ];
        let (pressed, f12, esc) = ctx.input(|i| {
            let plain = !i.modifiers.any();
            let pressed: Vec<usize> = FKEYS
                .iter()
                .enumerate()
                .filter(|(_, k)| plain && i.key_pressed(**k))
                .map(|(n, _)| n + 1)
                .collect();
            (
                pressed,
                plain && i.key_pressed(Key::F12),
                i.key_pressed(Key::Escape),
            )
        });
        for n in pressed {
            self.fire_cw_macro(n);
        }
        if f12 && (!self.config.remote_on || self.remote_may_tx(true)) {
            self.cw_type_open = !self.cw_type_open;
        }
        // Esc stops CW first; with no CW going it clears N3FJP's entry (when turned on)
        if esc && !self.log_line_took_key {
            if self.cw.active_within(Duration::from_secs(30)) || self.cw_waiting_call.is_some() {
                self.cw_stop();
            } else if self.log_keys_ok(ctx) && self.n3fjp.clear_qso() {
                self.serial_unsend();
                self.log_note = Some(("Entry cleared".to_string(), true, Instant::now()));
            }
        }

        // F-keys pressed in N3FJP
        let keys = self.n3fjp.take_keys();
        let shared = self.logger_is_base();
        for key in keys.into_iter().filter(|_| !shared) {
            match key.trim_start_matches('F').parse::<usize>() {
                Ok(12) => self.cw_type_open = !self.cw_type_open,
                Ok(n) if (1..=10).contains(&n) => self.fire_cw_macro(n),
                _ => {}
            }
        }

        // Serial number: sending {NR} moves it on (see take_serial). Otherwise N3FJP's own
        // when it reports one (contest programs), else one up for each QSO logged in N3FJP
        // without its number sent. Never both: N3FJP announces its new serial and the
        // logged QSO separately, in either order, so counting the QSO as well would add one
        // too many.
        let logged = self.n3fjp.take_logged();
        let mut serial_changed = false;
        if logged > 0 {
            // A QSO whose number was sent already counted when it was sent
            let sent = u32::from(self.cw_nr_sent.take().is_some());
            if self.n3fjp.next_serial().is_none() && logged > sent {
                self.config.cw_serial = self.config.cw_serial.saturating_add(logged - sent);
                serial_changed = true;
            }
        }
        if let Some((nr, at)) = self.n3fjp.next_serial() {
            if self.cw_serial_seen.is_none_or(|seen| at > seen) {
                self.cw_serial_seen = Some(at);
                self.cw_nr_sent = None;
                if self.config.cw_serial != nr {
                    self.config.cw_serial = nr;
                    serial_changed = true;
                }
            }
        }
        if serial_changed {
            self.config.save();
        }

        // A {CALL} / {NAME} message waiting for N3FJP's Call and Name boxes
        if let Some((template, asked)) = self.cw_waiting_call.clone() {
            let fresh = |box_name: &str| {
                self.n3fjp
                    .field(box_name)
                    .filter(|(_, t)| *t >= asked)
                    .map(|(v, _)| v)
            };
            let call = fresh(N3_CALL_BOX);
            let name = fresh(N3_NAME_BOX);
            let have_all = call.is_some() && (name.is_some() || !cw::needs_name(&template));
            if have_all || asked.elapsed() >= CW_CALL_WAIT {
                self.cw_waiting_call = None;
                let call = match call.map(|c| c.to_uppercase()) {
                    Some(c) if !c.is_empty() => {
                        self.cw_last_call = c.clone();
                        c
                    }
                    _ => self.cw_last_call.clone(),
                };
                // An empty or unanswered Name box sends nothing for {NAME}
                self.cw_send_text(&template, &call, &name.unwrap_or_default());
            }
        }


        // Feed the K3
        let (replies, full) = {
            let st = self.rig_state.lock().unwrap();
            (st.ky_replies, st.ky_full)
        };
        // (from a remote once the base has been told: see remote_key)
        if !self.config.remote_on || self.cw_seen_tx.is_some() {
            if let Some(cmd) = self.cw.pump(replies, full) {
                if self.config.remote_on && self.config.remote_sidetone {
                    let text = cmd.split(';').filter_map(|c| c.strip_prefix("KY ")).collect::<String>();
                    self.speaker.player.lock().unwrap().side.add(&text);
                }
                self.send_cat(&cmd);
            }
        }
        if self.cw.active_within(Duration::from_secs(2)) || self.cw_waiting_call.is_some() {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
    }

    /// The CW row above the decode bar: F1-F10, keyboard, stop, keyer speed, settings.
    fn cw_bar(&mut self, ui: &mut egui::Ui) {
        let wpm = self.rig_state.lock().unwrap().keyer_wpm;
        widgets::centered_row(ui, "cw_bar", |ui| {
            // This row is drawn larger than egui's small text and buttons
            let style = ui.style_mut();
            for font in style.text_styles.values_mut() {
                font.size *= CW_BAR_SCALE;
            }
            style.spacing.button_padding *= CW_BAR_SCALE;
            style.spacing.interact_size *= CW_BAR_SCALE;
            style.spacing.item_spacing.x = 4.0 * CW_BAR_SCALE;
            for n in 1..=10 {
                let label = self
                    .config
                    .cw_macros
                    .get(n - 1)
                    .map(|m| m.label.clone())
                    .unwrap_or_default();
                let text = self
                    .config
                    .cw_macros
                    .get(n - 1)
                    .map(|m| m.text.clone())
                    .unwrap_or_default();
                let caption = if label.trim().is_empty() {
                    format!("F{}", n)
                } else {
                    format!("F{} {}", n, label.trim())
                };
                if ui
                    .add(egui::Button::new(egui::RichText::new(caption).small()))
                    .on_hover_text(if text.trim().is_empty() {
                        "No message set".to_string()
                    } else {
                        text
                    })
                    .clicked()
                {
                    self.fire_cw_macro(n);
                }
            }
            ui.separator();
            if ui
                .selectable_label(self.cw_type_open, egui::RichText::new("Type… F12").small())
                .on_hover_text("Type CW to send (F12 opens and closes)")
                .clicked()
            {
                self.cw_type_open = !self.cw_type_open;
            }
            let busy = self.cw.active_within(Duration::from_secs(30));
            if ui
                .add_enabled(
                    busy || self.cw_waiting_call.is_some(),
                    egui::Button::new(egui::RichText::new("Stop Esc").small()),
                )
                .on_hover_text("Stop sending (touching the paddle stops it too)")
                .clicked()
            {
                self.cw_stop();
            }
            ui.separator();
            ui.label(egui::RichText::new("NR").small())
                .on_hover_text("Contest serial number, sent for {NR}");
            let before = self.config.cw_serial;
            let r = ui
                .add(
                    egui::DragValue::new(&mut self.config.cw_serial)
                        .range(1..=99_999)
                        .speed(0.2),
                )
                .on_hover_text(
                    "Serial number for this QSO. Follows N3FJP's in its contest programs; \
                     otherwise goes up by one for each QSO logged in N3FJP. Drag or type to set.",
                );
            if ui.button(egui::RichText::new("+").small())
                .on_hover_text("Next serial number")
                .clicked()
            {
                self.config.cw_serial = self.config.cw_serial.saturating_add(1);
            }
            // Tell N3FJP once the number is settled (the + button, or the end of a drag / edit)
            let settled = self.config.cw_serial != before && !r.dragged() && !r.has_focus();
            if settled || r.drag_stopped() || r.lost_focus() {
                self.n3fjp.set_serial(self.config.cw_serial);
                self.cw_nr_sent = None;
                self.config.save();
            }
            ui.separator();
            if ui.button(egui::RichText::new("−").small()).on_hover_text("Keyer 1 WPM slower").clicked() {
                if let Some(w) = wpm {
                    self.send_cat(&format!("KS{:03};KS;", w.saturating_sub(1).max(8)));
                }
            }
            ui.label(
                egui::RichText::new(match wpm {
                    Some(w) => format!("{} WPM", w),
                    None => "-- WPM".to_string(),
                })
                .small(),
            );
            if ui.button(egui::RichText::new("+").small()).on_hover_text("Keyer 1 WPM faster").clicked() {
                if let Some(w) = wpm {
                    self.send_cat(&format!("KS{:03};KS;", (w + 1).min(50)));
                }
            }
            ui.separator();
            if ui.button(egui::RichText::new("CW messages…").small())
                .on_hover_text("Edit the F-key messages")
                .clicked()
            {
                self.cw_settings_open = true;
            }
            let note = self
                .cw_note
                .as_ref()
                .filter(|(_, t)| t.elapsed() < Duration::from_secs(5))
                .map(|(n, _)| n.clone());
            if let Some(n) = note {
                ui.label(
                    egui::RichText::new(n)
                        .small()
                        .color(widgets::readable(egui::Color32::from_rgb(230, 160, 40))),
                );
            } else if !self.cw.pending().is_empty() {
                ui.label(
                    egui::RichText::new(format!("sending… {} to go", self.cw.pending().len()))
                        .small()
                        .dim(),
                );
            }
        });
    }

    /// "CW messages" window: the station call and the F1-F10 messages.
    fn show_cw_settings_window(&mut self, ctx: &egui::Context) {
        if !self.cw_settings_open {
            return;
        }
        let mut open = true;
        let mut changed = false;
        egui::Window::new("CW messages")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(560.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("My call:");
                    changed |= ui
                        .add(
                            egui::TextEdit::singleline(&mut self.config.cw_my_call)
                                .desired_width(90.0)
                                .hint_text("not set"),
                        )
                        .changed();
                    if self.config.cw_my_call.trim().is_empty() {
                        ui.colored_label(
                            widgets::readable(egui::Color32::from_rgb(230, 160, 40)),
                            "Enter your call: messages with {MYCALL} are not sent without it",
                        );
                    } else {
                        ui.label(
                            egui::RichText::new("(sent for {MYCALL})")
                                .small()
                                .dim(),
                        );
                    }
                });
                ui.add_space(4.0);
                while self.config.cw_macros.len() < 10 {
                    self.config.cw_macros.push(cw::CwMacro {
                        label: String::new(),
                        text: String::new(),
                    });
                }
                egui::Grid::new("cw_macro_grid")
                    .num_columns(3)
                    .spacing([8.0, 4.0])
                    .show(ui, |ui| {
                        ui.label(egui::RichText::new("Key").small().strong());
                        ui.label(egui::RichText::new("Label").small().strong());
                        ui.label(egui::RichText::new("Message").small().strong());
                        ui.end_row();
                        for (i, m) in self.config.cw_macros.iter_mut().take(10).enumerate() {
                            ui.label(format!("F{}", i + 1));
                            changed |= ui
                                .add(
                                    egui::TextEdit::singleline(&mut m.label)
                                        .desired_width(70.0)
                                        .char_limit(8),
                                )
                                .changed();
                            changed |= ui
                                .add(
                                    egui::TextEdit::singleline(&mut m.text)
                                        .desired_width(400.0)
                                        .font(egui::TextStyle::Monospace),
                                )
                                .changed();
                            ui.end_row();
                        }
                    });
                ui.add_space(6.0);
                if ui
                    .checkbox(
                        &mut self.config.cw_n3fjp_fkeys,
                        "F-keys pressed in N3FJP send these messages too",
                    )
                    .on_hover_text(
                        "Needs the N3FJP link (Setup). Turn off N3FJP's own CW keying so it \
                         does not try to send as well.",
                    )
                    .changed()
                {
                    changed = true;
                    self.n3fjp.set_fkeys(self.config.cw_n3fjp_fkeys && !self.logger_is_base());
                }
                ui.horizontal(|ui| {
                    ui.label("Serial number {NR}:");
                    let r = ui.add(
                        egui::DragValue::new(&mut self.config.cw_serial)
                            .range(1..=99_999)
                            .speed(0.2),
                    );
                    if r.changed() {
                        changed = true;
                    }
                    if r.drag_stopped() || r.lost_focus() {
                        self.n3fjp.set_serial(self.config.cw_serial);
                        self.cw_nr_sent = None;
                    }
                    if ui.small_button("Reset to 1").clicked() {
                        self.config.cw_serial = 1;
                        self.n3fjp.set_serial(1);
                        self.cw_nr_sent = None;
                        changed = true;
                    }
                    changed |= ui
                        .checkbox(&mut self.config.cw_serial_cut, "Cut numbers (T = 0, N = 9)")
                        .changed();
                });
                ui.horizontal(|ui| {
                    ui.label("Send it as");
                    egui::ComboBox::from_id_salt("serial_digits")
                        .width(110.0)
                        .selected_text(match self.config.cw_serial_digits {
                            0 => "as is (7)".to_string(),
                            d => format!("{} digits ({})", d, cw::format_serial(7, d, false)),
                        })
                        .show_ui(ui, |ui| {
                            for (d, l) in [(0u8, "as is (7)"), (3, "3 digits (007)"), (4, "4 digits (0007)")] {
                                changed |= ui
                                    .selectable_value(&mut self.config.cw_serial_digits, d, l)
                                    .changed();
                            }
                        });
                    ui.label(
                        egui::RichText::new(format!(
                            "now sends {}",
                            cw::format_serial(
                                self.config.cw_serial,
                                self.config.cw_serial_digits,
                                self.config.cw_serial_cut
                            )
                        ))
                        .small()
                        .dim(),
                    );
                });
                ui.add_space(4.0);
                if ui.small_button("Restore the default messages").clicked() {
                    self.config.cw_macros = cw::default_macros();
                    changed = true;
                }
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(
                        "{MYCALL} = your call, {CALL} = the call in N3FJP's Call field (or the \
                         last spot double-clicked), {NR} = the serial number, {NAME} or {OP} = the \
                         first word of N3FJP's Name box (nothing if it is empty). Prosigns: = BT, + AR, ( KN, * SK, % AS, \
                         ! VE. The K3 sends at its keyer speed; touching the paddle or Esc \
                         stops it. Messages go out in CW mode, and in DATA mode as RTTY / \
                         PSK31 text.",
                    )
                    .small()
                    .dim(),
                );
            });
        if !open {
            self.cw_settings_open = false;
        }
        if changed {
            self.config.save();
        }
    }

    /// Keyboard sending (F12): each word goes to the K3 when it is finished with a space,
    /// the rest on Enter.
    fn show_cw_type_window(&mut self, ctx: &egui::Context) {
        if !self.cw_type_open {
            return;
        }
        let mut open = true;
        let mut send_all = false;
        let mut opened_now = false;
        let id = egui::Id::new("cw_type_edit");
        egui::Window::new("CW keyboard")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(520.0)
            .show(ctx, |ui| {
                let sent = self.cw.sent().to_string();
                let pending = self.cw.pending().to_string();
                egui::Frame::none()
                    .fill(if self.config.dark_mode {
                        egui::Color32::from_rgb(16, 18, 22)
                    } else {
                        egui::Color32::from_rgb(230, 234, 240)
                    })
                    .rounding(4.0)
                    .inner_margin(egui::Margin::symmetric(8.0, 6.0))
                    .show(ui, |ui| {
                        ui.set_min_height(60.0);
                        ui.set_width(ui.available_width());
                        let mut job = egui::text::LayoutJob::default();
                        let font = egui::FontId::monospace(13.0);
                        job.append(
                            &sent,
                            0.0,
                            egui::TextFormat::simple(font.clone(), egui::Color32::GRAY),
                        );
                        job.append(
                            &pending,
                            0.0,
                            egui::TextFormat::simple(
                                font,
                                egui::Color32::from_rgb(110, 235, 150),
                            ),
                        );
                        job.wrap.max_width = ui.available_width();
                        ui.label(job);
                    });
                ui.add_space(6.0);
                let r = ui.add(
                    egui::TextEdit::singleline(&mut self.cw_type_text)
                        .id(id)
                        .desired_width(f32::INFINITY)
                        .font(egui::TextStyle::Monospace)
                        .hint_text("Type here: words go out as you finish them"),
                );
                if !r.has_focus() && !r.lost_focus() && ctx.memory(|m| m.focused().is_none()) {
                    opened_now = true;
                }
                if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    send_all = true;
                }
                ui.horizontal(|ui| {
                    if ui.button("Send").clicked() {
                        send_all = true;
                    }
                    if ui.button("Stop (Esc)").clicked() {
                        self.cw_stop();
                    }
                    if ui.button("Clear").clicked() {
                        self.cw_type_text.clear();
                    }
                    if !self.cw_mode_ok() {
                        ui.colored_label(
                            widgets::readable(egui::Color32::from_rgb(230, 160, 40)),
                            "Not in CW or DATA mode",
                        );
                    }
                });
            });
        if opened_now {
            ctx.memory_mut(|m| m.request_focus(id));
        }
        // Finished words (up to the last space) go now; Enter / Send sends the rest
        let cut = if send_all {
            Some(self.cw_type_text.len())
        } else {
            self.cw_type_text.rfind(' ').map(|i| i + 1)
        };
        if let Some(cut) = cut {
            let words: String = self.cw_type_text.drain(..cut).collect();
            if !words.trim().is_empty() {
                if self.cw_mode_ok() {
                    self.cw.enqueue(&words);
                } else {
                    self.cw_set_note("Not in CW or DATA mode: nothing sent");
                }
            }
            if send_all {
                ctx.memory_mut(|m| m.request_focus(id));
            }
        }
        if !open {
            self.cw_type_open = false;
        }
    }
}

/// How long the lightning warning stays up unless OK is clicked.
const LIGHTNING_POPUP_SECS: u64 = 10;
/// The warning sounds "QRN" at this speed and pitch.
const QRN_WPM: u32 = 12;
const QRN_TONE_HZ: u32 = 700;

impl ElecraftP3App {
    /// (Re)start the lightning watch with the current grid square and radius. Without a
    /// valid grid square it stays off and says why.
    fn start_lightning(&mut self) {
        match lightning::grid_to_latlon(&self.config.lightning_grid) {
            Some((lat, lon)) => self.lightning.start(
                lat,
                lon,
                f64::from(self.config.lightning_radius_mi.max(1.0)),
                Arc::clone(&self.running),
            ),
            None => self.lightning.stop(),
        }
    }

    fn set_lightning(&mut self, on: bool) {
        self.config.lightning_enabled = on;
        self.config.save();
        if on {
            self.start_lightning();
        } else {
            self.lightning.stop();
        }
    }

    /// The "Lightning" drop-down in the top bar.
    fn lightning_menu(&mut self, ui: &mut egui::Ui) {
        let on = self.config.lightning_enabled;
        let recent = self
            .lightning_last_popup
            .is_some_and(|t| t.elapsed() < Duration::from_secs(30 * 60));
        let title = if !on {
            egui::RichText::new("Lightning: off ⏷")
        } else if recent {
            egui::RichText::new("⚡ Lightning ⏷").color(widgets::readable(egui::Color32::from_rgb(255, 80, 60)))
        } else {
            egui::RichText::new("Lightning: on ⏷")
        };
        ui.menu_button(title, |ui| {
            ui.set_min_width(240.0);
            let mut enabled = on;
            if ui
                .checkbox(&mut enabled, "Warn of lightning nearby")
                .changed()
            {
                self.set_lightning(enabled);
            }
            ui.label(egui::RichText::new(self.lightning_status_text()).small().dim());
            ui.separator();
            if ui.button("Lightning settings…").clicked() {
                self.lightning_settings_open = true;
                ui.close_menu();
            }
            if ui.button("Test the warning").clicked() {
                self.open_lightning_test();
                ui.close_menu();
            }
        });
    }

    fn lightning_status_text(&self) -> String {
        if !self.config.lightning_enabled {
            "Off".to_string()
        } else if lightning::grid_to_latlon(&self.config.lightning_grid).is_none() {
            "Set your grid square in Lightning settings".to_string()
        } else {
            self.lightning.status()
        }
    }

    /// Show a sample warning (sound included) without waiting for a storm.
    fn open_lightning_test(&mut self) {
        let alert = lightning::Alert {
            distance_mi: 8.2,
            bearing_deg: 225.0,
            flashes: 3,
            unix: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        };
        if self.config.lightning_sound {
            lightning::play_morse("QRN", QRN_WPM, QRN_TONE_HZ);
        }
        self.lightning_popup = Some((alert, Instant::now()));
    }

    /// Turn a new alert from the watcher into a warning, at most once per repeat interval.
    fn poll_lightning(&mut self, ctx: &egui::Context) {
        let Some(alert) = self.lightning.take_alert() else {
            return;
        };
        if let Some((shown, _)) = &mut self.lightning_popup {
            // Already on screen: just show the latest
            *shown = alert;
            return;
        }
        let repeat = Duration::from_secs(u64::from(self.config.lightning_repeat_min.max(1)) * 60);
        if self.lightning_last_popup.is_some_and(|t| t.elapsed() < repeat) {
            return;
        }
        self.lightning_last_popup = Some(Instant::now());
        self.lightning_popup = Some((alert, Instant::now()));
        if self.config.lightning_sound {
            lightning::play_morse("QRN", QRN_WPM, QRN_TONE_HZ);
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
            egui::UserAttentionType::Critical,
        ));
    }

    /// The warning: closes on OK or by itself after LIGHTNING_POPUP_SECS.
    fn show_lightning_popup(&mut self, ctx: &egui::Context) {
        let Some((alert, opened)) = self.lightning_popup.clone() else {
            return;
        };
        let left = LIGHTNING_POPUP_SECS.saturating_sub(opened.elapsed().as_secs());
        if left == 0 {
            self.lightning_popup = None;
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(250));
        let red = egui::Color32::from_rgb(255, 70, 50);
        let mut close = false;
        egui::Window::new("Lightning warning")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .frame(
                egui::Frame::window(&ctx.style())
                    .stroke(egui::Stroke::new(3.0_f32, red)),
            )
            .show(ctx, |ui| {
                ui.set_min_width(320.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        egui::RichText::new(format!(
                            "⚡ LIGHTNING within {:.0} miles",
                            self.config.lightning_radius_mi
                        ))
                        .size(22.0)
                        .strong()
                        .color(widgets::readable(red)),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(format!(
                            "Nearest flash {:.1} mi {} of {} at {}Z",
                            alert.distance_mi,
                            lightning::compass(alert.bearing_deg),
                            self.config.lightning_grid.trim(),
                            lightning::hhmm_utc(alert.unix)
                        ))
                        .size(15.0),
                    );
                    ui.label(format!(
                        "{} flash{} inside the radius",
                        alert.flashes,
                        if alert.flashes == 1 { "" } else { "es" }
                    ));
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new("Consider disconnecting antennas.")
                            .small()
                            .dim(),
                    );
                    ui.add_space(8.0);
                    if ui
                        .add(egui::Button::new(
                            egui::RichText::new("   OK   ").size(16.0),
                        ))
                        .clicked()
                    {
                        close = true;
                    }
                    ui.label(
                        egui::RichText::new(format!("Closes in {} s", left))
                            .small()
                            .dim(),
                    );
                });
            });
        if close {
            self.lightning_popup = None;
        }
    }

    /// Lightning settings: grid square, radius, repeat interval, sound, and the watcher's
    /// status and log.
    fn show_lightning_settings_window(&mut self, ctx: &egui::Context) {
        if !self.lightning_settings_open {
            return;
        }
        let mut open = true;
        let mut changed = false;
        let mut restart = false;
        egui::Window::new("Lightning alert")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(420.0)
            .show(ctx, |ui| {
                let mut on = self.config.lightning_enabled;
                if ui
                    .checkbox(&mut on, "Warn when lightning is detected nearby")
                    .changed()
                {
                    self.set_lightning(on);
                }
                ui.add_space(4.0);
                egui::Grid::new("lightning_grid")
                    .num_columns(2)
                    .spacing([10.0, 6.0])
                    .show(ui, |ui| {
                        ui.label("Grid square:");
                        ui.horizontal(|ui| {
                            let r = ui.add(
                                egui::TextEdit::singleline(&mut self.config.lightning_grid)
                                    .desired_width(80.0)
                                    .char_limit(6)
                                    .hint_text("EM69wx"),
                            );
                            if r.changed() {
                                changed = true;
                            }
                            if r.lost_focus() {
                                restart = true;
                            }
                            match lightning::grid_to_latlon(&self.config.lightning_grid) {
                                Some((lat, lon)) if lightning::in_coverage(lat, lon) => {
                                    ui.label(
                                        egui::RichText::new(format!("{:.3}, {:.3}", lat, lon))
                                            .small()
                                            .dim(),
                                    );
                                }
                                Some(_) => {
                                    ui.colored_label(
                                        widgets::readable(egui::Color32::from_rgb(230, 160, 40)),
                                        "Outside GLM coverage (the Americas)",
                                    );
                                }
                                None => {
                                    ui.label(
                                        egui::RichText::new("4 or 6 characters, e.g. EM69wx")
                                            .small()
                                            .dim(),
                                    );
                                }
                            }
                        });
                        ui.end_row();

                        ui.label("Radius:");
                        ui.horizontal(|ui| {
                            let r = ui.add(
                                egui::DragValue::new(&mut self.config.lightning_radius_mi)
                                    .range(1.0..=100.0)
                                    .speed(0.5)
                                    .fixed_decimals(0)
                                    .suffix(" mi"),
                            );
                            if r.changed() {
                                changed = true;
                            }
                            if r.drag_stopped() || r.lost_focus() {
                                restart = true;
                            }
                        });
                        ui.end_row();

                        ui.label("Warn again after:");
                        changed |= ui
                            .add(
                                egui::DragValue::new(&mut self.config.lightning_repeat_min)
                                    .range(1..=120)
                                    .suffix(" min"),
                            )
                            .on_hover_text(
                                "While lightning keeps coming, the warning repeats this often",
                            )
                            .changed();
                        ui.end_row();

                        ui.label("Sound:");
                        changed |= ui
                            .checkbox(
                                &mut self.config.lightning_sound,
                                format!("QRN in Morse, {} WPM", QRN_WPM),
                            )
                            .changed();
                        ui.end_row();
                    });

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Test the warning").clicked() {
                        self.open_lightning_test();
                    }
                    ui.label(egui::RichText::new(self.lightning_status_text()).small());
                });

                ui.add_space(6.0);
                egui::CollapsingHeader::new("Activity log")
                    .default_open(false)
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(120.0)
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                for line in self.lightning.log_lines() {
                                    ui.label(egui::RichText::new(line).small().monospace());
                                }
                            });
                    });

                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(
                        "Data: NOAA GOES-19 / GOES-18 Geostationary Lightning Mapper (public \
                         domain), from NOAA's open data on AWS, about 45 MB an hour while on. \
                         Flashes arrive 30-60 s after they happen, positions are good to \
                         about 5 miles, and some lightning is missed. A convenience, not a \
                         safety device.",
                    )
                    .small()
                    .dim(),
                );
            });
        if !open {
            self.lightning_settings_open = false;
            restart = true;
        }
        if changed {
            self.config.save();
        }
        if restart && self.config.lightning_enabled {
            self.start_lightning();
        }
    }
}

/// The window's title, after the rig in use
const TITLE: &str = "Radio Head Control by WR9R";

impl eframe::App for ElecraftP3App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // The rig comes first, so the taskbar shows it too
        let title = format!("{}  -  {}  {}", self.config.rig_title(), TITLE, VERSION);
        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }
        self.log_line_took_key = false;
        // Redraw cadence: the video thread wakes the UI for every new frame by itself.
        // Only the analog meters need smooth animation of their own; otherwise a slow
        // tick is enough to pick up rig state (mouse / keyboard input repaints at once).
        let tick_ms = if self.config.meters_polled() { 33 } else { 100 };
        ctx.request_repaint_after(Duration::from_millis(tick_ms));
        // The view drawn below may lower this (LCD alone)
        self.min_win_h = MIN_WIN_H;

        // Minimized: the laptop asks the base for less (see remote_frame)
        self.minimized = ctx.input(|i| i.viewport().minimized == Some(true));
        // Capture live window position & size so they persist reliably on exit
        ctx.input(|i| {
            if i.viewport().minimized == Some(true) {
                return; // (Windows puts it far off the screen)
            }
            if let Some(outer) = i.viewport().outer_rect {
                self.config.window_x = outer.min.x;
                self.config.window_y = outer.min.y;
            }
            if let Some(inner) = i.viewport().inner_rect {
                self.config.window_width = inner.width();
                self.config.window_height = inner.height();
            }
        });

        // 1. Ingest latest video frame & status
        let mut latest_frame = None;
        while let Ok(frame) = self.video_rx.try_recv() {
            latest_frame = Some(frame);
        }
        while let Ok(vst) = self.video_status_rx.try_recv() {
            self.video_connected = vst.connected;
            self.video_status_msg = vst.msg;
            if !vst.connected {
                self.video_texture = None;
            }
        }
        if let Some(frame) = latest_frame {
            let color_image = frame.image;
            match &mut self.video_texture {
                Some(tex) => tex.set(color_image, egui::TextureOptions::LINEAR),
                None => {
                    self.video_texture = Some(ctx.load_texture(
                        "p3_video",
                        color_image,
                        egui::TextureOptions::LINEAR,
                    ));
                }
            }
        }

        self.remote_frame();

        // 2. Sync polled rig state into UI controls
        let mut read_filter = false;
        let mut read_filter_b = false;
        let (freq, freq_b, split, connected, status_msg, is_tx, s_bars, pwr_bars, pwr_watts, swr_val, cw_text) = {
            let mut state = self.rig_state.lock().unwrap();
            // Read the filter again when VFO A's band or mode changes (the radio recalls a
            // filter per band and mode)
            let band_mode = (state.band_a, state.mode_a);
            if !state.connected {
                self.pb_seen = None; // read it afresh on reconnecting
                self.pb_seen_b = None;
            } else if band_mode.1.is_some() && self.pb_seen != Some(band_mode) {
                self.pb_seen = Some(band_mode);
                read_filter = true;
            }
            // VFO B's own filter (K3), when its filter bar or the I/Q display is on screen
            let band_mode_b = (state.band_b, state.mode_b);
            if state.connected
                && self.config.radio == Radio::K3
                && (!self.config.lcd_shown() || self.config.iq_active())
                && band_mode_b.1.is_some()
                && self.pb_seen_b != Some(band_mode_b)
            {
                self.pb_seen_b = Some(band_mode_b);
                read_filter_b = true;
            }
            if Instant::now() >= self.ignore_poll_until {
                if let Some(bid) = state.band_id.take() {
                    if let Some(name) = comms::band_name_of(Some(bid)) {
                        // Only a real band change invalidates the P3 sliders (per-band SCL/REF);
                        // the fast poll window that follows re-reads #SCL / #REF and re-arms them.
                        if self.config.band != name {
                            self.config.band = name.to_string();
                            self.l_slider_ready = false;
                            self.r_slider_ready = false;
                        }
                    }
                }
                if let Some(mid) = state.mode_id.take() {
                    if let Some((name, _)) = comms::mode_list().iter().find(|&&(_, id)| id == mid) {
                        self.config.mode = name.to_string();
                    }
                }
                if let Some(span) = state.span_val.take() {
                    if let Some((label, scale_hz)) = PANADAPTER_SPANS
                        .iter()
                        .find(|option| option.2 == span)
                        .map(|option| (option.0, option.1))
                    {
                        self.active_span_label = label.to_string();
                        self.span_hz = scale_hz;
                    }
                }
                if let Some(scl) = state.scale_val.take() {
                    self.config.scale_slider = scl.clamp(10.0, 80.0);
                    self.l_slider_ready = true;
                }
                if let Some(rf) = state.ref_val.take() {
                    self.config.ref_slider = rf.clamp(-170.0, 10.0);
                    self.r_slider_ready = true;
                }
            }
            self.vfo_b_band = state.band_b;
            self.vfo_b_mode = state.mode_b;
            self.sub_on = state.sub_on;
            self.lock_a = state.lock_a;
            self.lock_b = state.lock_b;
            (
                state.frequency,
                state.frequency_b,
                state.is_split(),
                state.connected,
                state.status_msg.clone(),
                state.is_tx,
                state.s_meter_bars,
                state.pwr_bars,
                state.pwr_watts,
                state.swr_val,
                state.cw_text.clone(),
            )
        };
        if read_filter {
            // On connecting and on every band / mode change: the filter, and NB / NR / NTCH
            // for their buttons
            self.send_cat(comms::PASSBAND_QUERY);
            self.send_cat("NB;");
            self.send_cat(comms::NR_NTCH_QUERY);
        }
        if read_filter_b {
            self.read_filter_b();
        }
        self.sync_cw_decode(ctx);
        self.sync_scope(ctx);
        let bw = self.rig_state.lock().unwrap().bw_hz;
        self.config.follow_width(bw);
        self.sync_skimmer(ctx);
        self.sync_drift(ctx);
        self.bset_tick();
        if read_filter && self.cw_decode_mode() {
            // XFIL's light: DUAL PB (K3) or APF (the others) on or off for this band / mode
            self.send_cat("IC;");
        }

        // 3. Update Meter Ballistics & Peak Hold (matching K3 Triple Meter logic)
        // On 2 m a K3 (K144XV) gives 10 W at most; a KX3 keeps its HF scale there
        let on_vhf = comms::is_vhf(rigctl::band_of_hz(freq));
        let radio_scale = match (self.config.radio, on_vhf) {
            (Radio::K3, false) | (Radio::FT710 | Radio::FT891, _) => meters::K3_FULL_SCALE_W,
            (Radio::K3, true) => meters::K3_VHF_FULL_SCALE_W,
            (Radio::KX3, _) => meters::KX3_FULL_SCALE_W,
        };
        // With the KPA500 or KPA1500 in operate the power meters show what it gives
        let amp_now = self.kpa_view().filter(|v| v.on && v.operate);
        let amp_out = amp_now.as_ref().map(|v| v.watts as f32);
        let amp_simulated = amp_now.as_ref().is_some_and(|v| v.simulated);
        let amp_scale = amp_now.as_ref().map(|v| match v.kind {
            kpa500::Model::Kpa500 => meters::AMP_FULL_SCALE_W,
            kpa500::Model::Kpa1500 => meters::AMP15_FULL_SCALE_W,
        });
        // (it has an SWR only while it gives power)
        let swr_val = amp_now.map_or(swr_val, |v| if v.swr >= 1.0 { v.swr } else { self.meters.smooth_swr });
        self.meters.set_full_scale(amp_scale.unwrap_or(radio_scale));
        let readings = self.meters.update(is_tx, s_bars, amp_out.unwrap_or(pwr_watts), swr_val);
        let (set_w, band) = {
            let st = self.rig_state.lock().unwrap();
            (st.power.filter(|_| st.connected), st.band_a)
        };
        // (a pretend amplifier's watts do not belong in the log)
        let log_amp = amp_out.filter(|_| !amp_simulated);
        self.log_power_now = self.log_power.step(log_amp, set_w, is_tx, band, Instant::now());
        let live = Live {
            freq,
            freq_b,
            is_tx,
            s_bars,
            pwr_bars,
        };

        let mut classic_over_pan = false;

        // If TUNE was ended at the radio, un-highlight the button (only once TX has been seen)
        if self.tune_on {
            if is_tx {
                self.tune_seen_tx = true;
            } else if self.tune_seen_tx {
                self.tune_on = false;
                self.tune_seen_tx = false;
            }
        }

        // 4. Top Header: VFO A / VFO B cards (click one to choose which VFO the mouse
        //    tunes), TX/RX badge, and the A/B, A>B, SPLIT, SPOT controls
        egui::TopBottomPanel::top("top_bar").show(ctx, |ui| {
            let dark = self.config.dark_mode;
            ui.add_space(6.0);

            // The middle of row 1: MIC button, 2 cards, a 3-button-wide column, SPKRS button,
            // and the gaps between them
            let gap = ui.spacing().item_spacing.x;
            let group_w = self.top_group_w(gap);
            // The compass keeps to the window's right edge. Its place counts also while it is
            // hidden, so nothing else moves when it comes and goes.
            let twins = self.rotator.is_running() && self.config.rotator_meter;
            let slot_w = if twins { twin::SIZE.x } else { COMPASS_SLOT_W };
            let compass_w = if self.rotator.is_running() { gap + slot_w } else { 0.0 };
            // The classic meter goes in the upper left corner, beside the middle group. Where
            // the window is too narrow for that, it lies over the panadapter's upper left
            // corner, or without one gets a strip of its own above.
            let room = ui.available_width() - group_w - compass_w - gap;
            let classic_beside = room >= CLASSIC_MIN_W;
            classic_over_pan = !classic_beside && self.config.pan_shown();
            // The S-meter as the rotator meter's twin: as tall as that, so the menu row starts
            // beside it. Only where that row still has the room.
            let twin_w = twin::SIZE.x + 2.0 * gap;
            let twin_s = twins
                && self.config.classic_meter.is_some()
                && room >= twin::SIZE.x
                && self.menu_row_least <= ui.available_width() - compass_w - twin_w;
            let classic = self.config.classic_meter.filter(|_| !classic_over_pan).map(|_| {
                if twin_s {
                    return egui::Rect::from_min_size(ui.cursor().min, twin::SIZE);
                }
                let w = if classic_beside { room } else { ui.available_width() };
                let size = meters::CLASSIC_SIZE * (w / meters::CLASSIC_SIZE.x).min(1.0);
                let rect = egui::Rect::from_min_size(ui.cursor().min, size);
                if !classic_beside {
                    ui.allocate_exact_size(size, egui::Sense::hover());
                }
                rect
            });

            // Row 1: [VFO A] [two rows of buttons] [VFO B], centred in the bar as far as the
            // classic meter and the compass leave room for it
            let row_rect = ui.available_rect_before_wrap();
            let mut a_card_rect = egui::Rect::NOTHING;
            let mut mic_col_rect = egui::Rect::NOTHING;
            let mut centre_col_rect = egui::Rect::NOTHING;
            let mut b_card_rect = egui::Rect::NOTHING;
            let row_size = egui::vec2(ui.available_width(), widgets::VFO_CARD_H);
            ui.allocate_ui_with_layout(
                row_size,
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    let k3 = self.config.radio == Radio::K3;
                    let yaesu = self.config.radio.is_yaesu();
                    let avail = ui.available_width();
                    let mut left = ((avail - group_w) / 2.0).min(avail - compass_w - group_w).max(0.0);
                    if let (Some(r), true) = (classic, classic_beside) {
                        left = left.max(r.width() + gap);
                    }
                    ui.add_space(left);

                    // The first column: the sound's source, its level under it (and CMP on row 3)
                    mic_col_rect = ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        // FT-891: MIC or REAR, as the radio reports it for the mode in use
                        if self.config.radio == Radio::FT891 {
                            let source = self.rig_state.lock().unwrap().tx_sound;
                            let text = match source {
                                Some(0) => "MIC",
                                Some(1) => "REAR",
                                Some(_) => "MIC -",
                                None => "MIC ?",
                            };
                            let tip = "Transmit sound in this mode (menu 11-05 in SSB, 08-09 in DATA), read from the radio.\n\
                                       MIC: the front mic, with its own PTT. REAR: the RTTY/DATA jack, for WSJT-X and the \
                                       like by CAT; the front mic is off then.";
                            if widgets::pill_button(ui, text, source == Some(1), tip).clicked() {
                                if self.config.remote_on {
                                    self.link.set_note("MIC / REAR is set at the base");
                                } else if let Some(s @ (0 | 1)) = source {
                                    self.send_cat(if s == 0 { "XS1;" } else { "XS0;" });
                                }
                            }
                        }
                        // Mic input: MIC or LINE, as last sent from this app (see set_mic_line_in)
                        let line_in = self.config.mic_line_in;
                        if !yaesu && widgets::pill_button(
                            ui,
                            match line_in {
                                Some(true) => "LINE",
                                Some(false) => "MIC",
                                None => "MIC ?",
                            },
                            line_in == Some(true),
                            &format!(
                                "{}\n{}",
                                match line_in {
                                    Some(true) => "Last set from this app: LINE IN. Click for the mic.",
                                    Some(false) => "Last set from this app: MIC. Click for LINE IN.",
                                    None => "Not set from this app yet. Click for LINE IN.",
                                },
                                if k3 {
                                    "The K3 cannot report its mic input, so a change made at the radio \
                                     is not shown here."
                                } else {
                                    "KX3: LINE turns MIC BIAS and the mic's PTT off, MIC turns them on \
                                     (the mic's UP/DN buttons are left off). A change made at the \
                                     radio is not shown here."
                                }
                            ),
                        )
                        .clicked()
                        {
                            self.set_mic_line_in(line_in != Some(true));
                        }
                        // FT-710: no such button, as it takes the mic with the mic's PTT and
                        // programs' USB sound with theirs. Both levels then.
                        match self.config.radio {
                            Radio::FT710 => {
                                self.level_box(ui, ctx, Level::Mic);
                                self.level_box(ui, ctx, Level::Line);
                            }
                            Radio::FT891 if self.rig_state.lock().unwrap().tx_sound == Some(1) => self.level_box(ui, ctx, Level::Line),
                            _ => self.level_box(ui, ctx, Level::Mic),
                        }
                    })
                    .response
                    .rect;

                    // In split, VFO A is the receive VFO and VFO B is the transmit VFO
                    let a_role = if split {
                        Some(("RX", widgets::RX_COLOR))
                    } else {
                        None
                    };
                    let b_role = if split {
                        Some(("TX", widgets::TX_COLOR))
                    } else {
                        None
                    };

                    let a_info = self.vfo_info_text(TuneTarget::A);
                    let b_info = self.vfo_info_text(TuneTarget::B);
                    let a_card = widgets::vfo_card(
                        ui,
                        dark,
                        "A",
                        freq,
                        self.tune_target == TuneTarget::A,
                        a_role,
                        &a_info,
                        self.vfo_locked(TuneTarget::A),
                    );
                    let (a_resp, a_step) = (a_card.resp, a_card.wheel_step);
                    a_card_rect = a_resp.rect;
                    if a_card.lock_clicked {
                        self.toggle_lock(TuneTarget::A);
                    }
                    if a_resp.clicked() {
                        self.tune_target = TuneTarget::A;
                    }
                    if a_resp.double_clicked() && !self.vfo_locked(TuneTarget::A) {
                        let (band, mode) = self.vfo_band_mode(TuneTarget::A);
                        self.freq_dialog = Some(FreqDialog::new(TuneTarget::A, freq, band, mode));
                    }
                    // Mouse wheel over the card tunes VFO A directly
                    if a_resp.hovered() {
                        self.wheel_tune_vfo(ctx, TuneTarget::A, freq, a_step);
                    }

                    // Two rows of buttons between the VFO cards
                    let sw = self.config.radio.switches();
                    let kx3 = self.config.radio == Radio::KX3;
                    let k3_only = self.config.radio == Radio::K3;
                    centre_col_rect = ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;

                        // Row 1: A/B, A>B, SPLIT
                        ui.horizontal(|ui| {
                            if widgets::pill_button(ui, "A/B", false, "Swap VFO A and VFO B")
                                .clicked()
                            {
                                self.send_cat(&format!("SWT{};FA;FB;", sw.swap_ab));
                            }
                            if widgets::pill_button(
                                ui,
                                "A>B",
                                false,
                                if !k3_only {
                                    "Copy VFO A to VFO B"
                                } else {
                                    "Copy VFO A to VFO B, with its filter (width and shift)"
                                },
                            )
                            .clicked()
                            {
                                self.send_cat(&format!("SWT{};FA;FB;", sw.copy_ab));
                                if k3_only {
                                    self.copy_filter_a_to_b();
                                }
                            }
                            if widgets::pill_button(
                                ui,
                                "SPLIT",
                                split,
                                "Toggle split (receive on VFO A, transmit on VFO B)",
                            )
                            .clicked()
                            {
                                self.send_cat(&format!("SWH{};FT;FR;", sw.split));
                            }
                            // K3 / KX3: preamp on / off (a Yaesu has its own in SUB's place)
                            if !yaesu {
                                let on = self.rig_state.lock().unwrap().preamp;
                                if widgets::pill_button(ui, "PRE", on == Some(true), "Preamp on / off, lit from the radio's own state")
                                    .clicked()
                                {
                                    self.rig_state.lock().unwrap().preamp = Some(on != Some(true));
                                    self.send_cat(if on == Some(true) { "PA0;PA;" } else { "PA1;PA;" });
                                }
                            }
                        });

                        // Row 2: SPOT, TUNE, SUB
                        ui.horizontal(|ui| {
                            let (name, what) = if yaesu {
                                ("ZIN", "Zero in: tune to the CW signal you are hearing (CW only)")
                            } else {
                                ("SPOT", "Spot tone (SPOT)")
                            };
                            if widgets::pill_button(ui, name, false, what).clicked()
                            {
                                self.send_cat(&format!("SWT{};", sw.spot));
                            }
                            // TUNE is press-and-hold on the K3; here it is click-on / click-off.
                            // It transmits a carrier at the PWR-knob level while on.
                            if widgets::pill_button_colored(
                                ui,
                                "TUNE",
                                self.tune_on,
                                widgets::TX_COLOR,
                                if yaesu {
                                    "Click for a 10 W carrier, click again to stop. The radio's mode \
                                     and power are changed for it and put back afterwards."
                                } else {
                                    "Click to start TUNE (transmits a carrier), click again to stop"
                                },
                            )
                            .clicked()
                            {
                                if self.tune_on {
                                    self.send_cat("RX;");
                                    self.tune_on = false;
                                } else if self.rig_state.lock().unwrap().split_bands().is_some() {
                                    // (refused: the line under the panadapter says why)
                                    self.split_since = Some(Instant::now() - SPLIT_SAID);
                                } else if self.config.remote_on {
                                    // (remote_key has the base do it)
                                    self.tune_on = self.remote_may_tx(true);
                                } else {
                                    self.send_cat(&format!("SWH{};", sw.tune));
                                    self.tune_on = true;
                                }
                                self.tune_seen_tx = false;
                            }
                            // In SUB's place on a Yaesu: the preamp (ATT is under it)
                            if let Some(model) = self.config.radio.yaesu() {
                                let now = self.rig_state.lock().ok().and_then(|s| s.front_end);
                                let name = now.map_or("--", |(pre, _)| crate::yaesu::preamp_name(model, pre));
                                let tip = match model {
                                    crate::yaesu::Model::Ft710 => "Preamp, as the radio has it. Click for the next of IPO (none), AMP1, AMP2.",
                                    crate::yaesu::Model::Ft891 => "Preamp, as the radio has it. Click to change between IPO (none) and AMP.",
                                };
                                if widgets::pill_button(ui, name, false, tip).clicked() {
                                    self.send_cat("PA+;");
                                }
                            }
                            // Sub receiver on/off (needs the KRX3 sub receiver in the K3);
                            // on the KX3 the same SB command is dual watch
                            if !yaesu && widgets::pill_button(
                                ui,
                                if kx3 { "DUAL" } else { "SUB" },
                                self.sub_on,
                                if kx3 {
                                    "Dual watch on/off"
                                } else {
                                    "Sub receiver on/off (requires the K3 sub receiver)"
                                },
                            )
                            .clicked()
                            {
                                self.send_cat(if self.sub_on { "SB0;SB;" } else { "SB1;SB;" });
                            }
                            // K3 / KX3: attenuator on / off (a Yaesu has its own under VFO B)
                            if !yaesu {
                                let on = self.rig_state.lock().unwrap().atten;
                                if widgets::pill_button(ui, "ATT", on == Some(true), "Attenuator on / off, lit from the radio's own state")
                                    .clicked()
                                {
                                    self.rig_state.lock().unwrap().atten = Some(on != Some(true));
                                    self.send_cat(if on == Some(true) { "RA00;RA;" } else { "RA01;RA;" });
                                }
                            }
                        });
                    })
                    .response
                    .rect;

                    let b_card = widgets::vfo_card(
                        ui,
                        dark,
                        "B",
                        freq_b,
                        self.tune_target == TuneTarget::B,
                        b_role,
                        &b_info,
                        self.vfo_locked(TuneTarget::B),
                    );
                    let (b_resp, b_step) = (b_card.resp, b_card.wheel_step);
                    b_card_rect = b_resp.rect;
                    if b_card.lock_clicked {
                        self.toggle_lock(TuneTarget::B);
                    }
                    if b_resp.clicked() {
                        self.tune_target = TuneTarget::B;
                    }
                    if b_resp.double_clicked() && !self.vfo_locked(TuneTarget::B) {
                        let (band, mode) = self.vfo_band_mode(TuneTarget::B);
                        self.freq_dialog = Some(FreqDialog::new(TuneTarget::B, freq_b, band, mode));
                    }
                    // Mouse wheel over the card tunes VFO B directly
                    if b_resp.hovered() {
                        self.wheel_tune_vfo(ctx, TuneTarget::B, freq_b, b_step);
                    }

                    // Speakers: 1 or 2. Not highlighted: the K3 cannot report the setting, so
                    // the app only knows what it last sent.
                    let two = self.config.two_speakers;
                    if k3 && widgets::pill_button(
                        ui,
                        "SPKRS",
                        false,
                        &format!(
                            "{}\nThe K3 cannot report its speaker setting, so a change made at the radio is not shown here.",
                            match two {
                                Some(true) => "Last set from this app: 2 speakers. Click for 1.",
                                Some(false) => "Last set from this app: 1 speaker. Click for 2.",
                                None => "Not set from this app yet. Click for 2 speakers.",
                            }
                        ),
                    )
                    .clicked()
                    {
                        self.set_two_speakers(two != Some(true));
                    }

                    // The compass, at the right edge (drawn over this row and those under it).
                    // In a window too narrow for that, after the rest.
                    let x = (row_rect.right() - slot_w).max(ui.cursor().min.x);
                    self.compass_slot = self.rotator_shown().then(|| {
                        egui::Rect::from_min_size(
                            egui::pos2(x, row_rect.top()),
                            egui::vec2(slot_w, widgets::VFO_CARD_H),
                        )
                    });
                },
            );

            // Row 1b: the filter control under VFO A (when the K3 LCD, which has its own, is
            // not shown), and NR / NB / NTCH under the centre buttons
            if a_card_rect.is_positive() && centre_col_rect.is_positive() {
                ui.add_space(3.0);
                let (row, _) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width(), widgets::PILL_H),
                    egui::Sense::hover(),
                );
                if !self.config.lcd_shown() {
                    let rect = egui::Rect::from_center_size(
                        egui::pos2(a_card_rect.center().x, row.center().y),
                        egui::vec2(a_card_rect.width(), 18.0),
                    );
                    self.filter_control(ui, ctx, rect, dark, TuneTarget::A);
                    // VFO B's own filter (K3: B has its own, set through BSET)
                    if self.config.radio == Radio::K3 && b_card_rect.is_positive() {
                        let rect = egui::Rect::from_center_size(
                            egui::pos2(b_card_rect.center().x, row.center().y),
                            egui::vec2(b_card_rect.width(), 18.0),
                        );
                        self.filter_control(ui, ctx, rect, dark, TuneTarget::B);
                    }
                }
                // (a Yaesu has a fourth button, ATT, under VFO B)
                let mut buttons = centre_col_rect.x_range();
                if self.config.radio.is_yaesu() {
                    buttons.max += ui.spacing().item_spacing.x + ATT_W;
                }
                // and the RF power readout after them (K3 / KX3: under ATT; Yaesu: right of
                // its ATT)
                buttons.max += ui.spacing().item_spacing.x + widgets::PILL_W;
                let mut btn_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(egui::Rect::from_x_y_ranges(buttons, row.y_range()))
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                );
                self.noise_buttons(&mut btn_ui);
                self.power_readout(&mut btn_ui, ctx);
                let mut cmp_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(egui::Rect::from_x_y_ranges(mic_col_rect.x_range(), row.y_range()))
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                );
                self.level_box(&mut cmp_ui, ctx, Level::Comp);
            }

            ui.add_space(2.0);

            if let (Some(rect), Some(which)) = (classic, self.config.classic_meter) {
                if twin_s {
                    let (needle, dial) = meters::dial(which, &mut self.meters, &readings);
                    twin::paint_s_meter(ui.painter(), rect, dark, needle, &dial);
                } else {
                    meters::draw_classic_meter(ui.painter(), rect, which, &mut self.meters, &readings);
                }
            }

            // What the mouse tunes, with the cursor readout above it: at the far left, over
            // the TX / RX badge (click-to-tune is a panadapter feature, P3 or I/Q)
            // With the classic meter there, it goes under SPKRS (the others, which have none:
            // under VFO B).
            let (tgt_label, tgt_color) = match self.active_marker {
                ActiveMarker::A => ("MKR A", TuneTarget::A.ui_color(dark)),
                ActiveMarker::B => ("MKR B", TuneTarget::A.ui_color(dark)),
                ActiveMarker::None => {
                    (self.tune_target.label(), self.tune_target.ui_color(dark))
                }
            };
            let moved = classic.is_some() && classic_beside;
            if self.config.pan_shown() && moved {
                let what = if self.mouse_target_locked() { "Locked" } else { "Mouse" };
                // Under SPKRS on a K3, whose VFO B has its filter under it (MIC has the sound
                // levels under it)
                let (at, align) = if self.config.radio == Radio::K3 {
                    let x = b_card_rect.right() + gap + widgets::PILL_W / 2.0;
                    (egui::pos2(x, b_card_rect.bottom() + 2.0), egui::Align2::CENTER_TOP)
                } else {
                    (b_card_rect.right_bottom() + egui::vec2(-4.0, 4.0), egui::Align2::RIGHT_TOP)
                };
                // (between the twins only what the VFO card's MOUSE does not say already)
                let plain = twin_s && self.active_marker == ActiveMarker::None && !self.mouse_target_locked();
                let r = if plain {
                    egui::Rect::from_min_size(at, egui::Vec2::ZERO)
                } else {
                    ui.painter().text(
                        at,
                        align,
                        format!("{}: {}", what, tgt_label),
                        egui::FontId::proportional(11.0),
                        tgt_color,
                    )
                };
                if let Some(h_freq) = self.hover_freq {
                    ui.painter().text(
                        egui::pos2(at.x, r.bottom()),
                        align,
                        widgets::format_freq(h_freq),
                        egui::FontId::monospace(11.0),
                        widgets::dim(),
                    );
                }
            }
            if self.config.pan_shown() && !moved {
                let left = ui.max_rect().left() + 2.0;
                let mut y = ui.cursor().min.y - 3.0;
                let mouse = if self.mouse_target_locked() {
                    format!("Mouse tunes: {} (locked)", tgt_label)
                } else {
                    format!("Mouse tunes: {} (click / drag / scroll)", tgt_label)
                };
                let r = ui.painter().text(
                    egui::pos2(left, y),
                    egui::Align2::LEFT_BOTTOM,
                    mouse,
                    egui::FontId::proportional(11.0),
                    tgt_color,
                );
                y = r.top() - 1.0;
                if let Some(h_freq) = self.hover_freq {
                    ui.painter().text(
                        egui::pos2(left, y),
                        egui::Align2::LEFT_BOTTOM,
                        format!("Cursor: {}", widgets::format_freq(h_freq)),
                        egui::FontId::monospace(11.0),
                        widgets::dim(),
                    );
                }
            }

            // Row 2: TX / RX, then the menus and view toggles (the compass hangs over the
            // right of the row)
            let menu_from = if twin_s { twin_w } else { 0.0 };
            let compact = ui.available_width() - compass_w - menu_from < self.menu_row_w;
            let menu_row = ui.horizontal(|ui| {
                ui.add_space(menu_from);
                // TX / RX Indicator Badge
                let (badge_txt, badge_bg) = if is_tx {
                    (" TX ", egui::Color32::from_rgb(210, 45, 45))
                } else {
                    (" RX ", egui::Color32::from_rgb(45, 135, 75))
                };
                ui.label(
                    egui::RichText::new(badge_txt)
                        .strong()
                        .monospace()
                        .size(14.0)
                        .color(egui::Color32::WHITE)
                        .background_color(badge_bg),
                );
                ui.separator();

                ui.horizontal(|ui| {
                    // GPA100 amplifier: on = follow VFO A's band over Bluetooth. Green when
                    // linked, amber while connecting.
                    // (with a KPA500 the button opens that one's window)
                    let kpa = self.kpa_view();
                    if let Some(v) = &kpa {
                        let (color, tip) = match v {
                            v if !v.on => (egui::Color32::GRAY, "does not answer"),
                            v if v.fault != 0 => (egui::Color32::from_rgb(230, 70, 70), "FAULT"),
                            v if v.operate => (egui::Color32::from_rgb(60, 190, 110), "OPER"),
                            _ => (egui::Color32::from_rgb(230, 170, 40), "STBY"),
                        };
                        let text = egui::RichText::new(" AMP ").color(if self.kpa_open { ui.visuals().strong_text_color() } else { color });
                        let tip = format!("{}: {}", v.kind.name(), tip);
                        if ui.selectable_label(self.kpa_open, text).on_hover_text(tip).clicked() {
                            self.kpa_open = !self.kpa_open;
                            if !self.kpa_open {
                                self.kpa_settle = KPA_SETTLE;
                                self.config.save(); // (where its window was)
                            }
                        }
                    }
                    let amp_on = self.config.amp_enabled;
                    let mut amp_text = egui::RichText::new(" AMP ");
                    if amp_on {
                        amp_text = amp_text.color(if self.amp.is_ready() {
                            egui::Color32::from_rgb(60, 190, 110)
                        } else {
                            egui::Color32::from_rgb(230, 170, 40)
                        });
                    }
                    let amp_tip = match &self.config.amp_address {
                        None => "Xiegu GPA100 amplifier over Bluetooth: link it in Setup first"
                            .to_string(),
                        Some(_) if amp_on => format!(
                            "Xiegu GPA100: {}{}",
                            self.amp.status_text(),
                            if self.config.amp_ptt_ble { " (PTT over Bluetooth)" } else { "" }
                        ),
                        Some(_) => "Xiegu GPA100: off. Click to follow VFO A's band".to_string(),
                    };
                    // (only on a rig that has the GPA100: Setup's "Use with this rig")
                    if kpa.is_none()
                        && self.config.gpa_used
                        && !self.config.remote_on
                        && ui.selectable_label(amp_on, amp_text).on_hover_text(amp_tip).clicked()
                    {
                        match self.config.amp_address.clone() {
                            // Nothing linked yet: the amp is set up in Setup
                            None => self.setup_open = true,
                            Some(addr) => {
                                self.config.amp_enabled = !amp_on;
                                if self.config.amp_enabled {
                                    self.amp.connect(&addr);
                                } else {
                                    self.amp.disconnect();
                                }
                                self.config.save();
                            }
                        }
                    }
                    // ATU-100 tuner: opens its window. Green when linked, amber while connecting.
                    // (only on a rig that has it: Setup's "Use with this rig")
                    if self.config.atu_used && !self.config.remote_on {
                        let tip = match &self.config.atu_address {
                            None => "ATU-100 tuner over Bluetooth: link it in Setup first".to_string(),
                            Some(_) => format!("ATU-100 tuner: {}", self.atu.status_text()),
                        };
                        let color = if self.atu_open { ui.visuals().strong_text_color() } else { widgets::readable(self.atu_color()) };
                        let text = egui::RichText::new(" Tuner ").color(color);
                        if ui.selectable_label(self.atu_open, text).on_hover_text(tip).clicked() {
                            if self.config.atu_address.is_none() {
                                self.setup_open = true;
                            } else {
                                self.atu_open = !self.atu_open;
                                if !self.atu_open {
                                    self.atu_settle = KPA_SETTLE;
                                    self.config.save(); // (where its window was)
                                }
                            }
                        }
                    }
                    // The antenna switch and the KAT500 (only on a rig that has them)
                    let (switch, kat) = self.station_has();
                    let analyzer = !self.config.remote_on;
                    let name = if compact { "Ant ⏷" } else { "Antennas ⏷" };
                    let any = [station::Device::Switch, station::Device::Kat500].iter().any(|&d| self.station.is_open(d));
                    let name = egui::RichText::new(name);
                    let name = if any || self.ana.open { name.color(ui.visuals().strong_text_color()).strong() } else { name };
                    if switch || kat || analyzer {
                        ui.menu_button(name, |ui| {
                            for (device, shown, text, tip) in [
                                (station::Device::Switch, switch, "Antenna Selector", "WR9R antenna switch (its own window)"),
                                (station::Device::Kat500, kat, "KAT500", "Elecraft KAT500 tuner (its own window)"),
                            ] {
                                let open = self.station.is_open(device);
                                if shown && ui.selectable_label(open, text).on_hover_text(tip).clicked() {
                                    self.station.toggle(device);
                                    if open {
                                        self.config.save(); // (where its window was)
                                    }
                                    ui.close_menu();
                                }
                            }
                            let tip = "Sweeps the SWR over part of the band (transmits)";
                            if analyzer && ui.selectable_label(self.ana.open, "Antenna Analyzer").on_hover_text(tip).clicked() {
                                self.ana_toggle();
                                ui.close_menu();
                            }
                        });
                    }

                    self.enter_log_toggle(ui, compact);
                    self.lightning_menu(ui);
                    // DX spot feeds (N3FJP / cluster / POTA) for the panadapter flags
                    if self.config.pan_shown() {
                        self.spots_menu(ui);
                    }
                    // The deck: under a panadapter, the meters, the LCD or nothing; without
                    // one, what fills the window. None polls no meters, so the radio is
                    // asked the least (best for digital modes).
                    let current = self.config.deck_view();
                    let mut chosen = current;
                    if !compact {
                        ui.label("Deck:");
                    }
                    egui::ComboBox::from_id_salt("deck_combo")
                        .width(110.0)
                        .selected_text(match current {
                            DeckView::None if compact => "No deck",
                            _ => current.label(),
                        })
                        .show_ui(ui, |ui| {
                            for &v in self.config.deck_choices() {
                                ui.selectable_value(&mut chosen, v, v.label());
                            }
                        })
                        .response
                        .on_hover_text(
                            "What the deck shows. With None here and for Gauge, the app polls the \
                             radio the least (best for digital modes).",
                        );

                    // The meter in the upper left corner, with any deck
                    if !compact {
                        ui.label("Gauge:");
                    }
                    let mut gauge = self.config.classic_meter;
                    egui::ComboBox::from_id_salt("gauge_combo")
                        .width(95.0)
                        .selected_text(gauge.map_or(if compact { "No gauge" } else { "None" }, ClassicMeter::label))
                        .show_ui(ui, |ui| {
                            for v in ClassicMeter::ALL {
                                ui.selectable_value(&mut gauge, Some(v), v.label());
                            }
                            ui.selectable_value(&mut gauge, None, "None");
                        })
                        .response
                        .on_hover_text(
                            "A meter in the upper left corner, with any deck: the signal in \
                             receive, and the SWR or the power (PO) in transmit.",
                        );
                    if chosen != current || gauge != self.config.classic_meter {
                        if chosen != current {
                            self.config.set_deck_view(chosen);
                        }
                        self.config.classic_meter = gauge;
                        self.sync_display_flags();
                        self.config.save();
                    }

                    // (between the twin meters the row is shorter: both in a menu)
                    if twins {
                        ui.menu_button("View ⏷", |ui| self.view_menu(ui, ctx)).response.on_hover_text("Stay on top, light / dark theme");
                        return;
                    }
                    if ui
                        .checkbox(&mut self.config.stay_on_top, if compact { "On Top" } else { "Stay on Top" })
                        .changed()
                    {
                        ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
                            if self.config.stay_on_top {
                                egui::WindowLevel::AlwaysOnTop
                            } else {
                                egui::WindowLevel::Normal
                            },
                        ));
                        self.config.save();
                    }

                    let theme_btn = match (self.config.dark_mode, compact) {
                        (true, false) => "☀ Light",
                        (false, false) => "🌙 Dark",
                        (true, true) => "☀",
                        (false, true) => "🌙",
                    };
                    if ui.button(theme_btn).on_hover_text("Light / dark theme").clicked() {
                        self.config.dark_mode = !self.config.dark_mode;
                        Self::apply_theme(ctx, self.config.dark_mode);
                        self.config.save();
                    }
                });
            });
            let w = menu_row.response.rect.width() - menu_from;
            if compact || !twins {
                self.menu_row_least = if compact { w } else { 0.0 };
            }
            let (switch, kat) = self.station_has();
            let saves = MENU_ROW_SAVES + if switch { 32.0 } else { 0.0 } + if kat { 24.0 } else { 0.0 };
            self.menu_row_w = if compact { w + saves } else { w };
            // The compass hangs below the top rows: start the spectrum under it
            if let Some(slot) = self.compass_slot {
                let h = if twins { twin::SIZE.y } else { COMPASS_D + 2.0 * COMPASS_PAD };
                let short = slot.min.y + h + 2.0 - ui.cursor().min.y;
                if short > 0.0 {
                    ui.add_space(short);
                }
            }
            ui.add_space(4.0);
        });

        // 5. Bottom Control Deck: Triple Analog Meters, CW Decode Bar, & Rig Controls
        egui::TopBottomPanel::bottom("control_deck").show(ctx, |ui| {
            ui.add_space(6.0);

            // Optional K3 Triple Analog Meter Row
            // With a P3, the deck holds the meters or the K3 LCD (without one, both sit in
            // the central panel instead)
            if self.config.pan_shown() {
                match self.config.deck_view() {
                    DeckView::Meters => {
                        meters::draw_meter_row(ui, self.config.dark_mode, &self.meters, &readings);
                        ui.add_space(4.0);
                    }
                    DeckView::Lcd | DeckView::LcdMeters => {
                        let r = ui.available_rect_before_wrap();
                        let rect = egui::Rect::from_min_size(
                            r.min,
                            egui::vec2(r.width(), DECK_LCD_H),
                        );
                        self.lcd_widget(ui, ctx, rect, live);
                        ui.add_space(4.0);
                    }
                    DeckView::Audio => {
                        let r = ui.available_rect_before_wrap();
                        let rect = egui::Rect::from_min_size(r.min, egui::vec2(r.width(), DECK_AUDIO_H));
                        self.audio_deck(ui, ctx, rect, live.is_tx);
                        ui.add_space(4.0);
                    }
                    DeckView::Skimmer => {
                        let r = ui.available_rect_before_wrap();
                        let rect = egui::Rect::from_min_size(r.min, egui::vec2(r.width(), DECK_SKIM_H));
                        self.skimmer_deck(ui, rect, live.is_tx);
                        ui.add_space(4.0);
                    }
                    DeckView::None => {}
                }
            }

            // Log line: N3FJP's entry boxes, while linked to N3FJP
            if self.config.log_line_shown && self.n3fjp.is_connected() {
                // (a laptop fills in POWER itself, through the same link)
                let fill = self.config.log_power_auto && self.base.peer().is_none();
                let power = self.log_power_now.clone().filter(|_| fill);
                let needed = self.log_line_country();
                let ev = self
                    .log_line
                    .show(ui, &self.n3fjp, &mut self.config.log_exch_boxes, power, needed, self.config.needed_alert);
                if ev.took_key {
                    self.log_line_took_key = true;
                }
                if ev.logging {
                    self.log_note = Some(("Logging…".to_string(), true, Instant::now()));
                }
                if ev.cleared {
                    self.serial_unsend();
                    self.log_note = Some(("Entry cleared".to_string(), true, Instant::now()));
                }
                if ev.exch_changed {
                    self.config.save();
                }
                ui.add_space(4.0);
            }

            // CW messages (F1-F10), keyboard sending and keyer speed, in CW / DATA modes
            if self.config.remote_on && self.link.is_connected() && self.cw_decode_mode() && !self.remote_may_tx(false) {
                ui.label(
                    egui::RichText::new(
                        "CW and TUNE are off here: tick \"The remote may transmit\" in Setup at the base (under Remote)",
                    )
                    .color(widgets::readable(egui::Color32::from_rgb(230, 170, 40))),
                );
                ui.add_space(2.0);
            }
            if self.config.remote_on && self.voice_mode() && self.remote_may_tx(false) {
                self.ptt_row(ui);
            }
            if self.config.remote_on && self.link.is_connected() {
                self.programs_row(ui);
                self.link_row(ui);
            }
            // SPLIT across two bands: said once it stays so (VFO B may just be following VFO A)
            let split = self.rig_state.lock().unwrap().split_bands();
            self.station.split_bands = split.is_some();
            match split {
                None => self.split_since = None,
                Some(why) => {
                    if self.split_since.get_or_insert_with(Instant::now).elapsed() >= SPLIT_SAID {
                        ui.label(
                            egui::RichText::new(format!(
                                "\u{26a0} {why}. TUNE and apps' PTT are off: turn SPLIT off, or put both VFOs on one band."
                            ))
                            .strong()
                            .color(widgets::readable(egui::Color32::from_rgb(230, 70, 70))),
                        );
                        ui.add_space(2.0);
                    }
                }
            }
            if self.app_audio_on() {
                self.app_audio_row(ui);
            }
            if self.cw_mode_ok() || self.cw_type_open || self.cw.active_within(Duration::ZERO) {
                self.cw_bar(ui);
                ui.add_space(2.0);
            }

            // CW Decode Ticker Bar (TB; command, or our own decoder), in CW mode only — strictly bounded inside
            // window width
            if self.cw_decode_mode() {
                ui.horizontal(|ui| {
                    let body = egui::TextStyle::Body.resolve(ui.style()).size * CW_DECODE_SCALE;
                    let cw_btn = ui.selectable_label(
                        self.config.cw_decode_enabled,
                        egui::RichText::new("CW Decode").size(body),
                    );
                    if cw_btn.clicked() {
                        // sync_cw_decode turns the decoder on or off to match
                        self.config.cw_decode_enabled = !self.config.cw_decode_enabled;
                        self.sync_cw_decode(ui.ctx());
                        self.config.save();
                    }
                    let remote = self.config.remote_on;
                    let ours = self.cw_from_audio() || remote;
                    let listener = self.cw_listener.status();
                    let base = self.link.info().filter(|_| remote).unwrap_or_default();
                    if ours {
                        // The speed heard
                        let wpm = if remote { base.cw_wpm.map(|w| w as f32) } else { listener.heard.wpm };
                        let (wpm, tip) = match wpm {
                            Some(w) => (
                                format!("{:>2.0} WPM", w),
                                if remote {
                                    "The sender's speed".to_string()
                                } else {
                                    format!("The sender's speed; the tone is at {:.0} Hz", listener.heard.tone_hz)
                                },
                            ),
                            None => ("-- WPM".to_string(), "The sender's speed, when CW is heard".to_string()),
                        };
                        ui.label(egui::RichText::new(wpm).monospace().size(body)).on_hover_text(tip);
                    }

                    let clear_btn_width = 52.0 * CW_DECODE_SCALE;
                    let spacing = ui.spacing().item_spacing.x;
                    let frame_h_margin = 8.0; // 8.0 left + 8.0 right = 16.0 total

                    // Account for the Clear button, spacing before it, and the frame's left/right inner margins
                    // (not the whole width: the newest text, at its right end, is to stay in sight)
                    let ticker_width = ((ui.available_width() - clear_btn_width - spacing - (frame_h_margin * 2.0))
                        * CW_DECODE_WIDTH)
                        .max(100.0);

                    let ticker_bg = if self.config.dark_mode {
                        egui::Color32::from_rgb(16, 18, 22)
                    } else {
                        egui::Color32::from_rgb(230, 234, 240)
                    };
                    let ticker_fg = if !self.config.cw_decode_enabled {
                        egui::Color32::GRAY
                    } else if self.config.dark_mode {
                        egui::Color32::from_rgb(110, 235, 150)
                    } else {
                        egui::Color32::from_rgb(15, 100, 45)
                    };

                    // Dynamically trim tail characters to fit available pixel width (~7.5 px/char)
                    let max_chars = (ticker_width / (7.5 * CW_DECODE_SCALE)).max(12.0) as usize;
                    let mut call_clicked = None;
                    // (a message is not something to click on)
                    let live = !cw_text.is_empty();
                    let display_cw = if !self.config.cw_decode_enabled && cw_text.is_empty() {
                        "CW decode OFF".to_string()
                    } else if remote && self.config.cw_decode_enabled && !base.cw_problem.is_empty() {
                        format!("⚠ {}", base.cw_problem)
                    } else if ours && !remote && self.config.cw_audio_in.is_empty() {
                        "Choose the radio's sound input in Setup".to_string()
                    } else if ours && !remote && self.config.cw_decode_enabled && !listener.ok && !listener.text.is_empty() {
                        format!("⚠ {}", listener.text)
                    } else if ours && cw_text.is_empty() {
                        "Listening for CW...".to_string()
                    } else if cw_text.is_empty() {
                        "Waiting for decoded CW text (TB;)...".to_string()
                    } else {
                        let char_count = cw_text.chars().count();
                        if char_count > max_chars {
                            cw_text.chars().skip(char_count - max_chars).collect()
                        } else {
                            cw_text
                        }
                    };

                    egui::Frame::none()
                        .fill(ticker_bg)
                        .rounding(4.0)
                        .inner_margin(egui::Margin::symmetric(frame_h_margin, 5.0 * CW_DECODE_SCALE))
                        .show(ui, |ui| {
                            ui.set_width(ticker_width);
                            ui.set_max_width(ticker_width);
                            let size = 12.5 * CW_DECODE_SCALE;
                            let h = ui.fonts(|f| f.row_height(&egui::FontId::monospace(size)));
                            let (r, _) = ui.allocate_exact_size(egui::vec2(ticker_width, h), egui::Sense::hover());
                            let id = ui.id().with("cw_text");
                            if let Some(widgets::Clicked::Call(c)) =
                                widgets::cw_line(ui, r, id, &display_cw, size, ticker_fg, live, false)
                            {
                                call_clicked = Some(c);
                            }
                        });

                    if let Some(c) = call_clicked {
                        self.log_call(&c);
                    }

                    if ui
                        .add_sized(
                            [clear_btn_width, 22.0 * CW_DECODE_SCALE],
                            egui::Button::new(egui::RichText::new("Clear").size(body)),
                        )
                        .clicked()
                    {
                        if let Ok(mut st) = self.rig_state.lock() {
                            st.cw_text.clear();
                        }
                        if remote {
                            self.link.clear_cw();
                        }
                    }
                });
            }

            ui.separator();

            // Row 1: Setup button, status lights & Exit
            ui.horizontal(|ui| {
                if ui
                    .selectable_label(self.setup_open, "  Setup...  ")
                    .on_hover_text("Radio COM port, video source and the Hamlib network server")
                    .clicked()
                {
                    self.setup_open = !self.setup_open;
                }
                let place = if self.config.remote_on {
                    format!("Remote of {}", self.config.remote_host.trim())
                } else {
                    format!("COM {} @ {}", self.config.comm_port, self.config.comm_rate)
                };
                ui.label(egui::RichText::new(place).small().dim());
                if self.config.remote_on || (!self.config.pc_speaker.is_empty() && !self.config.cw_audio_in.is_empty()) {
                    self.sound_controls(ui);
                }
                if let Some(note) = self.link.note().filter(|_| self.config.remote_on) {
                    ui.label(egui::RichText::new(note).small().color(widgets::readable(egui::Color32::from_rgb(230, 170, 40))));
                }
                if self.base.is_running() {
                    ui.separator();
                    if let Some(peer) = self.base.peer() {
                        let (what, color) = match self.base.keyed() {
                            Some(k) => (k.label(), widgets::TX_COLOR),
                            None => ("", egui::Color32::from_rgb(60, 190, 110)),
                        };
                        ui.label(egui::RichText::new(format!("Remote: {} {}", peer, what)).small().color(widgets::readable(color)));
                        if ui
                            .small_button("Disconnect remote")
                            .on_hover_text("Send it away and keep it out until allowed again")
                            .clicked()
                        {
                            self.base.hold(true);
                        }
                    } else if self.base.held() {
                        if ui
                            .small_button("Allow remote")
                            .on_hover_text("The remote was disconnected here: let it in again")
                            .clicked()
                        {
                            self.base.hold(false);
                        }
                    } else {
                        ui.label(egui::RichText::new("Shared, no remote").small().dim());
                    }
                }
                if self.rigctl.is_running() {
                    ui.separator();
                    ui.label(
                        egui::RichText::new(format!(
                            "Hamlib :{}  ({} client{})",
                            self.config.hamlib_port,
                            self.rigctl.client_count(),
                            if self.rigctl.client_count() == 1 {
                                ""
                            } else {
                                "s"
                            }
                        ))
                        .small()
                        .color(widgets::readable(egui::Color32::from_rgb(60, 190, 110))),
                    );
                }
                if self.n3fjp.is_running() {
                    ui.separator();
                    let (text, color) = if self.n3fjp.is_connected() {
                        ("N3FJP linked", egui::Color32::from_rgb(60, 190, 110))
                    } else {
                        ("N3FJP waiting", egui::Color32::from_rgb(230, 170, 40))
                    };
                    ui.label(egui::RichText::new(text).small().color(widgets::readable(color)))
                        .on_hover_text(self.n3fjp.status());
                }
                for (feed, name) in [(&self.cluster, "DXC"), (&self.pota, "POTA")] {
                    if feed.is_running() {
                        ui.separator();
                        let (text, color) = if feed.is_connected() {
                            (format!("{} on", name), egui::Color32::from_rgb(60, 190, 110))
                        } else {
                            (format!("{} waiting", name), egui::Color32::from_rgb(230, 170, 40))
                        };
                        ui.label(egui::RichText::new(text).small().color(widgets::readable(color)))
                            .on_hover_text(feed.status());
                    }
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Exit").clicked() {
                        self.config.save();
                        self.stop_tune_if_active();
                        self.shutdown_rigctl();
                        self.shutdown_n3fjp();
                        self.cluster.stop();
                        self.pota.stop();
                        self.running.store(false, Ordering::SeqCst);
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }

                    // CAT status indicator
                    let cat_dot = if connected {
                        egui::Color32::from_rgb(50, 205, 50)
                    } else {
                        egui::Color32::from_rgb(220, 60, 60)
                    };
                    ui.label(egui::RichText::new(&status_msg).small().dim());
                    ui.colored_label(widgets::readable(cat_dot), "●");

                    // Video capture status indicator (P3 only)
                    if self.config.p3_present {
                        ui.separator();
                        let vid_dot = if self.video_connected {
                            egui::Color32::from_rgb(50, 205, 50)
                        } else {
                            egui::Color32::from_rgb(230, 150, 40)
                        };
                        ui.label(egui::RichText::new(&self.video_status_msg).small().dim());
                        ui.colored_label(widgets::readable(vid_dot), "●");
                    } else if self.config.iq_active() {
                        ui.separator();
                        let (msg, ok) = self.iq.status();
                        let dot = if ok {
                            egui::Color32::from_rgb(50, 205, 50)
                        } else {
                            egui::Color32::from_rgb(230, 150, 40)
                        };
                        ui.label(egui::RichText::new(msg).small().dim());
                        ui.colored_label(widgets::readable(dot), "●");
                    }
                });
            });

            // Rows 2 and 3 (span and markers) drive the P3; the I/Q display has the span row
            if self.config.pan_shown() {
                ui.separator();

                // Row 2: Span Controls
                let iq_rate = self.iq_rate();
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("SPAN:").strong());
                    let scope = self.config.iq_active() && self.config.iq_source == IqSource::Scope;
                    if scope {
                        // The radio's own spans: the display follows what its frames report
                        for (label, span, n) in ft710::SPANS {
                            if ui
                                .selectable_label(2 * self.span_hz == span, format!("  {}  ", label))
                                .clicked()
                            {
                                self.send_cat(&format!("~SS05{}0000;", n));
                            }
                        }
                        // (the base averages)
                        let avg: &[u32] = if self.config.remote_on { &[] } else { &[1, 2, 4, 8, 16, 32] };
                        if !avg.is_empty() {
                            ui.separator();
                            ui.label(egui::RichText::new("AVG:").strong());
                        }
                        for &n in avg {
                            if ui
                                .selectable_label(self.config.scope_avg == n, format!(" {} ", n))
                                .on_hover_text(
                                    "Scope frames averaged into each waterfall line: more is slower \
                                     and smoother",
                                )
                                .clicked()
                            {
                                self.config.scope_avg = n;
                                self.scope_avg.store(n, Ordering::Relaxed);
                                self.config.save();
                            }
                        }
                    }
                    for (label, scale_val, _, cat) in PANADAPTER_SPANS {
                        if scope {
                            break;
                        }
                        let iq = self.config.iq_active();
                        // I/Q: no wider than the sample rate (a little blank at the edges is fine)
                        if iq && iq_rate.is_some_and(|r| 2 * scale_val > r + 4_000) {
                            continue;
                        }
                        let selected = self.active_span_label == label;
                        if ui
                            .selectable_label(selected, format!("  {}  ", label))
                            .clicked()
                        {
                            self.active_span_label = label.to_string();
                            self.span_hz = scale_val;
                            if iq {
                                self.config.iq_span_hz = scale_val;
                                self.config.save();
                            } else {
                                self.send_cat(cat);
                            }
                        }
                    }
                    if self.config.iq_active() && !scope && self.active_span_label.is_empty() {
                        // Between the buttons, by Ctrl + wheel
                        let _ = ui
                            .selectable_label(true, format!(" {} ", span_text(self.span_hz)))
                            .on_hover_text("Ctrl + mouse wheel over the panadapter zooms in and out");
                    }
                    if self.config.iq_active() && !scope && !self.config.remote_on {
                        ui.separator();
                        if ui
                            .checkbox(self.config.iq_swap_mut(), "Swap I/Q")
                            .on_hover_text(
                                "Mirror the display. Right: signals move left as you tune up, \
                                 and in-band activity shows on the correct side of VFO A.",
                            )
                            .changed()
                        {
                            self.config.save();
                        }
                        // Image balance (sound card only: an RTL-SDR's I/Q needs none)
                        let rtl = self.config.iq_source == IqSource::Rtl;
                        let mut trims_changed = false;
                        if !rtl {
                        let img = self.iq.image();
                        trims_changed |= ui
                            .checkbox(&mut self.config.iq_auto, "Image fix")
                            .on_hover_text(match img.leakage_db {
                                Some(db) => format!(
                                    "Apply the learned image correction (it removes about \
                                     {:.0} dB of leakage).",
                                    -db
                                ),
                                None => "Apply the learned image correction. Nothing learned \
                                         yet: press Learn."
                                    .to_string(),
                            })
                            .changed();
                        let note = self.iq.image_note();
                        if img.learning {
                            if ui
                                .button(format!("Learning… {:.0} s", img.secs))
                                .on_hover_text(
                                    "Learning from strong signals; it stops by itself when the \
                                     correction settles. Click to stop now.",
                                )
                                .clicked()
                            {
                                self.iq.learn(false);
                            }
                            ctx.request_repaint_after(Duration::from_millis(250));
                        } else if ui
                            .button("Learn")
                            .on_hover_text(format!(
                                "Learn the image correction from the signals on screen: best \
                                 on a busy band, with strong signals on both sides. It stops by \
                                 itself (a few seconds to a minute) and is saved.{}",
                                if note.is_empty() { String::new() } else { format!("\n\n{}", note) }
                            ))
                            .clicked()
                        {
                            self.iq.learn(true);
                        }
                        ui.label("Gain");
                        trims_changed |= ui
                            .add(
                                egui::DragValue::new(&mut self.config.iq_gain)
                                    .range(0.5..=2.0)
                                    .speed(0.001)
                                    .fixed_decimals(3),
                            )
                            .on_hover_text("Q level relative to I (drag; double-click to type)")
                            .changed();
                        ui.label("Phase");
                        trims_changed |= ui
                            .add(
                                egui::DragValue::new(&mut self.config.iq_phase_deg)
                                    .range(-45.0..=45.0)
                                    .speed(0.05)
                                    .fixed_decimals(2)
                                    .suffix("°"),
                            )
                            .on_hover_text("Phase trim (drag; double-click to type)")
                            .changed();
                        if ui.small_button("0").on_hover_text("Gain 1, phase 0").clicked() {
                            self.config.iq_gain = 1.0;
                            self.config.iq_phase_deg = 0.0;
                            trims_changed = true;
                        }
                        if let Some(db) = img.leakage_db {
                            ui.label(
                                egui::RichText::new(format!("image −{:.0} dB", -db))
                                    .small()
                                    .dim(),
                            );
                        }
                        }
                        if trims_changed {
                            self.config.save();
                        }
                        if rtl {
                            self.drift_row(ui);
                        }
                    }
                });
            }
            if self.config.p3_present {

                // Row 3: Marker Controls
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("MKR: ").strong());
                    if ui
                        .selectable_label(self.active_marker == ActiveMarker::A, " MKR A ")
                        .clicked()
                    {
                        self.active_marker = ActiveMarker::A;
                        self.send_cat("#MKA1;#MKB0;");
                    }
                    if ui
                        .selectable_label(self.active_marker == ActiveMarker::B, " MKR B ")
                        .clicked()
                    {
                        self.active_marker = ActiveMarker::B;
                        self.send_cat("#MKA0;#MKB1;");
                    }
                    if ui.button("  QSY  ").clicked() {
                        self.send_cat("#QSY1;");
                    }
                    if ui
                        .selectable_label(self.active_marker == ActiveMarker::None, " MKR OFF ")
                        .clicked()
                    {
                        self.active_marker = ActiveMarker::None;
                        self.send_cat("#MKA0;#MKB0;#QSY0;");
                    }
                });
            } else if self.config.iq_active() {
                // Row 3: the I/Q display's markers, kept by the app. MKR A / MKR B toggle
                // their marker; one that comes back returns where it was left (a new one
                // starts on its VFO, or on VFO A if VFO B is off the screen). Both can be on
                // screen; the last one turned on is active: clicks move it and QSY tunes
                // its VFO to it. MKR OFF hides both and leaves QSY with nothing to do.
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("MKR: ").strong());
                    let span = self.span_hz;
                    let start = [freq, if (freq_b - freq).abs() <= span { freq_b } else { freq }];
                    for (idx, mk, label) in
                        [(0usize, ActiveMarker::A, " MKR A "), (1, ActiveMarker::B, " MKR B ")]
                    {
                        let vfo = if idx == 0 { "VFO A" } else { "VFO B" };
                        if ui
                            .selectable_label(self.active_marker == mk, label)
                            .on_hover_text(format!(
                                "Show / hide marker {}. While it is active, clicks and drags \
                                 on the display move it, and QSY tunes {} to it.",
                                if idx == 0 { "A" } else { "B" },
                                vfo
                            ))
                            .clicked()
                        {
                            if self.active_marker == mk {
                                // Off: the other one, if shown, becomes active
                                self.iq_mkr_shown[idx] = false;
                                let other = 1 - idx;
                                self.active_marker = if self.iq_mkr_shown[other] {
                                    if other == 0 { ActiveMarker::A } else { ActiveMarker::B }
                                } else {
                                    ActiveMarker::None
                                };
                            } else {
                                self.iq_mkr_shown[idx] = true;
                                self.iq_mkr[idx].get_or_insert(start[idx]);
                                self.active_marker = mk;
                            }
                        }
                    }
                    let target = match self.active_marker {
                        ActiveMarker::A => self.iq_mkr[0].map(|hz| (hz, "FA", self.lock_a, "VFO A", "A")),
                        ActiveMarker::B => self.iq_mkr[1].map(|hz| (hz, "FB", self.lock_b, "VFO B", "B")),
                        ActiveMarker::None => None,
                    };
                    let qsy = ui
                        .add_enabled(target.is_some(), egui::Button::new("  QSY  "))
                        .on_hover_text(match target {
                            Some((_, _, _, vfo, m)) => format!("Tune {} to marker {}", vfo, m),
                            None => "Turn on MKR A or MKR B first".to_string(),
                        })
                        .on_disabled_hover_text("Turn on MKR A or MKR B first");
                    if qsy.clicked() {
                        if let Some((hz, cmd, locked, _, _)) = target {
                            if !locked {
                                self.send_cat(&format!("{}{:011};{};", cmd, hz, cmd));
                            }
                        }
                    }
                    if ui
                        .selectable_label(
                            self.active_marker == ActiveMarker::None && !self.iq_mkr_shown.contains(&true),
                            " MKR OFF ",
                        )
                        .on_hover_text("Hide both markers (they come back where they were left)")
                        .clicked()
                    {
                        self.active_marker = ActiveMarker::None;
                        self.iq_mkr_shown = [false, false];
                    }
                });
            }

            ui.add_space(4.0);
        });

        // 6 / 7. Side panels: the P3's SCALE and REF sliders, shown only with a P3
        if self.config.iq_active() {
            self.iq_sliders(ctx);
        }
        if self.config.p3_present {
            // 6. Left Panel: RF Scale Slider (10 to 80 dB)
            egui::SidePanel::left("left_slider_panel")
                .resizable(false)
                .exact_width(54.0)
                .show(ctx, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.add_space(6.0);
                        ui.label(egui::RichText::new("SCALE").small().strong());
                        ui.label(
                            egui::RichText::new(format!("{:.0}", self.config.scale_slider)).small(),
                        );
                        let slider_height = (ui.available_height() - 16.0).max(80.0);
                        ui.spacing_mut().slider_width = slider_height;
                        let resp = ui.add(
                            egui::Slider::new(&mut self.config.scale_slider, 10.0..=80.0)
                                .vertical()
                                .show_value(false),
                        );
                        if resp.changed() && self.l_slider_ready {
                            self.ignore_poll_until = Instant::now() + Duration::from_millis(450);
                            let val = self.config.scale_slider.round() as i32;
                            self.send_cat(&format!("#SCL{:03};", val));
                        }
                    });
                });

            // 7. Right Panel: RF Reference Level Slider (-170 to +10 dBm)
            egui::SidePanel::right("right_slider_panel")
                .resizable(false)
                .exact_width(58.0)
                .show(ctx, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.add_space(6.0);
                        ui.label(egui::RichText::new("REF").small().strong());
                        ui.label(egui::RichText::new(format!("{:.0}", self.config.ref_slider)).small());
                        let slider_height = (ui.available_height() - 16.0).max(80.0);
                        ui.spacing_mut().slider_width = slider_height;
                        let resp = ui.add(
                            egui::Slider::new(&mut self.config.ref_slider, -170.0..=10.0)
                                .vertical()
                                .show_value(false),
                        );
                        if resp.changed() && self.r_slider_ready {
                            self.ignore_poll_until = Instant::now() + Duration::from_millis(450);
                            let val = self.config.ref_slider.round() as i32;
                            self.send_cat(&format!("#REF{:03};", val));
                        }
                    });
                });
        }

        // 8. Central Panel: Interactive P3 Panadapter Display, or with no P3 the K3 display
        let central_fill = if self.config.pan_shown() {
            egui::Color32::BLACK
        } else {
            ctx.style().visuals.panel_fill
        };
        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(central_fill))
            .show(ctx, |ui| {
                self.central_rect = Some(ui.max_rect());
                if !self.config.pan_shown() {
                    self.draw_k3_display(ui, ctx, &readings, live);
                    return;
                }
                let avail = ui.available_size();
                let (rect, response) = ui.allocate_exact_size(avail, egui::Sense::click_and_drag());

                // The display centre: VFO A, or on the I/Q display the VFO being tuned (the
                // P3 picture always follows VFO A). Everything that maps the screen to a
                // frequency -- spot flags, markers, the pointer readout, click and drag
                // tuning -- uses this.
                let pan_center = if self.config.iq_active() && self.tune_target == TuneTarget::B {
                    freq_b
                } else {
                    freq
                };

                if self.config.iq_active() {
                    if let Some(update) = self.iq.take_coef_update() {
                        self.config.iq_image = update;
                        self.config.save();
                    }
                    self.iq.set_trims(self.iq_trims());
                    self.iq.set_span(self.span_hz);
                    let spec = self.iq.spectrum();
                    let (status, _) = self.iq.status();
                    if self.config.iq_source == IqSource::Scope {
                        // Show the span the radio is sending
                        if let Some(s) = &spec {
                            self.span_hz = (ft710::named_span(s.rate as i64) / 2).max(1);
                        }
                    }
                    // Where the spectrum's middle is, when it says so
                    let own_center = spec.as_ref().and_then(|s| s.center_hz);
                    // The I/Q data is centred on VFO A; centring the view elsewhere moves the
                    // I/Q zero by the difference.
                    let params = iq::ViewParams {
                        center_hz: pan_center,
                        half_span_hz: self.span_hz as f64,
                        offset_hz: match own_center {
                            Some(c) => (c - pan_center) as f64,
                            None => self.config.iq_offset() as f64 - (pan_center - freq) as f64,
                        },
                        ref_db: self.config.iq_ref_db,
                        range_db: self.config.iq_range_db,
                        bars: self.passband_bars(freq, freq_b),
                        spectrum_frac: self.config.iq_spectrum_frac,
                    };
                    self.iq_view.draw(ui, rect, spec.as_deref(), &params, &status);
                    self.iq_split_handle(ui, rect);
                    for (idx, mk) in [(0usize, ActiveMarker::A), (1, ActiveMarker::B)] {
                        let Some(hz) = self.iq_mkr[idx].filter(|_| self.iq_mkr_shown[idx]) else {
                            continue;
                        };
                        let x = rect.center().x
                            + ((hz - pan_center) as f32 / (2 * self.span_hz.max(1)) as f32)
                                * rect.width();
                        if x < rect.left() || x > rect.right() {
                            continue;
                        }
                        let active = self.active_marker == mk;
                        let col = if idx == 0 {
                            egui::Color32::from_rgb(80, 230, 255)
                        } else {
                            TuneTarget::B.overlay_color()
                        };
                        ui.painter().line_segment(
                            [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())],
                            (if active { 2.0 } else { 1.2 }, col),
                        );
                        let label = format!(
                            "{} {}.{:03}.{:03}",
                            if idx == 0 { "A" } else { "B" },
                            hz / 1_000_000,
                            (hz % 1_000_000) / 1_000,
                            hz % 1_000
                        );
                        let galley = ui.painter().layout_no_wrap(
                            label,
                            egui::FontId::monospace(12.0),
                            egui::Color32::BLACK,
                        );
                        let near_right = x > rect.right() - galley.size().x - 12.0;
                        let anchor = if near_right {
                            egui::Align2::RIGHT_TOP
                        } else {
                            egui::Align2::LEFT_TOP
                        };
                        let pos = egui::pos2(
                            if near_right { x - 3.0 } else { x + 3.0 },
                            rect.top() + 22.0 + 18.0 * idx as f32,
                        );
                        let r = anchor.anchor_size(pos, galley.size());
                        ui.painter().rect_filled(r.expand2(egui::vec2(3.0, 1.0)), 3.0, col);
                        ui.painter().galley(r.min, galley, egui::Color32::BLACK);
                    }
                } else if let Some(tex) = &self.video_texture {
                    ui.painter().image(
                        tex.id(),
                        rect,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        egui::Color32::WHITE,
                    );
                } else {
                    ui.painter().text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        "Waiting for P3 SVGA Video Feed...",
                        egui::FontId::proportional(16.0),
                        egui::Color32::GRAY,
                    );
                }

                // Band edges, under the flags (the P3's picture has the same centre and span)
                if self.config.band_edges {
                    bandedges::draw(ui.painter(), rect, pan_center, self.span_hz);
                }

                // DX spot flags. The video shows the P3 centred on VFO A (the polled
                // frequency), so the flags use that (the I/Q display, its own centre), not
                // the frozen drag anchor.
                let spot_filter = self.config.spot_filter();
                let hovered_spot = if spot_filter.any_shown() {
                    let list = self.spots.visible(self.config.spot_max_age(), &spot_filter);
                    spots::draw_spots(
                        ui.painter(),
                        rect,
                        pan_center,
                        self.span_hz,
                        &list,
                        response.hover_pos(),
                        &|s| self.spot_country(s),
                    )
                } else {
                    None
                };

                // Over the spectrum; clicks go through to it
                if let Some(which) = self.config.classic_meter.filter(|_| classic_over_pan) {
                    let at = egui::Rect::from_min_size(
                        rect.min + egui::vec2(34.0, 22.0),
                        meters::CLASSIC_SIZE,
                    );
                    meters::draw_classic_meter(ui.painter(), at, which, &mut self.meters, &readings);
                }

                // 60 m: how much power is allowed where the radio would transmit
                if self.config.band_edges {
                    let (hz, mode) = {
                        let st = self.rig_state.lock().unwrap();
                        if st.is_split() { (st.frequency_b, st.mode_b) } else { (st.frequency, st.mode_a) }
                    };
                    bandedges::draw_sixty(ui.painter(), rect, pan_center, self.span_hz, hz, mode);
                }

                // The second click of a double-click that started on a spot flag belongs to
                // that flag, wherever it has moved: send the call to N3FJP (making sure the rig
                // is on the spot) instead of tuning to the pointer.
                let spot_double = if response.double_clicked() {
                    self.spot_click
                        .take()
                        .filter(|(_, t)| t.elapsed() < Duration::from_millis(600))
                } else {
                    None
                };
                if let Some((spot, _)) = &spot_double {
                    self.tune_to_spot(spot);
                    let (mode, k3_mode, _) = self.spot_k3_mode(spot);
                    self.pick_call(&spot.call, &mode, k3_mode);
                }

                if response.hovered() {
                    ctx.set_cursor_icon(if hovered_spot.is_some() {
                        egui::CursorIcon::PointingHand
                    } else {
                        egui::CursorIcon::Crosshair
                    });
                }

                if let Some(pos) = response.hover_pos().filter(|_| hovered_spot.is_none()) {
                    let widget_width = rect.width().max(1.0);
                    let center_x = rect.center().x;
                    let scale_per_pixel = (self.span_hz as f32) / widget_width;
                    let offset = (scale_per_pixel * (pos.x - center_x)) as i64 * 2;

                    let mode_offset_hz = self.mode_offset_hz();

                    // While dragging, use the centre frequency frozen at drag start
                    let center_freq = self.drag_anchor.unwrap_or(pan_center);
                    let target_freq = center_freq + offset + mode_offset_hz;
                    self.hover_freq = Some(target_freq);

                    // 1. Draw the vertical cursor line, coloured by what the mouse will set
                    //    (yellow = VFO A / markers, magenta = VFO B)
                    let (target_tag, overlay_col) = match self.active_marker {
                        ActiveMarker::A => ("MKR A", TuneTarget::A.overlay_color()),
                        ActiveMarker::B => ("MKR B", TuneTarget::A.overlay_color()),
                        ActiveMarker::None => {
                            (self.tune_target.label(), self.tune_target.overlay_color())
                        }
                    };
                    ui.painter().line_segment(
                        [
                            egui::pos2(pos.x, rect.top()),
                            egui::pos2(pos.x, rect.bottom()),
                        ],
                        egui::Stroke::new(
                            1.0_f32,
                            egui::Color32::from_rgba_unmultiplied(
                                overlay_col.r(),
                                overlay_col.g(),
                                overlay_col.b(),
                                110,
                            ),
                        ),
                    );

                    // 2. Format target destination + frequency readout
                    let tm = target_freq / 1_000_000;
                    let tk = (target_freq % 1_000_000) / 1_000;
                    let th = target_freq % 1_000;
                    let freq_label = format!("{}: {:02}.{:03}.{:03}", target_tag, tm, tk, th);

                    // 3. Flip label to the left of the line if near the right edge
                    let near_right_edge = pos.x > rect.right() - 155.0;
                    let (text_pos, align) = if near_right_edge {
                        (
                            egui::pos2(pos.x - 6.0, pos.y - 10.0),
                            egui::Align2::RIGHT_BOTTOM,
                        )
                    } else {
                        (
                            egui::pos2(pos.x + 6.0, pos.y - 10.0),
                            egui::Align2::LEFT_BOTTOM,
                        )
                    };

                    // Clamp Y so the label stays visible near the top of the panadapter
                    let clamped_y = text_pos.y.max(rect.top() + 24.0);
                    let draw_pos = egui::pos2(text_pos.x, clamped_y);

                    let font_id = egui::FontId::monospace(13.0);
                    let galley = ui
                        .painter()
                        .layout_no_wrap(freq_label, font_id, overlay_col);

                    // 4. Draw a semi-transparent dark pill behind the text for contrast
                    let text_rect = align.anchor_size(draw_pos, galley.size());
                    let bg_rect = text_rect.expand2(egui::vec2(6.0, 3.0));
                    ui.painter().rect_filled(
                        bg_rect,
                        3.0,
                        egui::Color32::from_rgba_unmultiplied(15, 17, 22, 210),
                    );
                    ui.painter()
                        .galley(text_rect.min, galley, egui::Color32::WHITE);

                    if response.clicked() && spot_double.is_none() && !self.mouse_target_locked()
                    {
                        self.pan_tune(target_freq);
                    }
                } else if let Some(flag) = &hovered_spot {
                    // Over a spot flag: a click tunes exactly to the spotted frequency and
                    // mode; a double-click (handled above) also puts the call and mode into
                    // N3FJP.
                    self.hover_freq = Some(flag.spot.freq_hz);
                    if response.clicked() && spot_double.is_none() {
                        self.spot_click = Some((flag.spot.clone(), Instant::now()));
                        self.tune_to_spot(&flag.spot);
                    }
                } else {
                    self.hover_freq = None;
                }

                // Click-and-drag tuning: hold the left button and move; the selected VFO
                // (or marker) follows the pointer. Throttled to ~25 updates/s, with a final
                // exact update on release.
                if response.drag_started_by(egui::PointerButton::Primary)
                    && !self.mouse_target_locked()
                {
                    // The display re-centres as the VFO moves, so freeze the centre
                    // frequency for the whole drag to avoid a feedback loop.
                    self.drag_anchor = Some(pan_center);
                    self.drag_wanted = None;
                    self.drag_last_freq = None;
                }
                if let Some(anchor) = self.drag_anchor {
                    if response.dragged_by(egui::PointerButton::Primary) {
                        ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
                        if let Some(pos) = response.interact_pointer_pos() {
                            let x = pos.x.clamp(rect.left(), rect.right());
                            let scale_per_pixel = (self.span_hz as f32) / rect.width().max(1.0);
                            let offset = (scale_per_pixel * (x - rect.center().x)) as i64 * 2;
                            let f = (anchor + offset + self.mode_offset_hz()).max(0);
                            self.drag_wanted = Some(f);
                            if self.drag_last_freq != Some(f)
                                && self.drag_last_send.elapsed() >= Duration::from_millis(40)
                            {
                                self.pan_tune(f);
                                self.drag_last_freq = Some(f);
                                self.drag_last_send = Instant::now();
                            }
                        }
                    } else {
                        // Released: make sure the final position is sent exactly
                        if let Some(f) = self.drag_wanted {
                            if self.drag_last_freq != Some(f) {
                                self.pan_tune(f);
                            }
                        }
                        self.drag_anchor = None;
                        self.drag_wanted = None;
                        self.drag_last_freq = None;
                    }
                }

                if response.hovered() && (ctx.input(|i| i.modifiers.command) || platform::ctrl_is_down()) {
                    // (no tuning with Ctrl down, and no zoom under a drag)
                    if self.drag_anchor.is_none() {
                        self.zoom(wheel_notches(ctx));
                    }
                } else if response.hovered() && !self.mouse_target_locked() {
                    let scroll_y = ctx.input(|i| i.raw_scroll_delta.y);
                    match (self.tune_target, scroll_y > 0.0, scroll_y < 0.0) {
                        (TuneTarget::A, true, _) => self.send_cat("UP3;FA;"),
                        (TuneTarget::A, _, true) => self.send_cat("DN3;FA;"),
                        (TuneTarget::B, true, _) => self.send_cat("UPB3;FB;"),
                        (TuneTarget::B, _, true) => self.send_cat("DNB3;FB;"),
                        _ => {}
                    }
                }
            });

        // Rotator compass (PstRotatorAz) with AUTO/MAN, GO and STOP, at the right edge
        self.rotator_frame(ctx);
        // Earlier QSOs with the call in the log line, over the spectrum
        self.call_history_frame(ctx);

        // 9a. WR9R antenna switch and KAT500, each in its own window
        let (switch, kat) = self.station_has();
        let here = !self.config.remote_on;
        self.station.set_used(switch && here, kat && here);
        let mut save = self.station.show(station::Device::Switch, switch, ctx, &mut self.config);
        save |= self.station.show(station::Device::Kat500, kat, ctx, &mut self.config);
        if save {
            self.config.save();
        }
        self.kpa_frame();
        self.power_frame();
        self.pc_speaker_frame();
        self.kpa_window(ctx);
        self.ana_frame();
        self.ana_window(ctx);
        self.atu_frame();
        self.atu_window(ctx);
        // IP connected switch / KAT500: set them for VFO A's band when it changes.
        // The band comes from VFO A's frequency (never VFO B), falling back to the
        // radio's BN only when VFO A is outside the ham bands.
        let (k3_band, vfo_a) = self
            .rig_state
            .lock()
            .ok()
            .filter(|st| st.connected)
            .map(|st| {
                let band = rigctl::band_of_hz(st.frequency).or(st.band_a);
                (band, Some(st.frequency))
            })
            .unwrap_or((None, None));
        // Above 6 m the HF antenna switch and tuner are left as they were: no band, no
        // frequency
        // At a remote these belong to the base
        let (k3_band, vfo_a) = if self.config.remote_on { (None, None) } else { (k3_band, vfo_a) };
        let above_6m = vfo_a.is_some_and(|hz| hz > comms::TOP_OF_6M_HZ);
        let (hf_band, hf_hz) = if above_6m { (None, None) } else { (k3_band, vfo_a) };
        self.station.follow_band(hf_band, hf_hz);
        // ...and send it VFO A (kHz) once the VFO settles
        self.station.follow_freq(hf_hz);
        // GPA100: VFO A for its band, and the TX state (sent only with PTT over Bluetooth).
        // Above 6 m the amp is never keyed (see rig_feed).
        let (tx_hz, is_tx) = self.rig_state.lock().map_or((None, false), |st| {
            let tx_hz = if st.tx_vfo_b { st.frequency_b } else { st.frequency };
            (Some(tx_hz), st.connected && st.is_tx && !self.config.remote_on)
        });
        self.amp.feed(vfo_a, tx_hz, is_tx);
        // ATU-100: where it transmits (VFO B in split), as it saves a match under that frequency
        self.atu.feed(vfo_a.and(tx_hz));
        // Keep CAT polling fast while the KAT500 tunes, so TX / power / SWR show at once.
        if self.station.is_tuning() {
            let _ = self.serial_tx.send(SerialCmd::Wake);
        }

        // 9b. Setup window (serial / video settings, Hamlib server)
        self.show_setup_window(ctx);
        self.show_spot_settings_window(ctx);
        self.show_lightning_settings_window(ctx);
        self.poll_lightning(ctx);
        self.show_lightning_popup(ctx);
        self.cw_frame(ctx);
        self.enter_log_frame(ctx);
        self.show_cw_settings_window(ctx);
        self.show_cw_type_window(ctx);

        // 9c. Frequency entry pop-up (drawn last so it sits on top of the panels)
        if self.freq_dialog.is_some() {
            self.show_freq_dialog(ctx);
        }

        self.apply_min_window_size(ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.stop_tune_if_active();
        self.shutdown_rigctl();
        self.shutdown_n3fjp();
        self.rotator.stop();
        self.cluster.stop();
        self.pota.stop();
        self.lightning.stop();
        self.base.stop();
        self.iq.stop();
        self.running.store(false, Ordering::SeqCst);
        self.config.save();
    }
}

fn load_window_icon() -> Option<egui::IconData> {
    let ico_bytes = include_bytes!("../wr9r.ico");
    let img = image::load_from_memory(ico_bytes).ok()?.into_rgba8();
    let (width, height) = img.dimensions();
    Some(egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    })
}

/// A date and time (UTC) for the crash log, without a date library
fn utc_now() -> String {
    utc_at(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()) as i64)
}

fn utc_at(s: i64) -> String {
    let (days, rest) = (s.div_euclid(86400), s.rem_euclid(86400));
    // Days since 1970 to a civil date (Howard Hinnant's algorithm)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{}-{:02}-{:02} {:02}:{:02}:{:02} UTC", y, m, d, rest / 3600, rest / 60 % 60, rest % 60)
}

/// Every panic, in any thread, is added to crash.log beside the settings file: on Windows
/// the program has no console, so the message would otherwise be lost.
fn keep_crash_log() {
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current().name().unwrap_or("unnamed").to_string();
        let entry = format!(
            "{}  {}  thread '{}'\n{}\n{}\n\n",
            utc_now(),
            VERSION,
            thread,
            info,
            std::backtrace::Backtrace::force_capture()
        );
        let path = platform::config_write_path("crash.log");
        // Kept small: a file over 1 MB starts again
        let append = std::fs::metadata(&path).map_or(true, |m| m.len() < 1_000_000);
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(append).write(true).truncate(!append).open(&path) {
            let _ = std::io::Write::write_all(&mut f, entry.as_bytes());
        }
        // (On Windows that would only write it again: stderr goes to the same file)
        if !cfg!(windows) {
            before(info);
        }
    }));
    // Windows: the program has no console, so what would go to stderr is lost. That
    // includes the one line written when it is stopped without a panic (out of memory, a
    // stack overflow): send it to crash.log too.
    #[cfg(windows)]
    {
        use std::os::windows::io::IntoRawHandle;
        extern "system" {
            fn SetStdHandle(which: u32, handle: *mut std::ffi::c_void) -> i32;
        }
        const STD_ERROR_HANDLE: u32 = -12i32 as u32;
        let path = platform::config_write_path("crash.log");
        if let Ok(f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            // The handle stays open for as long as the program runs
            unsafe {
                SetStdHandle(STD_ERROR_HANDLE, f.into_raw_handle());
            }
        }
    }
}

/// Windows: a crash that is no panic (an access violation, say) is written to crash.log
/// too: the fault, where, the thread, and the calls that led there. The addresses come
/// first, as offsets in Radio_Head.exe (looked up later with its .pdb, should anything
/// after them fail in a damaged program), then the same with names.
#[cfg(windows)]
fn catch_native_crashes() {
    use std::ffi::c_void;
    #[repr(C)]
    struct ExceptionRecord {
        code: u32,
        flags: u32,
        next: *mut ExceptionRecord,
        address: *mut c_void,
        params: u32,
        info: [usize; 15],
    }
    #[repr(C)]
    struct ExceptionPointers {
        record: *mut ExceptionRecord,
        context: *mut c_void,
    }
    type Filter = unsafe extern "system" fn(*mut ExceptionPointers) -> i32;
    #[link(name = "kernel32")]
    extern "system" {
        fn SetUnhandledExceptionFilter(filter: Option<Filter>) -> Option<Filter>;
        fn RtlCaptureStackBackTrace(skip: u32, count: u32, frames: *mut *mut c_void, hash: *mut u32) -> u16;
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    }
    unsafe extern "system" fn filter(p: *mut ExceptionPointers) -> i32 {
        use std::io::Write;
        // SAFETY: Windows hands the filter valid exception pointers
        let (code, at, kind, target) = unsafe {
            let r = &*(*p).record;
            (r.code, r.address as usize, r.info[0], r.info[1])
        };
        let base = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
        let mut frames = [std::ptr::null_mut(); 48];
        let n = unsafe { RtlCaptureStackBackTrace(0, frames.len() as u32, frames.as_mut_ptr(), std::ptr::null_mut()) } as usize;
        let mut err = std::io::stderr(); // (crash.log, see keep_crash_log)
        let what = match (code, kind) {
            (0xc000_0005, 0) => "reading",
            (0xc000_0005, 1) => "writing",
            (0xc000_0005, 8) => "running",
            _ => "",
        };
        let _ = writeln!(
            err,
            "{}  {}  crash 0x{:08x} at Radio_Head.exe+0x{:x} ({} 0x{:x}), thread '{}'",
            utc_now(),
            VERSION,
            code,
            at.wrapping_sub(base),
            what,
            target,
            std::thread::current().name().unwrap_or("unnamed")
        );
        let _ = write!(err, "calls:");
        for f in &frames[..n] {
            let a = *f as usize;
            if a >= base && a - base < 0x1000_0000 {
                let _ = write!(err, " +0x{:x}", a - base);
            } else {
                let _ = write!(err, " 0x{:x}", a);
            }
        }
        let _ = writeln!(err);
        let _ = writeln!(err, "{}\n", std::backtrace::Backtrace::force_capture());
        let _ = err.flush();
        0 // EXCEPTION_CONTINUE_SEARCH: Windows ends the program and reports it as before
    }
    // SAFETY: installs a function that lives for the whole program
    unsafe {
        SetUnhandledExceptionFilter(Some(filter));
    }
}

fn main() -> eframe::Result<()> {
    keep_crash_log();
    #[cfg(windows)]
    catch_native_crashes();
    let config = AppConfig::load();
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([
            config.window_width.max(MIN_WIN_W),
            config.window_height.max(MIN_WIN_H_FLOOR),
        ])
        // Per-view minimum height is applied on the first frame (apply_min_window_size)
        .with_min_inner_size([MIN_WIN_W, MIN_WIN_H_FLOOR]);

    // Where it was last time, unless that is off the screen: then Windows picks the place
    if platform::window_place_visible(config.window_x, config.window_y) {
        viewport = viewport.with_position([config.window_x, config.window_y]);
    }

    if let Some(icon) = load_window_icon() {
        viewport = viewport.with_icon(Arc::new(icon));
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        TITLE,
        options,
        Box::new(|cc| Ok(Box::new(ElecraftP3App::new(cc, config)))),
    )
}

#[cfg(test)]
mod zoom_tests {
    use super::*;

    #[test]
    fn ctrl_wheel_zooms() {
        // In from 100K: finer than the buttons, but it stops at each of them on the way
        let mut h = 50_000;
        let mut seen = vec![h];
        while h > ZOOM_MIN_HZ {
            let n = zoomed(h, 1, None);
            assert!(n < h, "{h} -> {n}");
            h = n;
            seen.push(h);
        }
        assert!(seen.contains(&25_000) && seen.contains(&5_000) && seen.len() > 14, "{seen:?}");
        assert_eq!(zoomed(ZOOM_MIN_HZ, 1, None), ZOOM_MIN_HZ);
        // ... and out, no further than there is spectrum
        while h < 24_000 {
            let n = zoomed(h, -1, Some(48_000));
            assert!(n > h, "{h} -> {n}");
            h = n;
        }
        assert_eq!(h, 24_000);
        assert_eq!(zoomed(90_000, -5, Some(1_024_000)), 100_000);
        assert!(zoomed(50_000, 3, None) < zoomed(50_000, 1, None));
        assert_eq!((span_text(18_500), span_text(1_600), span_text(1_000)), ("37K".into(), "3.2K".into(), "2K".into()));
    }
}

#[cfg(test)]
mod crash_log_tests {
    #[test]
    fn dates_for_the_crash_log() {
        assert_eq!(super::utc_at(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(super::utc_at(1_798_243_200 + 3_723), "2026-12-26 01:02:03 UTC");
        assert_eq!(super::utc_at(951_782_400), "2000-02-29 00:00:00 UTC");
    }
}
