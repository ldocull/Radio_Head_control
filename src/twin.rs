//! The twin meters: the S-meter in the upper left corner and the rotator in the upper right,
//! as two of the same instrument. The rotator's is after the old CDR control boxes: a needle
//! over a straight scale from end to end, instead of a compass.

use crate::meters;
use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Stroke};

/// Both have this size
pub const SIZE: egui::Vec2 = egui::vec2(227.0, 117.0);
/// The width its drawing is laid out in
const BASE_W: f32 = 284.0;
/// The height of the band under the face, in SIZE's points
pub const BAND_H: f32 = 32.0;
/// The arc: its radius and the middle's top, and how far it goes to each side, degrees
const R: f32 = 165.0;
const TOP: f32 = 31.0;
const SWING: f32 = 43.0;

pub struct Colors {
    pub face: Color32,
    pub band: Color32,
    pub edge: Color32,
    pub ink: Color32,
    pub dim: Color32,
    pub blue: Color32,
    pub needle: Color32,
}

pub fn colors(dark: bool) -> Colors {
    let c = Color32::from_rgb;
    if dark {
        Colors {
            face: c(17, 19, 23), band: c(34, 37, 43), edge: c(56, 61, 71), ink: c(222, 225, 230), dim: c(146, 153, 163),
            blue: c(128, 142, 255), needle: c(250, 155, 35),
        }
    } else {
        Colors {
            face: c(250, 250, 247), band: c(228, 232, 238), edge: c(190, 198, 210), ink: c(35, 38, 44), dim: c(98, 104, 114),
            blue: c(55, 75, 215), needle: c(225, 105, 0),
        }
    }
}

/// One meter's face, for drawing on it
struct Face<'a> {
    p: &'a egui::Painter,
    pivot: Pos2,
    k: f32,
}

impl Face<'_> {
    /// `f`: -1 at the left end of the scale to 1 at the right; `r`: from the pivot
    fn at(&self, r: f32, f: f32) -> Pos2 {
        let a = (f * SWING).to_radians();
        self.pivot + egui::vec2(a.sin(), -a.cos()) * r * self.k
    }
    fn arc(&self, r: f32, from: f32, to: f32, w: f32, c: Color32) {
        let pts = (0..=48).map(|i| self.at(r, from + (to - from) * i as f32 / 48.0)).collect();
        self.p.add(egui::Shape::line(pts, Stroke::new(w * self.k, c)));
    }
    fn tick(&self, r: f32, f: f32, len: f32, w: f32, c: Color32) {
        self.p.line_segment([self.at(r, f), self.at(r + len, f)], Stroke::new((w * self.k).max(1.0), c));
    }
    fn label(&self, r: f32, f: f32, s: &str, size: f32, c: Color32) {
        self.p.text(self.at(r, f), Align2::CENTER_CENTER, s, FontId::proportional(size * self.k), c);
    }
    fn needle(&self, f: f32, c: Color32) {
        self.p.line_segment([self.at(60.0, f), self.at(R + 3.0, f)], Stroke::new(3.2 * self.k, c));
    }
}

fn pivot(rect: Rect) -> (Pos2, f32) {
    let k = rect.width() / BASE_W;
    (egui::pos2(rect.center().x, rect.top() + (TOP + R) * k), k)
}

pub fn band(rect: Rect) -> Rect {
    Rect::from_min_max(egui::pos2(rect.left(), rect.bottom() - BAND_H), rect.max)
}

/// The box, its band and what `draw` puts on the face
fn body(p: &egui::Painter, rect: Rect, c: &Colors, draw: impl FnOnce(&Face)) {
    let band = band(rect);
    p.rect_filled(rect, 7.0, c.face);
    let (pivot, k) = pivot(rect);
    let inside = p.with_clip_rect(Rect::from_min_max(rect.min, egui::pos2(rect.right(), band.top())).intersect(p.clip_rect()));
    draw(&Face { p: &inside, pivot, k });
    let low = egui::Rounding { nw: 0.0, ne: 0.0, sw: 7.0, se: 7.0 };
    p.rect_filled(band, low, c.band);
    p.hline(rect.x_range(), band.top(), Stroke::new(1.0_f32, c.edge));
    p.rect_stroke(rect, 7.0, Stroke::new(1.0_f32, c.edge));
}

