//! Lines in the panadapter where a ham band ends (red) and where phone begins in it (orange).
//!
//! The US limits, for an Extra class license (47 CFR 97.301 and 97.305; ARRL's frequency
//! allocations page).

use eframe::egui;

/// Where transmitting is allowed at all. On 60 m that is one segment and four channels, each
/// 2.8 kHz wide.
const BANDS: [(i64, i64); 16] = [
    (1_800_000, 2_000_000),
    (3_500_000, 4_000_000),
    (5_330_600, 5_333_400),
    (5_346_600, 5_349_400),
    (5_351_500, 5_366_500),
    (5_371_600, 5_374_400),
    (5_403_600, 5_406_400),
    (7_000_000, 7_300_000),
    (10_100_000, 10_150_000),
    (14_000_000, 14_350_000),
    (18_068_000, 18_168_000),
    (21_000_000, 21_450_000),
    (24_890_000, 24_990_000),
    (28_000_000, 29_700_000),
    (50_000_000, 54_000_000),
    (144_000_000, 148_000_000),
];

/// Where phone begins, up to the end of the band (160 m: all of it; 30 m: none)
const PHONE: [i64; 9] = [
    3_600_000, 7_125_000, 14_150_000, 18_110_000, 21_200_000, 24_930_000, 28_300_000, 50_100_000, 144_100_000,
];

const RED: egui::Color32 = egui::Color32::from_rgb(255, 40, 40);
const ORANGE: egui::Color32 = egui::Color32::from_rgb(255, 165, 0);

#[derive(Clone, Copy, PartialEq, Debug)]
enum Line {
    /// The band is above it (true) or below
    Edge(bool),
    Phone,
}

/// The lines from `lo` to `hi`
fn lines(lo: i64, hi: i64) -> Vec<(i64, Line)> {
    let mut v: Vec<(i64, Line)> = BANDS.iter().flat_map(|b| [(b.0, Line::Edge(true)), (b.1, Line::Edge(false))]).collect();
    v.extend(PHONE.map(|f| (f, Line::Phone)));
    v.retain(|(f, _)| (lo..=hi).contains(f));
    v
}

/// 60 m, which this program takes as 5.0 to 5.5 MHz: what lies between the segment and the
/// channels, and on both sides of them
const SIXTY: (i64, i64) = (5_000_000, 5_500_000);

fn no_zones(lo: i64, hi: i64) -> Vec<(i64, i64)> {
    let mut v = Vec::new();
    let mut from = SIXTY.0;
    for (a, b) in BANDS.into_iter().filter(|b| (SIXTY.0..SIXTY.1).contains(&b.0)).chain([(SIXTY.1, SIXTY.1)]) {
        v.push((from.max(lo), a.min(hi)));
        from = b;
    }
    v.retain(|(a, b)| a < b);
    v
}

/// What to say on 60 m about transmitting with the dial at `hz` in this mode (the K3's number),
/// by where the signal lies: 1.5 kHz above the dial in USB, and 2.8 kHz wide in SSB
fn sixty_note(hz: i64, mode: Option<u8>) -> Option<(i64, &'static str)> {
    if !(SIXTY.0..SIXTY.1).contains(&hz) {
        return None;
    }
    let (at, half) = match mode {
        Some(1) => (hz - 1500, 1400),
        Some(2) => (hz + 1500, 1400),
        // (digital signals are narrower, and may be anywhere in the passband)
        Some(6) => (hz + 1500, 0),
        Some(9) => (hz - 1500, 0),
        _ => (hz, 0),
    };
    // (100 Hz over is let pass: nobody's channel is that exact)
    let inside = |b: &&(i64, i64)| b.0 - 100 <= at - half && at + half <= b.1 + 100;
    let text = match BANDS.iter().find(inside) {
        Some((lo, hi)) if hi - lo > 10_000 => "9W ERP MAX",
        Some(_) => "100W ERP MAX",
        None => "OUT OF BAND",
    };
    Some((at, text))
}

/// 60 m: the power limit, large and red where the radio would transmit
pub fn draw_sixty(painter: &egui::Painter, rect: egui::Rect, center_hz: i64, half_span_hz: i64, tx_hz: i64, tx_mode: Option<u8>) {
    let Some((at, text)) = sixty_note(tx_hz, tx_mode) else { return };
    if half_span_hz <= 0 || (at - center_hz).abs() > half_span_hz {
        return;
    }
    let x = rect.center().x + ((at - center_hz) as f32 / (2 * half_span_hz) as f32) * rect.width();
    let galley = painter.layout_no_wrap(text.into(), egui::FontId::proportional(22.0), RED);
    // Under the spot flags
    let y = rect.top() + (rect.height() * 0.3).clamp(100.0, 150.0);
    let left = (x - galley.size().x / 2.0).clamp(rect.left() + 8.0, (rect.right() - galley.size().x - 8.0).max(rect.left() + 8.0));
    let at = egui::pos2(left, y);
    let back = egui::Rect::from_min_size(at, galley.size()).expand2(egui::vec2(8.0, 3.0));
    painter.rect(back, 4.0, egui::Color32::from_black_alpha(215), egui::Stroke::new(1.5_f32, RED));
    // (twice, a hair apart: bold)
    painter.galley(at + egui::vec2(0.7, 0.0), galley.clone(), RED);
    painter.galley(at, galley, RED);
}

