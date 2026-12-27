//! K3 triple-meter support: ballistics (smoothing / peak hold) and analog meter drawing.

use crate::config::ClassicMeter;
use eframe::egui;
use std::{f32::consts::PI, time::Instant};

// Calibration & Meter Constants (matching K3 Triple Meter script)
/// Power meter full scale: K3 (with KPA3) and KX3.
pub const K3_FULL_SCALE_W: f32 = 120.0;
pub const KX3_FULL_SCALE_W: f32 = 15.0;
/// The K3 on 2 m (K144XV: up to 10 W). The KX3 keeps its scale there.
pub const K3_VHF_FULL_SCALE_W: f32 = 12.0;
/// The KPA500's output while it is in operate, as on its own bar
pub const AMP_FULL_SCALE_W: f32 = 700.0;
/// ... and the KPA1500's
pub const AMP15_FULL_SCALE_W: f32 = 2000.0;
pub const PEAK_HOLD_TIME: f32 = 1.2;
pub const DECAY_RATE: f32 = 1.0;
pub const TX_DEBOUNCE_TIME: f32 = 0.250;
pub const FILTER_ALPHA_PWR: f32 = 0.90;
pub const FILTER_ALPHA_SWR: f32 = 0.70;

/// Values ready to be drawn by the meter row.
pub struct MeterReadings {
    /// Transmitting, or only just stopped
    pub tx: bool,
    pub s_ratio: f32,
    pub s_txt: String,
    pub pwr_ratio: f32,
    pub swr_ratio: f32,
    pub swr_txt: String,
}

/// Meter smoothing & peak-hold ballistics state.
pub struct MeterBallistics {
    pub last_tx_time: Option<Instant>,
    pub peak_power_watts: f32,
    pub peak_time_updated: Instant,
    pub smooth_swr: f32,
    /// Smoothed transmit power in watts
    pub smooth_pwr_watts: f32,
    /// Power meter full scale in watts (K3_FULL_SCALE_W / KX3_FULL_SCALE_W)
    pub full_scale_w: f32,
    /// Time of the previous update; the ballistics are tuned in 60 fps "frames",
    /// scaled by real elapsed time so they behave the same at any redraw rate.
    last_update: Instant,
    /// Where the classic meter's needle is, on its way to the reading
    classic: f32,
    classic_at: Instant,
}

impl Default for MeterBallistics {
    fn default() -> Self {
        Self::new()
    }
}

impl MeterBallistics {
    pub fn new() -> Self {
        Self {
            last_tx_time: None,
            peak_power_watts: 0.0,
            peak_time_updated: Instant::now(),
            smooth_swr: 1.0,
            smooth_pwr_watts: 0.0,
            full_scale_w: K3_FULL_SCALE_W,
            last_update: Instant::now(),
            classic: CLASSIC_REST,
            classic_at: Instant::now(),
        }
    }

    /// The power scale. A peak held on another one is dropped.
    pub fn set_full_scale(&mut self, w: f32) {
        if w != self.full_scale_w {
            self.full_scale_w = w;
            (self.peak_power_watts, self.smooth_pwr_watts) = (0.0, 0.0);
            self.smooth_swr = 1.0;
        }
    }