/// The S-meter, with the SWR or the power under it. `needle`: -1 to 1 along the scales.
pub fn paint_s_meter(p: &egui::Painter, rect: Rect, dark: bool, needle: f32, dial: &meters::Dial) {
    let c = colors(dark);
    body(p, rect, &c, |f| {
        f.arc(R, -1.0, 0.0, 2.0, c.ink);
        f.arc(R, 0.0, 1.0, 2.5, c.blue);
        for &(v, at, s) in dial.upper.iter().filter(|t| !t.2.is_empty()) {
            let col = if v > 9.0 { c.blue } else { c.ink };
            f.tick(R, at, 6.0, 1.6, col);
            f.label(R + 15.0, at, s, 13.5, col);
        }
        const R2: f32 = R - 21.0;
        if let Some(from) = dial.red_from {
            f.arc(R2 + 2.5, from, 0.95, 5.0, Color32::from_rgb(215, 50, 45));
        }
        f.arc(R2, -1.0, 1.0, 1.6, c.dim);
        for &(_, at, s) in dial.lower.iter().filter(|t| !t.2.is_empty()) {
            f.tick(R2, at, -5.0, 1.4, c.dim);
            f.label(R2 - 12.5, at, s, if s == "∞" { 15.0 } else { 11.5 }, c.dim);
        }
        f.needle(needle, c.needle);
    });
    let b = band(rect);
    let y = b.center().y;
    // What the needle shows now in full, the other one dim
    let (l, r) = if dial.tx { (c.dim, c.ink) } else { (c.ink, c.dim) };
    p.text(egui::pos2(b.left() + 12.0, y), Align2::LEFT_CENTER, &dial.s_txt, FontId::monospace(15.0), l);
    let t = p.text(egui::pos2(b.right() - 12.0, y), Align2::RIGHT_CENTER, &dial.lower_txt, FontId::monospace(15.0), r);
    p.text(egui::pos2(t.left() - 6.0, y), Align2::RIGHT_CENTER, dial.name, FontId::proportional(11.0), c.dim);
}

/// Where a heading is on the scale, -1 to 1. `mid`: the heading in the middle, 180 or 0.
pub fn place(deg: f32, mid: f32) -> f32 {
    let d = (deg - mid + 180.0).rem_euclid(360.0) - 180.0;
    d / 180.0
}

/// Close to the end of the scale the needle stays at the end where it was: the two are the same
/// heading, and a degree of jitter would send it from one to the other.
pub fn needle_place(deg: f32, mid: f32, last: Option<f32>) -> f32 {
    let f = place(deg, mid);
    match last {
        Some(l) if f.abs() > 0.985 && l.abs() > 0.9 && f.signum() != l.signum() => l.signum(),
        _ => f,
    }
}

/// The heading under the mouse, on the face
pub fn heading_at(rect: Rect, at: Pos2, mid: f32) -> Option<u32> {
    if at.y >= band(rect).top() {
        return None;
    }
    let v = at - pivot(rect).0;
    let f = v.x.atan2(-v.y).to_degrees() / SWING;
    (f.abs() <= 1.06).then(|| ((f.clamp(-1.0, 1.0) * 180.0 + mid).rem_euclid(360.0).round() as u32) % 360)
}

pub struct Rotator {
    /// The needle's place on the scale
    pub needle: Option<f32>,
    pub target: Option<f32>,
    /// The bearing under the mouse
    pub under: Option<f32>,
    /// The heading in the middle of the scale
    pub mid: f32,
    pub overlap: bool,
}

