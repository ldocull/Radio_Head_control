//! Reusable header widgets: VFO cards, pill buttons and the mouse-tune target.

use eframe::egui::{self, Color32, CursorIcon, Sense, Stroke};

pub const ACCENT: Color32 = Color32::from_rgb(0, 120, 215);
pub const RX_COLOR: Color32 = Color32::from_rgb(60, 190, 110);
pub const TX_COLOR: Color32 = Color32::from_rgb(235, 85, 70);

/// Which theme is on, for [`dim`] and [`readable`] (set with the theme)
static DARK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn set_dark(on: bool) {
    DARK.store(on, std::sync::atomic::Ordering::Relaxed);
}

fn is_dark() -> bool {
    DARK.load(std::sync::atomic::Ordering::Relaxed)
}

/// Contrast between two colours as WCAG counts it, 1 to 21
fn contrast(a: Color32, b: Color32) -> f32 {
    let lum = |c: Color32| {
        let c = egui::Rgba::from(c); // (linear)
        0.2126 * c.r() + 0.7152 * c.g() + 0.0722 * c.b() + 0.05
    };
    let (a, b) = (lum(a), lum(b));
    a.max(b) / a.min(b)
}

/// The least easy background that text gets in a theme: a button's, a frame's
fn backdrop(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(44, 48, 56)
    } else {
        Color32::from_rgb(222, 226, 233)
    }
}

/// For the small notes and hints. (egui's own weak text is about half as strong as this.)
/// What was clicked in a line of decoded text.
pub enum Clicked {
    /// A call, or what the user takes for one
    Call(String),
    Elsewhere,
}

/// A line of decoded CW in `rect`: its end when it is too long. Words that are calls stand
/// out, and what the mouse is on lights up. The line stands still while the mouse moves over
/// it, so a word can be hit. `all`: the rest of the line can be clicked too.
pub fn cw_line(ui: &egui::Ui, rect: egui::Rect, id: egui::Id, text: &str, size: f32, color: Color32, live: bool, all: bool) -> Option<Clicked> {
    use crate::skimmer;
    let sense = if live { egui::Sense::click() } else { egui::Sense::hover() };
    let r = ui.interact(rect, id, sense);
    let font = egui::FontId::monospace(size);
    let wide = ui.fonts(|f| f.glyph_width(&font, 'M')).max(1.0);
    let fits = (rect.width() / wide).max(8.0) as usize;
    let mut shown: String = text.chars().skip(text.chars().count().saturating_sub(fits)).collect();
    if live {
        let still = r.hovered() && ui.input(|i| i.pointer.time_since_last_movement() < 3.0 || i.pointer.any_down() || i.pointer.any_released());
        let held = ui.data(|d| d.get_temp::<String>(id)).filter(|_| still);
        ui.data_mut(|d| match (&held, still) {
            (Some(_), _) => {}
            (None, true) => d.insert_temp(id, shown.clone()),
            (None, false) => d.remove::<String>(id),
        });
        shown = held.unwrap_or(shown);
    }
    let p = ui.painter().with_clip_rect(rect.expand(2.0));
    let calls = readable(Color32::from_rgb(255, 196, 70));
    let mut hit = None;
    let words = skimmer::words(&shown);
    for &(at, w) in &words {
        let x = rect.left() + at as f32 * wide;
        let call = if live { skimmer::call_in(w) } else { None };
        // (a call the decoder did not quite get can be taken as well)
        let take = call.clone().or_else(|| skimmer::maybe_call(w).filter(|_| live));
        let area = egui::Rect::from_min_size(egui::pos2(x, rect.top()), egui::vec2(w.chars().count() as f32 * wide, rect.height()));
        if let Some(c) = take {
            if r.hover_pos().is_some_and(|m| area.expand2(egui::vec2(wide * 0.45, 0.0)).contains(m)) {
                p.rect_filled(area.expand2(egui::vec2(3.0, -1.0)), 3.0, calls.gamma_multiply(0.28));
                hit = Some(c);
            }
        }
        p.text(area.left_center(), egui::Align2::LEFT_CENTER, w, font.clone(), if call.is_some() { calls } else { color });
    }
    if live && r.hovered() && (all || hit.is_some()) {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if !r.clicked() {
        return None;
    }
    match hit {
        Some(c) => Some(Clicked::Call(c)),
        None => all.then_some(Clicked::Elsewhere),
    }
}

pub fn dim() -> Color32 {
    dim_in(is_dark())
}

fn dim_in(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(182, 190, 202)
    } else {
        Color32::from_rgb(66, 74, 86)
    }
}