    /// Feed the latest raw rig readings and get back display-ready values
    /// (matching the K3 Triple Meter logic).
    pub fn update(
        &mut self,
        is_tx: bool,
        s_bars: f32,
        pwr_watts: f32,
        swr_val: f32,
    ) -> MeterReadings {
        let now = Instant::now();
        // Number of 60 fps frames that have elapsed (capped so a stall doesn't jump the needles)
        let k = (now.duration_since(self.last_update).as_secs_f32() * 60.0).clamp(0.0, 10.0);
        self.last_update = now;
        // (the peak falls as fast across a larger scale)
        let fall = DECAY_RATE * k * (self.full_scale_w / K3_FULL_SCALE_W).max(1.0);
        // Per-frame filter alpha converted to the elapsed time
        let alpha_pwr = 1.0 - (1.0 - FILTER_ALPHA_PWR).powf(k);
        let alpha_swr = 1.0 - (1.0 - FILTER_ALPHA_SWR).powf(k);
        if is_tx {
            self.last_tx_time = Some(now);
            self.smooth_pwr_watts =
                (alpha_pwr * pwr_watts) + ((1.0 - alpha_pwr) * self.smooth_pwr_watts);
            self.smooth_swr = (alpha_swr * swr_val) + ((1.0 - alpha_swr) * self.smooth_swr);
        } else {
            self.smooth_pwr_watts = 0.0;
        }

        let in_tx_window = is_tx
            || self
                .last_tx_time
                .map(|t| now.duration_since(t).as_secs_f32() < TX_DEBOUNCE_TIME)
                .unwrap_or(false);

        let (s_ratio, s_txt) = if !in_tx_window {
            let sr = s_bars / 21.0;
            let st = if s_bars <= 9.0 {
                format!("S{}", s_bars.round() as i32)
            } else {
                format!("S9+{}dB", ((s_bars - 9.0) * 5.0).round() as i32)
            };
            self.peak_power_watts = (self.peak_power_watts - (fall * 0.4)).max(0.0);
            (sr, st)
        } else {
            let instant_watts = self.smooth_pwr_watts;
            if instant_watts > self.peak_power_watts {
                self.peak_power_watts = instant_watts;
                self.peak_time_updated = now;
            } else if now.duration_since(self.peak_time_updated).as_secs_f32() > PEAK_HOLD_TIME {
                self.peak_power_watts = (self.peak_power_watts - (fall * 0.25)).max(0.0);
            }
            (0.0, "S0".to_string())
        };

        let pwr_ratio = self.peak_power_watts / self.full_scale_w;

        let swr_c = self.smooth_swr.clamp(1.0, 5.0);
        let swr_ratio = if swr_c > 1.0 {
            swr_c.ln() / 5.0_f32.ln()
        } else {
            0.0
        };
        let swr_txt = if self.smooth_swr > 1.0 {
            format!("{:.1}", self.smooth_swr)
        } else {
            "1.0".to_string()
        };

        MeterReadings {
            tx: in_tx_window,
            s_ratio,
            s_txt,
            pwr_ratio,
            swr_ratio,
            swr_txt,
        }
    }
}

// --- CLASSIC METER: one needle over two scales, S on top and SWR or PO under it ---

/// Its size in the upper left corner: the height of the two top rows
pub const CLASSIC_SIZE: egui::Vec2 = egui::vec2(222.0, 88.0);
/// The size its drawing is laid out in
const CLASSIC_BASE: egui::Vec2 = egui::vec2(270.0, 107.0);