pub fn paint_rotator(p: &egui::Painter, rect: Rect, dark: bool, r: &Rotator, green: Color32) {
    let c = colors(dark);
    body(p, rect, &c, |f| {
        f.arc(R, -1.0, 1.0, 2.0, c.ink);
        for i in -18..=18 {
            let deg = (r.mid as i32 + i * 10).rem_euclid(360);
            let at = i as f32 / 18.0;
            let (len, w, col) = match deg {
                d if d % 90 == 0 => (8.0, 1.8, c.ink),
                d if d % 30 == 0 => (6.0, 1.6, c.ink),
                _ => (3.5, 1.0, c.dim),
            };
            f.tick(R, at, len, w, col);
            match deg {
                0 => f.label(R + 17.0, at, "N", 16.0, c.ink),
                90 => f.label(R + 17.0, at, "E", 16.0, c.ink),
                180 => f.label(R + 17.0, at, "S", 16.0, c.ink),
                270 => f.label(R + 17.0, at, "W", 16.0, c.ink),
                d if d % 30 == 0 => f.label(R + 14.0, at, &d.to_string(), 10.5, c.dim),
                _ => {}
            }
        }
        if let Some(u) = r.under {
            f.tick(R - 60.0, place(u, r.mid), 60.0, 1.2, green.gamma_multiply(0.6));
        }
        // Where it is to go: a mark under the scale
        if let Some(t) = r.target {
            let at = place(t, r.mid);
            let (tip, foot) = (f.at(R - 3.0, at), f.at(R - 17.0, at));
            let side = (tip - foot).rot90() * 0.5;
            f.p.add(egui::Shape::convex_polygon(vec![tip, foot + side, foot - side], green, Stroke::NONE));
        }
        if let Some(n) = r.needle {
            f.needle(n, c.needle);
        }
        // In the lower corner the needle is not in
        let x = if r.needle.is_some_and(|n| n < 0.0) { rect.right() - 68.0 } else { rect.left() + 10.0 };
        let low = egui::pos2(x, band(rect).top() - 9.0);
        if r.overlap {
            let amber = if dark { Color32::from_rgb(255, 190, 40) } else { Color32::from_rgb(190, 110, 0) };
            f.p.circle_filled(low + egui::vec2(3.0, 0.0), 3.5, amber);
            f.p.text(low + egui::vec2(11.0, 0.0), Align2::LEFT_CENTER, "OVERLAP", FontId::proportional(9.5), amber);
        } else if r.needle.is_none() {
            f.p.text(low, Align2::LEFT_CENTER, "no data", FontId::proportional(11.0), c.dim);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_heading_has_its_place_on_the_scale() {
        for (deg, mid, f) in [(180.0, 180.0, 0.0), (90.0, 180.0, -0.5), (270.0, 180.0, 0.5), (0.0, 0.0, 0.0), (270.0, 0.0, -0.5), (90.0, 0.0, 0.5)] {
            assert!((place(deg, mid) - f).abs() < 1e-4, "{deg} {mid}");
        }
        assert!(place(359.0, 180.0) > 0.98 && place(1.0, 180.0) < -0.98);
        // Jitter at the end does not send the needle across; a real move does
        assert_eq!(needle_place(0.5, 180.0, Some(0.99)), 1.0);
        assert_eq!(needle_place(359.5, 180.0, Some(-1.0)), -1.0);
        assert!(needle_place(10.0, 180.0, Some(1.0)) < -0.9);
        assert!(needle_place(359.5, 180.0, None) > 0.99);
    }

    #[test]
    fn a_click_finds_the_heading_it_is_drawn_at() {
        let rect = Rect::from_min_size(egui::pos2(900.0, 12.0), SIZE);
        let (pivot, k) = pivot(rect);
        for mid in [0.0, 180.0] {
            for deg in (5..360).step_by(35).filter(|&d| d != 180) {
                let a = (place(deg as f32, mid) * SWING).to_radians();
                let at = pivot + egui::vec2(a.sin(), -a.cos()) * (R - 5.0) * k;
                assert_eq!(heading_at(rect, at, mid), Some(deg));
            }
        }
        assert_eq!(heading_at(rect, rect.center_bottom() - egui::vec2(0.0, 5.0), 180.0), None);
    }
}