/// A status light: a filled round dot, as tall as a line of text. (Painted: the program's font has
/// no such character and shows an empty box for it.)
pub fn dot(ui: &mut egui::Ui, color: egui::Color32) -> egui::Response {
    let h = ui.text_style_height(&egui::TextStyle::Body);
    let (rect, r) = ui.allocate_exact_size(egui::vec2(h * 0.7, h), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), h * 0.28, readable(color));
    r
}

/// A text colour made lighter in the dark theme, darker in the light one, only as far as it
/// takes to be read (4.5 : 1, WCAG's level for text)
pub fn readable(c: Color32) -> Color32 {
    readable_in(c, is_dark())
}

fn readable_in(c: Color32, dark: bool) -> Color32 {
    let to = if dark { 255.0 } else { 0.0 };
    let mix = |v: u8, k: f32| (v as f32 + (to - v as f32) * k).round() as u8;
    (0..=20)
        .map(|i| i as f32 / 20.0)
        .map(|k| Color32::from_rgb(mix(c.r(), k), mix(c.g(), k), mix(c.b(), k)))
        .find(|x| contrast(*x, backdrop(dark)) >= 4.5)
        .unwrap_or(c)
}

pub trait Dim {
    /// Instead of `weak()`, which is too faint to read
    fn dim(self) -> Self;
}

impl Dim for egui::RichText {
    fn dim(self) -> Self {
        self.color(dim())
    }
}

pub const VFO_CARD_W: f32 = 232.0;
pub const VFO_CARD_H: f32 = 56.0;
pub const PILL_W: f32 = 56.0;
pub const PILL_H: f32 = 26.0;

/// Which VFO the mouse tunes when you click / scroll on the panadapter.
#[derive(PartialEq, Clone, Copy)]
pub enum TuneTarget {
    A,
    B,
}

impl TuneTarget {
    pub fn label(self) -> &'static str {
        match self {
            TuneTarget::A => "VFO A",
            TuneTarget::B => "VFO B",
        }
    }

    /// Colour used on top of the (dark) panadapter video: cursor line + readout.
    pub fn overlay_color(self) -> Color32 {
        match self {
            TuneTarget::A => Color32::from_rgb(255, 240, 80),
            TuneTarget::B => Color32::from_rgb(255, 80, 255),
        }
    }

    /// Same hue, but readable on the light or dark UI theme.
    pub fn ui_color(self, dark: bool) -> Color32 {
        match (self, dark) {
            (TuneTarget::A, true) => Color32::from_rgb(255, 240, 80),
            (TuneTarget::A, false) => Color32::from_rgb(150, 110, 0),
            (TuneTarget::B, true) => Color32::from_rgb(255, 80, 255),
            (TuneTarget::B, false) => Color32::from_rgb(170, 0, 170),
        }
    }
}

/// 14074000 -> "14.074.000"
pub fn format_freq(hz: i64) -> String {
    let hz = hz.max(0);
    format!(
        "{:02}.{:03}.{:03}",
        hz / 1_000_000,
        (hz % 1_000_000) / 1_000,
        hz % 1_000
    )
}

/// A VFO readout: "14.074.000", or above 100 MHz "144.200.00", without the 1 Hz digit, as
/// the KX3 shows it. Also the place value (Hz) of the last digit.
pub fn format_vfo(hz: i64) -> (String, i64) {
    let mut s = format_freq(hz);
    if hz >= 100_000_000 {
        s.pop();
        (s, 10)
    } else {
        (s, 1)
    }
}