/// The scales: (reading, place along the arc from -1 at the left to 1 at the right, label).
pub type Scale = [(f32, f32, &'static str)];
const CLASSIC_REST: f32 = -0.97;
/// S units to 9, then 5 dB for each one more (how the radios' bars count)
const CLASSIC_S: [(f32, f32, &str); 9] = [
    (0.0, CLASSIC_REST, ""), (1.0, -0.86, "1"), (3.0, -0.64, "3"), (5.0, -0.42, "5"), (7.0, -0.21, "7"),
    (9.0, 0.0, "9"), (13.0, 0.35, "+20"), (17.0, 0.66, "+40"), (21.0, 0.97, "+60"),
];
const CLASSIC_PO_100: [(f32, f32, &str); 5] =
    [(0.0, -0.95, "0"), (10.0, -0.42, "10"), (50.0, 0.12, "50"), (100.0, 0.55, "100"), (150.0, 0.92, "150")];
/// The KPA500 in operate
const CLASSIC_PO_AMP: [(f32, f32, &str); 5] =
    [(0.0, -0.95, "0"), (100.0, -0.42, "100"), (300.0, 0.12, "300"), (500.0, 0.55, "500"), (700.0, 0.92, "700")];
/// The KPA1500 in operate
const CLASSIC_PO_AMP15: [(f32, f32, &str); 5] =
    [(0.0, -0.95, "0"), (300.0, -0.42, "300"), (900.0, 0.12, "900"), (1500.0, 0.55, "1500"), (2000.0, 0.92, "2k")];
/// For the KX3, and the K3 on 2 m
const CLASSIC_PO_10: [(f32, f32, &str); 5] =
    [(0.0, -0.95, "0"), (1.0, -0.42, "1"), (5.0, 0.12, "5"), (10.0, 0.55, "10"), (15.0, 0.92, "15")];
/// Read through `swr_scale`, which brings infinity to 10
const CLASSIC_SWR: [(f32, f32, &str); 6] =
    [(1.0, -0.95, "1.0"), (1.5, -0.6, "1.5"), (2.0, -0.33, "2"), (3.0, 0.0, "3"), (5.0, 0.3, "5"), (10.0, 0.95, "∞")];

fn swr_scale(swr: f32) -> f32 {
    if swr <= 5.0 { swr } else { 10.0 - 25.0 / swr }
}

/// Where the needle points for a reading
fn place(scale: &Scale, v: f32) -> f32 {
    let mut last = scale[0];
    for &p in scale {
        if v < p.0 {
            let t = ((v - last.0) / (p.0 - last.0).max(1e-6)).clamp(0.0, 1.0);
            return last.1 + (p.1 - last.1) * t;
        }
        last = p;
    }
    last.1
}

/// The power scale that suits the radio
fn po_scale(full_scale_w: f32) -> &'static Scale {
    if full_scale_w >= AMP15_FULL_SCALE_W {
        &CLASSIC_PO_AMP15
    } else if full_scale_w >= AMP_FULL_SCALE_W {
        &CLASSIC_PO_AMP
    } else if full_scale_w > 20.0 { &CLASSIC_PO_100 } else { &CLASSIC_PO_10 }
}

/// The rated power on a scale, above which it is red: 100 W, 500 or 1500 W for a KPA, 10 W for
/// the KX3 and the K3 on 2 m. Always its last figure but one.
fn rated(scale: &Scale) -> (f32, f32) {
    let r = scale[scale.len() - 2];
    (r.0, r.1)
}

fn classic_target(which: ClassicMeter, b: &MeterBallistics, r: &MeterReadings) -> f32 {
    match which {
        _ if !r.tx => place(&CLASSIC_S, r.s_ratio * 21.0),
        ClassicMeter::Po => place(po_scale(b.full_scale_w), b.peak_power_watts),
        ClassicMeter::Swr => place(&CLASSIC_SWR, swr_scale(b.smooth_swr)),
    }
}

/// The needle takes about a tenth of a second to get there
fn classic_step(which: ClassicMeter, b: &mut MeterBallistics, r: &MeterReadings) {
    let now = Instant::now();
    let dt = now.duration_since(b.classic_at).as_secs_f32().min(0.2);
    b.classic_at = now;
    b.classic += (classic_target(which, b, r) - b.classic) * (1.0 - (-dt / 0.07).exp());
}

/// What the S-meter of the twin meters (twin.rs) shows
pub struct Dial {
    pub upper: &'static Scale,
    pub lower: &'static Scale,
    /// Red above this place on the lower scale
    pub red_from: Option<f32>,
    pub name: &'static str,
    pub s_txt: String,
    pub lower_txt: String,
    pub tx: bool,
}

/// The same readings and needle as the classic meter's, for the twin meters
pub fn dial(which: ClassicMeter, b: &mut MeterBallistics, r: &MeterReadings) -> (f32, Dial) {
    classic_step(which, b, r);
    let (lower, red_from, name, lower_txt): (&'static Scale, _, _, _) = match which {
        ClassicMeter::Swr => (&CLASSIC_SWR, None, "SWR", r.swr_txt.clone()),
        ClassicMeter::Po => {
            let s = po_scale(b.full_scale_w);
            let w = if r.tx { b.peak_power_watts } else { 0.0 };
            let digits = usize::from(w > 0.0 && w < 10.0);
            (s, Some(rated(s).1), "PO", format!("{:.*} W", digits, w))
        }
    };
    let s_txt = if r.tx { "TX".to_string() } else { r.s_txt.clone() };
    (b.classic, Dial { upper: &CLASSIC_S, lower, red_from, name, s_txt, lower_txt, tx: r.tx })
}

/// Draw the classic meter, as large as fits in `rect` (top left). Its face is black in both
/// themes.
pub fn draw_classic_meter(
    painter: &egui::Painter,
    rect: egui::Rect,
    which: ClassicMeter,
    b: &mut MeterBallistics,
    r: &MeterReadings,
) {
    let sc = (rect.width() / CLASSIC_BASE.x).min(rect.height() / CLASSIC_BASE.y);
    let face = egui::Rect::from_min_size(rect.min, CLASSIC_BASE * sc);
    let at = |x: f32, y: f32| face.min + egui::vec2(x, y) * sc;

    classic_step(which, b, r);

    let white = egui::Color32::from_rgb(240, 242, 246);
    let blue = egui::Color32::from_rgb(105, 125, 255);
    painter.rect(
        face,
        6.0 * sc,
        egui::Color32::from_rgb(6, 7, 10),
        egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(70, 76, 88)),
    );
    // Drawn twice a little apart, for a bolder figure
    let text = |x: f32, y: f32, s: &str, size: f32, color: egui::Color32| {
        for dx in [0.0, 0.6] {
            painter.text(
                at(x + dx, y),
                egui::Align2::CENTER_CENTER,
                s,
                egui::FontId::proportional(size * sc),
                color,
            );
        }
    };
    let upper = |f: f32| (135.0 + 114.0 * f, 38.0 + 17.0 * f * f);
    let lower = |f: f32| (135.0 + 92.0 * f, 75.0 + 13.0 * f * f);
    let arc = |shape: &dyn Fn(f32) -> (f32, f32), from: f32, to: f32, color| {
        let pts = (0..=32)
            .map(|i| {
                let (x, y) = shape(from + (to - from) * i as f32 / 32.0);
                at(x, y)
            })
            .collect();
        painter.add(egui::Shape::line(pts, egui::Stroke::new((1.8 * sc).max(1.0), color)));
    };
    let ticks = |shape: &dyn Fn(f32) -> (f32, f32), scale: &Scale, size: f32, over_s9: bool| {
        for &(v, f, label) in scale {
            if label.is_empty() {
                continue;
            }
            let color = if over_s9 && v > 9.0 { blue } else { white };
            let (x, y) = shape(f);
            painter.line_segment(
                [at(x, y), at(x, y - 4.0)],
                egui::Stroke::new((1.8 * sc).max(1.0), color),
            );
            text(x, y - 12.5, label, if label == "∞" { size * 1.5 } else { size }, color);
        }
    };
    arc(&upper, -0.9, 0.0, white);
    arc(&upper, 0.0, 0.99, blue);
    ticks(&upper, &CLASSIC_S, 15.0, true);
    if which == ClassicMeter::Po {
        // A band under the scale line, above the rated power
        let from = rated(po_scale(b.full_scale_w)).1;
        let pts = (0..=16)
            .map(|i| {
                let (x, y) = lower(from + (0.95 - from) * i as f32 / 16.0);
                at(x, y + 3.4)
            })
            .collect();
        painter.add(egui::Shape::line(pts, egui::Stroke::new(6.0_f32 * sc, egui::Color32::from_rgb(235, 40, 40))));
    }
    arc(&lower, -0.95, 0.95, white);
    let (scale, name): (&Scale, _) = match which {
        ClassicMeter::Po => (po_scale(b.full_scale_w), "PO"),
        ClassicMeter::Swr => (&CLASSIC_SWR, "SWR"),
    };
    ticks(&lower, scale, 14.0, false);
    text(13.0, 22.0, "S", 22.0, white);
    text(253.0, 16.0, "dB", 14.0, blue);
    text(22.0, 94.0, name, 15.0, white);
    if which == ClassicMeter::Po {
        text(243.0, 90.0, "W", 15.0, white);
    }

    // The needle crosses both scales at the same place along each
    let ((ux, uy), (lx, ly)) = (upper(b.classic), lower(b.classic));
    let (dx, dy) = (ux - lx, uy - ly);
    painter.line_segment(
        [at(ux + dx * 0.5, uy + dy * 0.5), at(lx - dx * 0.35, ly - dy * 0.35)],
        egui::Stroke::new((3.0 * sc).max(1.5), egui::Color32::from_rgb(225, 25, 30)),
    );
}