pub fn draw(painter: &egui::Painter, rect: egui::Rect, center_hz: i64, half_span_hz: i64) {
    if half_span_hz <= 0 {
        return;
    }
    let shadow = egui::Color32::from_black_alpha(150);
    let (lo, hi) = (center_hz - half_span_hz, center_hz + half_span_hz);
    let to_x = |hz: i64| rect.center().x + ((hz - center_hz) as f32 / (2 * half_span_hz) as f32) * rect.width();
    for (a, b) in no_zones(lo, hi) {
        let zone = egui::Rect::from_x_y_ranges(to_x(a)..=to_x(b), rect.y_range());
        painter.rect_filled(zone, 0.0, egui::Color32::from_rgba_unmultiplied(255, 240, 140, 28));
    }
    for (hz, line) in lines(lo, hi) {
        let x = to_x(hz);
        let color = if line == Line::Phone { ORANGE } else { RED };
        painter.vline(x, rect.y_range(), egui::Stroke::new(5.0_f32, shadow));
        if line == Line::Phone {
            let ends = [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())];
            painter.extend(egui::Shape::dashed_line(&ends, egui::Stroke::new(2.0_f32, color), 9.0, 6.0));
        } else {
            painter.vline(x, rect.y_range(), egui::Stroke::new(2.5_f32, color));
        }
        // At the bottom, on the side it speaks of (none on 60 m, where they would crowd)
        if (SIXTY.0..SIXTY.1).contains(&hz) {
            continue;
        }
        let (text, right) = match line {
            Line::Edge(above) => ("OUT OF BAND", !above),
            Line::Phone => ("SSB", true),
        };
        let galley = painter.layout_no_wrap(text.into(), egui::FontId::proportional(11.0), color);
        let left = if right { x + 6.0 } else { x - 6.0 - galley.size().x };
        let at = egui::pos2(left, rect.bottom() - galley.size().y - 5.0);
        painter.rect_filled(egui::Rect::from_min_size(at, galley.size()).expand2(egui::vec2(3.0, 1.0)), 2.0, shadow);
        painter.galley(at, galley, color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn where_the_lines_are() {
        // 30 m, 100 kHz shown: both edges, no phone
        assert_eq!(lines(10_075_000, 10_175_000), [(10_100_000, Line::Edge(true)), (10_150_000, Line::Edge(false))]);
        assert_eq!(lines(14_130_000, 14_170_000), [(14_150_000, Line::Phone)]);
        assert!(lines(14_050_000, 14_100_000).is_empty());
        // 60 m: what is not allowed
        assert_eq!(no_zones(5_360_000, 5_375_000), [(5_366_500, 5_371_600), (5_374_400, 5_375_000)]);
        assert_eq!(no_zones(5_325_000, 5_420_000).len(), 6);
        assert!(no_zones(5_353_000, 5_360_000).is_empty() && no_zones(14_000_000, 14_400_000).is_empty());
        // The power limits: the segment, the channels by their usual USB dial, and elsewhere
        let note = |hz, m| sixty_note(hz, Some(m)).map(|n| n.1);
        assert_eq!(note(5_355_000, 2), Some("9W ERP MAX"));
        for dial in [5_330_500, 5_346_500, 5_371_500, 5_403_500] {
            assert_eq!(note(dial, 2), Some("100W ERP MAX"));
            assert_eq!(note(dial + 1_500, 3), Some("100W ERP MAX")); // CW on the centre
        }
        assert_eq!(note(5_365_000, 2), Some("OUT OF BAND")); // the dial is inside, the signal is not
        assert_eq!(note(5_365_000, 3), Some("9W ERP MAX"));
        assert_eq!(note(5_357_000, 6), Some("9W ERP MAX"));
        assert_eq!(note(5_390_000, 2), Some("OUT OF BAND"));
        assert_eq!(note(14_100_000, 2), None);
        // Every phone line lies inside a band, and the bands are the ones the program knows
        for f in PHONE {
            assert!(BANDS.iter().any(|b| b.0 < f && f < b.1));
        }
        for (lo, hi) in BANDS {
            assert!(lo < hi && crate::rigctl::band_of_hz(lo).is_some() && crate::rigctl::band_of_hz(lo) == crate::rigctl::band_of_hz(hi));
        }
    }
}