/// A small padlock, closed when `locked`, open (shackle raised) when not. `size` is its
/// overall height.
pub fn draw_padlock(painter: &egui::Painter, center: egui::Pos2, size: f32, locked: bool, color: Color32) {
    let w = size * 0.72;
    let body_h = size * 0.52;
    let body = egui::Rect::from_min_max(
        egui::pos2(center.x - w / 2.0, center.y + size / 2.0 - body_h),
        egui::pos2(center.x + w / 2.0, center.y + size / 2.0),
    );
    painter.rect_filled(body, size * 0.1, color);
    // Shackle: a U over the body; raised and open on the right when unlocked
    let r = w * 0.32;
    let lift = if locked { 0.0 } else { size * 0.16 };
    let top = body.top() - lift;
    let cy = top - size * 0.12;
    let mut pts = vec![egui::pos2(center.x - r, top + lift)];
    for i in 0..=12 {
        let a = std::f32::consts::PI * (1.0 - i as f32 / 12.0);
        pts.push(egui::pos2(center.x + r * a.cos(), cy - r * a.sin()));
    }
    pts.push(egui::pos2(center.x + r, if locked { top } else { cy + r * 0.2 }));
    painter.add(egui::Shape::line(pts, Stroke::new((size * 0.13).max(1.2), color)));
}

/// Colour of a VFO lock icon: amber when locked, dim when not.
pub fn lock_color(locked: bool, dark: bool) -> Color32 {
    match (locked, dark) {
        (true, true) => Color32::from_rgb(255, 190, 70),
        (true, false) => Color32::from_rgb(190, 110, 0),
        (false, true) => Color32::from_rgb(110, 118, 132),
        (false, false) => Color32::from_rgb(150, 158, 172),
    }
}

/// What happened on a VFO card this frame.
pub struct VfoCardOut {
    pub resp: egui::Response,
    /// Tuning step (Hz) of the digit under the mouse, if any
    pub wheel_step: Option<i64>,
    /// The lock icon was clicked
    pub lock_clicked: bool,
}