/// Standard height of a meter card in the bottom deck.
pub const METER_HEIGHT: f32 = 126.0;

/// Draws the S-meter / Power / SWR triple analog meter row.
pub fn draw_meter_row(
    ui: &mut egui::Ui,
    dark: bool,
    ballistics: &MeterBallistics,
    readings: &MeterReadings,
) {
    draw_meter_row_sized(ui, dark, ballistics, readings, METER_HEIGHT);
}

/// The meter row at any card height; the dials scale up (or down) with it, limited by
/// the width of each column.
pub fn draw_meter_row_sized(
    ui: &mut egui::Ui,
    dark: bool,
    ballistics: &MeterBallistics,
    readings: &MeterReadings,
    height: f32,
) {
    let normal_readout = if dark {
        egui::Color32::from_rgb(80, 235, 120)
    } else {
        egui::Color32::from_rgb(0, 125, 50)
    };
    let alert_readout = egui::Color32::from_rgb(235, 65, 65);

    ui.columns(3, |cols| {
        // S-Meter
        let s_ticks = [
            (0.0 / 21.0, "0", false),
            (1.0 / 21.0, "1", false),
            (3.0 / 21.0, "3", false),
            (5.0 / 21.0, "5", false),
            (7.0 / 21.0, "7", false),
            (9.0 / 21.0, "9", false),
            // Each bar above S9 is 5 dB (Elecraft: S9 = 9, +20 = 13, +40 = 17, +60 = 21;
            // yaesu.rs counts the same)
            (13.0 / 21.0, "+20", true),
            (17.0 / 21.0, "+40", true),
            (21.0 / 21.0, "+60", true),
        ];
        draw_analog_meter(
            height,
            &mut cols[0],
            dark,
            "S-METER",
            &readings.s_txt,
            normal_readout,
            readings.s_ratio,
            &s_ticks,
        );

        // Power Meter
        // Ticks at quarters of full scale (0-30-60-90-120 W on the K3, 0-5-10-15 W on the KX3)
        let fs = ballistics.full_scale_w;
        let amp = fs >= AMP_FULL_SCALE_W;
        let big = if fs >= AMP15_FULL_SCALE_W { 2.5 } else { 1.0 };
        let step = if amp { 100.0 * big } else if fs == KX3_FULL_SCALE_W { 5.0 } else { fs / 4.0 };
        let p_labels: Vec<(f32, String)> = (0..)
            .map(|i| i as f32 * step)
            .take_while(|w| *w <= fs + 0.01)
            // (the amplifier's: a tick every 100 or 250 W, every other one with its figure)
            .map(|w| (w / fs, if amp && w % (200.0 * big) != 100.0 * big || !amp { format!("{}", w.round() as i32) } else { String::new() }))
            .collect();
        let p_ticks: Vec<(f32, &str, bool)> =
            p_labels.iter().map(|(r, t)| (*r, t.as_str(), false)).collect();
        draw_analog_meter(
            height,
            &mut cols[1],
            dark,
            if amp { "AMP (PEAK)" } else { "POWER (PEAK)" },
            &if amp { format!("{:.0} W", ballistics.peak_power_watts) } else { format!("{:.1} W", ballistics.peak_power_watts) },
            normal_readout,
            readings.pwr_ratio,
            &p_ticks,
        );

        // SWR Meter
        let ln5 = 5.0_f32.ln();
        let swr_ticks = [
            (0.0, "1.0", false),
            (1.5_f32.ln() / ln5, "1.5", false),
            (2.0_f32.ln() / ln5, "2.0", false),
            (3.0_f32.ln() / ln5, "3.0", true),
            (4.0_f32.ln() / ln5, "4.0", true),
            (1.0, "5.0", true),
        ];
        let swr_col = if ballistics.smooth_swr > 2.0 {
            alert_readout
        } else {
            normal_readout
        };
        draw_analog_meter(
            height,
            &mut cols[2],
            dark,
            if amp { "AMP SWR" } else { "SWR" },
            &readings.swr_txt,
            swr_col,
            readings.swr_ratio,
            &swr_ticks,
        );
    });
}