/// A clickable VFO readout card. The selected card gets an accent border and a
/// "MOUSE" tag. `role` is an optional small tag ("RX"/"TX") shown in split mode.
#[allow(clippy::too_many_arguments)]
pub fn vfo_card(
    ui: &mut egui::Ui,
    dark: bool,
    label: &str,
    freq: i64,
    selected: bool,
    role: Option<(&str, Color32)>,
    info: &str,
    locked: bool,
) -> VfoCardOut {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(VFO_CARD_W, VFO_CARD_H), Sense::click());
    // Lock icon at the middle of the right edge, with its own click area (on top of the card)
    let lock_rect = egui::Rect::from_center_size(
        egui::pos2(rect.right() - 18.0, rect.center().y),
        egui::vec2(22.0, 18.0),
    );
    let lock_resp = ui
        .interact(lock_rect, resp.id.with("lock"), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(if locked {
            format!("VFO {} is locked: click to unlock", label)
        } else {
            format!("Click to lock VFO {}", label)
        });
    let hovered = resp.hovered();
    let painter = ui.painter();

    let bg = match (dark, selected) {
        (true, true) => Color32::from_rgb(28, 42, 58),
        (true, false) => Color32::from_rgb(31, 34, 40),
        (false, true) => Color32::from_rgb(226, 240, 253),
        (false, false) => Color32::from_rgb(252, 253, 255),
    };
    let border = if selected {
        ACCENT
    } else if hovered {
        if dark {
            Color32::from_rgb(96, 104, 120)
        } else {
            Color32::from_rgb(160, 170, 186)
        }
    } else if dark {
        Color32::from_rgb(56, 61, 71)
    } else {
        Color32::from_rgb(198, 205, 216)
    };
    let border_w = if selected { 2.0_f32 } else { 1.0_f32 };
    painter.rect(rect, 8.0, bg, Stroke::new(border_w, border));

    // Letter badge (A / B)
    let badge = egui::Rect::from_center_size(
        egui::pos2(rect.left() + 24.0, rect.center().y),
        egui::vec2(26.0, 26.0),
    );
    let (badge_fill, badge_text) = if selected {
        (ACCENT, Color32::WHITE)
    } else if dark {
        (
            Color32::from_rgb(52, 57, 67),
            Color32::from_rgb(165, 174, 188),
        )
    } else {
        (
            Color32::from_rgb(214, 220, 230),
            Color32::from_rgb(90, 98, 112),
        )
    };
    painter.rect_filled(badge, 6.0, badge_fill);
    painter.text(
        badge.center(),
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::proportional(15.0),
        badge_text,
    );

    // Frequency readout: bright when selected, dimmed otherwise.
    // VFO B is magenta to match the P3 panadapter; VFO A stays green.
    let is_b = label == "B";
    let freq_color = match (is_b, dark, selected) {
        (false, true, true) => Color32::from_rgb(80, 225, 130),
        (false, true, false) => readable_in(Color32::from_rgb(140, 156, 150), dark),
        (false, false, true) => Color32::from_rgb(0, 115, 50),
        (false, false, false) => readable_in(Color32::from_rgb(120, 132, 128), dark),
        (true, true, true) => Color32::from_rgb(255, 80, 255),
        (true, true, false) => readable_in(Color32::from_rgb(180, 145, 180), dark),
        (true, false, true) => Color32::from_rgb(170, 0, 170),
        (true, false, false) => readable_in(Color32::from_rgb(135, 115, 135), dark),
    };
    let (freq_text, last_digit_hz) = format_vfo(freq);
    let freq_rect = painter.text(
        egui::pos2(rect.left() + 46.0, rect.top() + 21.0),
        egui::Align2::LEFT_CENTER,
        &freq_text,
        egui::FontId::monospace(22.0),
        freq_color,
    );

    // Which digit is the mouse over? Its place value is the mouse-wheel tuning step.
    // Underline it so it is clear what the wheel will change.
    let mut wheel_step = None;
    // (no digit underline on a locked VFO: the wheel will not tune it)
    if let Some(pos) = resp.hover_pos().filter(|_| !locked) {
        let n_chars = freq_text.chars().count();
        let char_w = freq_rect.width() / n_chars as f32;
        if char_w > 0.0
            && pos.x >= freq_rect.left()
            && pos.x < freq_rect.right()
            && pos.y >= freq_rect.top() - 4.0
            && pos.y <= freq_rect.bottom() + 4.0
        {
            let idx = ((pos.x - freq_rect.left()) / char_w) as usize;
            // A '.' separator counts as the digit to its left
            let idx = if freq_text.as_bytes().get(idx) == Some(&b'.') {
                idx.saturating_sub(1)
            } else {
                idx
            };
            // Digits to the right of this one (separators skipped) give the power of ten
            let places = freq_text.as_bytes()[idx + 1..]
                .iter()
                .filter(|c| c.is_ascii_digit())
                .count();
            wheel_step = Some(last_digit_hz * 10_i64.pow(places as u32));
            let x0 = freq_rect.left() + idx as f32 * char_w;
            let y = freq_rect.bottom() + 1.0;
            painter.line_segment(
                [egui::pos2(x0 + 1.0, y), egui::pos2(x0 + char_w - 1.0, y)],
                Stroke::new(2.0_f32, freq_color),
            );
        }
    }

    // Band / mode line under the frequency
    painter.text(
        egui::pos2(rect.left() + 46.0, rect.bottom() - 13.0),
        egui::Align2::LEFT_CENTER,
        info,
        egui::FontId::proportional(11.5),
        dim_in(dark),
    );

    // Right-hand tags: MOUSE (selected) on top, RX/TX (split) below
    if selected {
        let tune_color = if dark {
            Color32::from_rgb(100, 175, 250)
        } else {
            ACCENT
        };
        painter.text(
            egui::pos2(rect.right() - 10.0, rect.top() + 15.0),
            egui::Align2::RIGHT_CENTER,
            "MOUSE",
            egui::FontId::proportional(10.0),
            tune_color,
        );
    }
    if let Some((text, color)) = role {
        painter.text(
            egui::pos2(rect.right() - 10.0, rect.bottom() - 15.0),
            egui::Align2::RIGHT_CENTER,
            text,
            egui::FontId::proportional(11.0),
            color,
        );
    }

    draw_padlock(
        painter,
        lock_rect.center(),
        if lock_resp.hovered() { 15.0 } else { 13.0 },
        locked,
        lock_color(locked, dark),
    );

    let resp = resp.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(format!(
        "Click to tune VFO {} with the mouse\nDouble-click to type a frequency\n\
         Mouse wheel over a digit steps that digit",
        label
    ));
    VfoCardOut {
        resp,
        // A locked VFO cannot be tuned from the card
        wheel_step,
        lock_clicked: lock_resp.clicked(),
    }
}