// --- ANALOG METER RENDERING (Consistent Light/Dark Vector Style) ---
#[allow(clippy::too_many_arguments)]
pub fn draw_analog_meter(
    height: f32,
    ui: &mut egui::Ui,
    dark: bool,
    title: &str,
    readout: &str,
    readout_color: egui::Color32,
    ratio: f32,
    ticks: &[(f32, &str, bool)],
) {
    let desired_size = egui::vec2(ui.available_width(), height);
    let (rect, _resp) = ui.allocate_exact_size(desired_size, egui::Sense::hover());
    let painter = ui.painter();
    // Geometry is laid out for a 126 px card ~170 px wide; scale it to fit this card,
    // and centre the dial vertically when the width is what limits it.
    let sc = (height / METER_HEIGHT).min(rect.width() / 170.0).max(0.3);
    let y0 = rect.top() + (height - METER_HEIGHT * sc) / 2.0;

    // Meter Card Background & Bezel
    let bg = if dark {
        egui::Color32::from_rgb(31, 34, 40)
    } else {
        egui::Color32::from_rgb(252, 253, 255)
    };
    let border = if dark {
        egui::Color32::from_rgb(56, 61, 71)
    } else {
        egui::Color32::from_rgb(198, 205, 216)
    };
    painter.rect(rect, 8.0, bg, egui::Stroke::new(1.0_f32, border));

    let cx = rect.center().x;
    let cy = y0 + 88.0 * sc;
    let r = 64.0_f32 * sc;

    let arc_color = if dark {
        egui::Color32::from_rgb(215, 222, 232)
    } else {
        egui::Color32::from_rgb(55, 62, 74)
    };
    let label_color = crate::widgets::dim();

    // Draw Scale Arc (150 deg to 30 deg)
    let segments = 36;
    let mut arc_pts = Vec::with_capacity(segments + 1);
    for i in 0..=segments {
        let t = i as f32 / segments as f32;
        let deg = 150.0 - t * 120.0;
        let rad = deg * PI / 180.0;
        arc_pts.push(egui::pos2(cx + r * rad.cos(), cy - r * rad.sin()));
    }
    painter.add(egui::Shape::line(
        arc_pts,
        egui::Stroke::new(1.5_f32 * sc.sqrt(), arc_color),
    ));

    // Draw Ticks & Labels
    for &(tick_ratio, label, is_alert) in ticks {
        let deg = 150.0 - tick_ratio.clamp(0.0, 1.0) * 120.0;
        let rad = deg * PI / 180.0;
        let t_color = if is_alert {
            crate::widgets::readable(egui::Color32::from_rgb(230, 65, 65))
        } else {
            arc_color
        };
        let p_outer = egui::pos2(cx + r * rad.cos(), cy - r * rad.sin());
        let p_inner = egui::pos2(
            cx + (r - 6.0 * sc) * rad.cos(),
            cy - (r - 6.0 * sc) * rad.sin(),
        );
        painter.line_segment([p_outer, p_inner], egui::Stroke::new(1.5_f32 * sc.sqrt(), t_color));

        let p_text = egui::pos2(
            cx + (r - 15.0 * sc) * rad.cos(),
            cy - (r - 15.0 * sc) * rad.sin(),
        );
        painter.text(
            p_text,
            egui::Align2::CENTER_CENTER,
            label,
            egui::FontId::proportional(9.5 * sc),
            if is_alert { t_color } else { label_color },
        );
    }

    // Subtle Gauge Title
    painter.text(
        egui::pos2(cx, cy - 22.0 * sc),
        egui::Align2::CENTER_CENTER,
        title,
        egui::FontId::proportional(10.0 * sc),
        label_color,
    );

    // Needle
    let clamped = ratio.clamp(0.0, 1.0);
    let n_deg = 150.0 - clamped * 120.0;
    let n_rad = n_deg * PI / 180.0;
    let tip = egui::pos2(
        cx + (r - 7.0 * sc) * n_rad.cos(),
        cy - (r - 7.0 * sc) * n_rad.sin(),
    );
    painter.line_segment(
        [egui::pos2(cx, cy), tip],
        egui::Stroke::new(2.2_f32 * sc.sqrt(), egui::Color32::from_rgb(235, 55, 55)),
    );
    painter.circle_filled(egui::pos2(cx, cy), 3.5 * sc.sqrt(), arc_color);

    // Digital Readout Pill Below Pivot
    painter.text(
        egui::pos2(cx, y0 + (METER_HEIGHT - 16.0) * sc),
        egui::Align2::CENTER_CENTER,
        readout,
        egui::FontId::monospace(12.5 * sc),
        readout_color,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn red_starts_at_the_rated_power() {
        assert_eq!(rated(po_scale(K3_FULL_SCALE_W)).0, 100.0);
        assert_eq!(rated(po_scale(AMP_FULL_SCALE_W)).0, 500.0);
        assert_eq!(rated(po_scale(AMP15_FULL_SCALE_W)).0, 1500.0);
        assert_eq!(rated(po_scale(KX3_FULL_SCALE_W)).0, 10.0);
        assert_eq!(rated(po_scale(K3_VHF_FULL_SCALE_W)).0, 10.0);
    }

    #[test]
    fn classic_needle_points_at_the_figures() {
        let near = |a: f32, b: f32| (a - b).abs() < 1e-4;
        for scale in [&CLASSIC_S as &Scale, &CLASSIC_PO_100, &CLASSIC_PO_10, &CLASSIC_SWR] {
            for &(v, f, _) in scale {
                assert!(near(place(scale, v), f));
            }
            assert!(near(place(scale, -5.0), scale[0].1) && near(place(scale, 1e6), scale[scale.len() - 1].1));
        }
        // S8 is halfway from 7 to 9; SWR 5 and up runs on to infinity
        assert!(near(place(&CLASSIC_S, 8.0), -0.105));
        assert!(near(swr_scale(5.0), 5.0) && swr_scale(9.9) > 7.0 && swr_scale(1e9) > 9.99);
    }

    #[test]
    fn classic_shows_signal_then_power_or_swr() {
        let mut b = MeterBallistics::new();
        let r = b.update(false, 9.0, 0.0, 1.0);
        assert!(!r.tx && classic_target(ClassicMeter::Po, &b, &r).abs() < 1e-4);
        std::thread::sleep(std::time::Duration::from_millis(200));
        b.update(true, 0.0, 100.0, 2.0);
        std::thread::sleep(std::time::Duration::from_millis(200));
        let r = b.update(true, 0.0, 100.0, 2.0);
        assert!((classic_target(ClassicMeter::Po, &b, &r) - 0.55).abs() < 0.02);
        assert!((classic_target(ClassicMeter::Swr, &b, &r) + 0.33).abs() < 0.02);
    }
}