/// A compact rounded button; `active` fills it with the accent colour (used for SPLIT).
pub fn pill_button(ui: &mut egui::Ui, text: &str, active: bool, tip: &str) -> egui::Response {
    pill_button_colored(ui, text, active, ACCENT, tip)
}

/// Same as `pill_button`, but the "active" fill colour is chosen by the caller
/// (TUNE uses red because it keys the transmitter).
pub fn pill_button_colored(
    ui: &mut egui::Ui,
    text: &str,
    active: bool,
    active_fill: Color32,
    tip: &str,
) -> egui::Response {
    let mut rich = egui::RichText::new(text).strong().size(13.0);
    if active {
        rich = rich.color(Color32::WHITE);
    }
    let mut btn = egui::Button::new(rich).rounding(6.0);
    if active {
        btn = btn.fill(active_fill);
    }
    ui.add_sized(egui::vec2(PILL_W, PILL_H), btn)
        .on_hover_text(tip)
}

/// Like `pill_button` but with a caller-chosen width (used for the band / mode grids).
pub fn pill_button_w(
    ui: &mut egui::Ui,
    text: &str,
    active: bool,
    width: f32,
    tip: &str,
) -> egui::Response {
    let mut rich = egui::RichText::new(text).strong().size(13.0);
    if active {
        rich = rich.color(Color32::WHITE);
    }
    let mut btn = egui::Button::new(rich).rounding(6.0);
    if active {
        btn = btn.fill(ACCENT);
    }
    ui.add_sized(egui::vec2(width, PILL_H), btn)
        .on_hover_text(tip)
}

/// A row centred across the available width. Its width is measured as it is drawn and
/// used to centre it from the next frame on (so the first frame may sit at the left).
pub fn centered_row<R>(
    ui: &mut egui::Ui,
    id: &str,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let key = egui::Id::new(("centered_row", id));
    let w: f32 = ui.data(|d| d.get_temp(key)).unwrap_or(0.0);
    let pad = ((ui.available_width() - w) / 2.0).max(0.0);
    let (r, used) = ui
        .horizontal(|ui| {
            ui.add_space(pad);
            let start = ui.cursor().left();
            let r = add_contents(ui);
            (r, ui.min_rect().right() - start)
        })
        .inner;
    if (used - w).abs() > 0.5 {
        ui.data_mut(|d| d.insert_temp(key, used));
        ui.ctx().request_repaint();
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_can_be_read_in_both_themes() {
        for dark in [true, false] {
            assert!(contrast(dim_in(dark), backdrop(dark)) >= 4.5);
            for c in [(230, 170, 40), (230, 150, 40), (60, 190, 110), (235, 85, 70), (230, 70, 70), (0, 120, 215), (110, 200, 255), (90, 90, 90)] {
                let c = Color32::from_rgb(c.0, c.1, c.2);
                assert!(contrast(readable_in(c, dark), backdrop(dark)) >= 4.5, "{c:?} {dark}");
            }
        }
        // One that is good stays as it is
        let amber = Color32::from_rgb(230, 170, 40);
        assert_eq!(readable_in(amber, true), amber);
    }

    #[test]
    fn vfo_readout() {
        assert_eq!(format_vfo(14_074_000), ("14.074.000".to_string(), 1));
        assert_eq!(format_vfo(1_840_500), ("01.840.500".to_string(), 1));
        assert_eq!(format_vfo(144_200_120), ("144.200.12".to_string(), 10));
    }
}
