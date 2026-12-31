//! DX spots shown as flags on the panadapter.
//!
//! Spots come from up to three feeds, each of which can be turned on and off on its own
//! (the "Spots" menu in the top bar): the N3FJP link, a DX cluster node over telnet
//! (DXSpider / AR-Cluster / CC Cluster, see feeds.rs) and POTA activator spots from
//! api.pota.app (feeds.rs). Every spot is tagged with its source and the continent of the
//! spotted call (dxcc.rs); the band / continent filters are applied when drawing, so
//! changing a filter takes effect at once, including on spots already received.
//!
//! N3FJP: after connecting, the link (n3fjp.rs) sends
//! `<CMD><RELAYDXSPOTS><VALUE>TRUE</VALUE></CMD>` and N3FJP then forwards every spot that
//! passes its DX Spotting "More Filtering" settings as
//! `<CMD><DXSPOT><CALL>..</CALL><FREQ>14.0143</FREQ><TIME>14:32</TIME>...</CMD>` (FREQ in MHz).
//! Only spots that arrive after the request are relayed: there is no backlog. To make up
//! for that, the newest spots are saved to dx_spots.json and restored on the next start
//! (any older than the age limit by then are dropped).

use crate::dxcc::{self, Continent};
use crate::needed::Mark;
use crate::rigctl::band_of_hz;
use eframe::egui;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const MAX_SPOTS: usize = 400;
/// A new spot of the same call closer than this replaces the old one (same band).
const SAME_BAND_HZ: i64 = 300_000;
/// The newest spots are kept here between runs.
const SAVE_FILE: &str = "dx_spots.json";
const SAVE_COUNT: usize = 100;

/// Flag layout on the panadapter.
const FLAG_ROWS: usize = 4;
/// The first flag row starts this fraction of the panadapter height down from the top.
const FLAG_TOP_FRAC: f32 = 0.10;
const FLAG_ROW_H: f32 = 17.0;
/// Spots younger than this are drawn brighter.
const FRESH_SECS: u64 = 120;

/// Where a spot came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SpotSource {
    #[default]
    N3fjp,
    Cluster,
    Pota,
}

impl SpotSource {
    pub const ALL: [SpotSource; 3] = [SpotSource::N3fjp, SpotSource::Cluster, SpotSource::Pota];

    pub fn label(self) -> &'static str {
        match self {
            SpotSource::N3fjp => "N3FJP",
            SpotSource::Cluster => "DX cluster",
            SpotSource::Pota => "POTA",
        }
    }

    pub fn short(self) -> &'static str {
        match self {
            SpotSource::N3fjp => "N3FJP",
            SpotSource::Cluster => "DXC",
            SpotSource::Pota => "POTA",
        }
    }

    /// Flag colour: amber for N3FJP (as before), sky blue for the cluster, green for POTA.
    pub fn color(self) -> egui::Color32 {
        match self {
            SpotSource::N3fjp => egui::Color32::from_rgb(255, 170, 40),
            SpotSource::Cluster => egui::Color32::from_rgb(70, 180, 255),
            SpotSource::Pota => egui::Color32::from_rgb(80, 210, 110),
        }
    }

    fn index(self) -> usize {
        match self {
            SpotSource::N3fjp => 0,
            SpotSource::Cluster => 1,
            SpotSource::Pota => 2,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Spot {
    pub call: String,
    pub freq_hz: i64,
    pub time: String,
    pub mode: String,
    pub country: String,
    pub received: Instant,
    pub source: SpotSource,
    /// Who spotted it ("W3LPL", "K1TTT-#" for a skimmer), if the feed says.
    pub spotter: String,
    /// Cluster comment, or the park reference and name for POTA.
    pub comment: String,
    /// Continent of the spotted call (None: maritime mobile or not recognised).
    pub continent: Option<Continent>,
    /// N3FJP relayed it as "New!" (by the alert chosen in N3FJP)
    pub n3_new: bool,
}

impl Spot {
    /// A spot with the continent looked up from the call.
    pub fn new(source: SpotSource, call: String, freq_hz: i64, received: Instant) -> Self {
        let continent = dxcc::continent_of(&call);
        Spot {
            call,
            freq_hz,
            time: String::new(),
            mode: String::new(),
            country: String::new(),
            received,
            source,
            spotter: String::new(),
            comment: String::new(),
            continent,
            n3_new: false,
        }
    }

    pub fn is_skimmer(&self) -> bool {
        self.spotter.contains("-#")
    }
}

/// What the panadapter shows. Built from the config each frame (see main.rs).
#[derive(Clone, Debug, Default)]
pub struct SpotFilter {
    /// Per source (SpotSource order): shown at all.
    pub show: [bool; 3],
    /// Bands (rigctl::band_of_hz ids) to hide.
    pub hidden_bands: Vec<u8>,
    /// Continents (of the spotted call) to hide...
    pub hidden_continents: Vec<Continent>,
    /// ...for these sources only (SpotSource order).
    pub continent_filter_on: [bool; 3],
    pub hide_skimmers: bool,
}

impl SpotFilter {
    pub fn passes(&self, s: &Spot) -> bool {
        let i = s.source.index();
        if !self.show[i] {
            return false;
        }
        if let Some(b) = band_of_hz(s.freq_hz) {
            if self.hidden_bands.contains(&b) {
                return false;
            }
        }
        if self.continent_filter_on[i] {
            if let Some(c) = s.continent {
                if self.hidden_continents.contains(&c) {
                    return false;
                }
            }
        }
        !(self.hide_skimmers && s.is_skimmer())
    }

    pub fn any_shown(&self) -> bool {
        self.show.iter().any(|&b| b)
    }
}

/// A spot as saved to disk: `received` becomes a wall-clock time (Unix seconds).
#[derive(Serialize, Deserialize)]
struct SavedSpot {
    call: String,
    freq_hz: i64,
    time: String,
    mode: String,
    country: String,
    received_unix: u64,
    #[serde(default)]
    source: SpotSource,
    #[serde(default)]
    spotter: String,
    #[serde(default)]
    comment: String,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The spot list, shared between the N3FJP worker (writes) and the UI (reads).
#[derive(Clone, Default)]
pub struct SpotList(Arc<Mutex<Vec<Spot>>>);

impl SpotList {
    /// Add a spot; an older spot of the same call on the same band from the same feed is
    /// replaced.
    pub fn add(&self, spot: Spot) {
        self.add_many(vec![spot]);
    }

    /// Add several spots and save once (POTA delivers its whole list every poll).
    pub fn add_many(&self, spots: Vec<Spot>) {
        if spots.is_empty() {
            return;
        }
        let mut v = self.0.lock().unwrap();
        for spot in spots {
            v.retain(|s| {
                !(s.source == spot.source
                    && s.call == spot.call
                    && (s.freq_hz - spot.freq_hz).abs() < SAME_BAND_HZ)
            });
            v.push(spot);
        }
        v.sort_by_key(|s| s.received);
        if v.len() > MAX_SPOTS {
            let extra = v.len() - MAX_SPOTS;
            v.drain(..extra);
        }
        save(&v);
    }

    /// Load the spots saved by an earlier run, dropping any older than `max_age`.
    /// Only when the list is empty, so reconnecting does not duplicate spots.
    pub fn restore(&self, max_age: Duration) {
        let mut v = self.0.lock().unwrap();
        if !v.is_empty() {
            return;
        }
        let Ok(data) = fs::read_to_string(crate::platform::config_read_path(SAVE_FILE)) else {
            return;
        };
        let Ok(saved) = serde_json::from_str::<Vec<SavedSpot>>(&data) else {
            return;
        };
        let now = unix_now();
        for s in saved {
            let age = Duration::from_secs(now.saturating_sub(s.received_unix));
            if age >= max_age {
                continue;
            }
            let Some(received) = Instant::now().checked_sub(age) else {
                continue;
            };
            let mut spot = Spot::new(s.source, s.call, s.freq_hz, received);
            spot.time = s.time;
            spot.mode = s.mode;
            spot.country = s.country;
            spot.spotter = s.spotter;
            spot.comment = s.comment;
            v.push(spot);
        }
        v.sort_by_key(|s| s.received);
        save(&v);
    }

    /// Current spots, dropping any older than `max_age`.
    pub fn current(&self, max_age: Duration) -> Vec<Spot> {
        let mut v = self.0.lock().unwrap();
        v.retain(|s| s.received.elapsed() < max_age);
        v.clone()
    }

    /// Current spots that pass `filter`. Where two feeds spot the same call on the same
    /// band, only the newest is kept, so one station does not get two flags.
    pub fn visible(&self, max_age: Duration, filter: &SpotFilter) -> Vec<Spot> {
        let mut out: Vec<Spot> = Vec::new();
        // Newest first, so the first of each call/band wins
        for s in self.current(max_age).into_iter().rev() {
            if !filter.passes(&s) {
                continue;
            }
            if out
                .iter()
                .any(|o| o.call == s.call && (o.freq_hz - s.freq_hz).abs() < SAME_BAND_HZ)
            {
                continue;
            }
            out.push(s);
        }
        out
    }

    pub fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    /// Spots held from each feed (SpotSource order).
    pub fn counts(&self) -> [usize; 3] {
        let mut n = [0; 3];
        for s in self.0.lock().unwrap().iter() {
            n[s.source.index()] += 1;
        }
        n
    }

    pub fn clear(&self) {
        let mut v = self.0.lock().unwrap();
        v.clear();
        save(&v);
    }

    /// Drop the spots of one feed (when it is turned off).
    pub fn clear_source(&self, source: SpotSource) {
        let mut v = self.0.lock().unwrap();
        v.retain(|s| s.source != source);
        save(&v);
    }
}

/// Write the newest SAVE_COUNT spots (the list is oldest first) to SAVE_FILE.
fn save(spots: &[Spot]) {
    let now = unix_now();
    let start = spots.len().saturating_sub(SAVE_COUNT);
    let saved: Vec<SavedSpot> = spots[start..]
        .iter()
        .map(|s| SavedSpot {
            call: s.call.clone(),
            freq_hz: s.freq_hz,
            time: s.time.clone(),
            mode: s.mode.clone(),
            country: s.country.clone(),
            received_unix: now.saturating_sub(s.received.elapsed().as_secs()),
            source: s.source,
            spotter: s.spotter.clone(),
            comment: s.comment.clone(),
        })
        .collect();
    if let Ok(json) = serde_json::to_string_pretty(&saved) {
        let _ = fs::write(crate::platform::config_write_path(SAVE_FILE), json);
    }
}

// ---------------------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------------------

/// One N3FJP message (with or without the `<CMD>` wrapper) -> a spot, if it is a DXSPOT with a call and a usable frequency.
pub fn parse_spot(record: &str) -> Option<Spot> {
    if !record.contains("<DXSPOT>") {
        return None;
    }
    let call = tag(record, "CALL")?.trim().to_uppercase();
    if call.is_empty() {
        return None;
    }
    let freq_hz = parse_freq_hz(tag(record, "FREQ")?)?;
    let text = |name: &str| tag(record, name).unwrap_or("").trim().to_string();
    let mut spot = Spot::new(SpotSource::N3fjp, call, freq_hz, Instant::now());
    spot.time = text("TIME");
    spot.mode = text("MODE");
    spot.country = text("COUNTRY");
    spot.spotter = text("SPOTTER");
    spot.comment = text("COMMENT");
    spot.n3_new = text("MULT").to_ascii_uppercase().contains("NEW");
    Some(spot)
}

fn tag<'a>(record: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{}>", name);
    let close = format!("</{}>", name);
    let start = record.find(&open)? + open.len();
    let end = record[start..].find(&close)? + start;
    Some(&record[start..end])
}

/// N3FJP sends MHz ("14.0143"). kHz or Hz are accepted too, just in case.
fn parse_freq_hz(text: &str) -> Option<i64> {
    let v: f64 = text.trim().replace(',', ".").parse().ok()?;
    let hz = if v < 1_000.0 {
        v * 1_000_000.0
    } else if v < 1_000_000.0 {
        v * 1_000.0
    } else {
        v
    };
    let hz = hz.round() as i64;
    (100_000..=500_000_000).contains(&hz).then_some(hz)
}

// ---------------------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------------------

/// A flag drawn on the panadapter; `rect` is the label, for hit-testing clicks.
#[derive(Clone)]
pub struct SpotFlag {
    pub rect: egui::Rect,
    pub spot: Spot,
}

/// What is known of a spot's country
#[derive(Clone, Default)]
pub struct Country {
    pub name: String,
    pub mark: Option<Mark>,
    pub note: &'static str,
}

/// The colours of a needed country's flag: fill, text
pub fn mark_colors(m: Mark) -> (egui::Color32, egui::Color32) {
    match m {
        Mark::New => (egui::Color32::from_rgb(214, 16, 28), egui::Color32::WHITE),
        Mark::Needed => (egui::Color32::from_rgb(255, 238, 0), egui::Color32::BLACK),
    }
}

/// Draw a flag for every spot inside the displayed span and return the one under the pointer.
///
/// `half_span_hz` is the same value main.rs keeps in `span_hz` (half the displayed width:
/// the "100K" button stores 50_000), so pixel x maps to `center + (x - cx) * 2 * half / width`,
/// the same formula the click-to-tune code uses.
pub fn draw_spots(
    painter: &egui::Painter,
    rect: egui::Rect,
    center_hz: i64,
    half_span_hz: i64,
    spots: &[Spot],
    pointer: Option<egui::Pos2>,
    country_of: &dyn Fn(&Spot) -> Country,
) -> Option<SpotFlag> {
    if half_span_hz <= 0 || spots.is_empty() {
        return None;
    }
    let width = rect.width().max(1.0);
    let hz_to_x = |hz: i64| -> f32 {
        rect.center().x + ((hz - center_hz) as f32 / (2 * half_span_hz) as f32) * width
    };

    let mut visible: Vec<(f32, &Spot)> = spots
        .iter()
        .filter(|s| (s.freq_hz - center_hz).abs() <= half_span_hz)
        .map(|s| (hz_to_x(s.freq_hz), s))
        .collect();
    visible.sort_by(|a, b| a.0.total_cmp(&b.0));

    let font = egui::FontId::proportional(12.0);
    let mut row_right = [f32::NEG_INFINITY; FLAG_ROWS];
    let mut hovered: Option<(SpotFlag, Country)> = None;
    // Needed countries are drawn after the others, so that they stay readable in a crowd
    let mut last = Vec::new();

    for (x, spot) in visible {
        let country = country_of(spot);
        // Fresh spots: solid flag in the feed's colour. Older: dark flag, coloured text.
        let fresh = spot.received.elapsed() < Duration::from_secs(FRESH_SECS);
        let c = spot.source.color();
        let (fill, text_col, pole_col) = if fresh {
            (
                egui::Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), 230),
                egui::Color32::BLACK,
                egui::Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), 150),
            )
        } else {
            (
                egui::Color32::from_rgba_unmultiplied(20, 22, 28, 210),
                c,
                egui::Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), 90),
            )
        };

        // A needed country stands out, fresh or not
        let (fill, text_col, pole_col) = match country.mark {
            Some(m) => (mark_colors(m).0, mark_colors(m).1, mark_colors(m).0),
            None => (fill, text_col, pole_col),
        };

        let galley = painter.layout_no_wrap(spot.call.clone(), font.clone(), text_col);
        let w = galley.size().x + 8.0;
        let h = galley.size().y + 2.0;

        // Flag hangs to the right of its pole, or to the left near the right edge
        let left = if x + w > rect.right() { x - w } else { x };

        // First row with room; otherwise the row that frees up soonest (overlap)
        let row = (0..FLAG_ROWS)
            .find(|&r| row_right[r] + 2.0 < left)
            .unwrap_or_else(|| {
                (0..FLAG_ROWS)
                    .min_by(|&a, &b| row_right[a].total_cmp(&row_right[b]))
                    .unwrap_or(0)
            });
        row_right[row] = left + w;

        let top = rect.top() + rect.height() * FLAG_TOP_FRAC + row as f32 * FLAG_ROW_H;
        let flag = egui::Rect::from_min_size(egui::pos2(left, top), egui::vec2(w, h));

        last.push((x, top, flag, galley, fill, text_col, pole_col, spot, country));
    }
    last.sort_by_key(|f| f.8.mark.is_some());

    for (x, top, flag, galley, fill, text_col, pole_col, spot, country) in last {
        // Pole: solid under the flag, faint the rest of the way down
        painter.line_segment(
            [egui::pos2(x, top), egui::pos2(x, rect.bottom())],
            egui::Stroke::new(1.0_f32, pole_col),
        );
        painter.rect_filled(flag, 2.0, fill);
        painter.galley(flag.min + egui::vec2(4.0, 1.0), galley, text_col);

        if pointer.is_some_and(|p| flag.contains(p)) {
            hovered = Some((SpotFlag { rect: flag, spot: spot.clone() }, country));
        }
    }

    // Details for the hovered flag, drawn last so they sit on top
    if let Some((h, country)) = &hovered {
        let s = &h.spot;
        let mut text = format!("{}  {}", s.call, crate::widgets::format_freq(s.freq_hz));
        if !s.time.is_empty() {
            text.push_str(&format!("  {}z", s.time));
        }
        if !s.mode.is_empty() {
            text.push_str(&format!("  {}", s.mode));
        }
        let name = if s.country.is_empty() { &country.name } else { &s.country };
        if !name.is_empty() {
            text.push_str(&format!("  {}", name));
        }
        if let Some(c) = s.continent {
            text.push_str(&format!("  {}", c.code()));
        }
        if !country.note.is_empty() {
            text.push_str(&format!("\n{}", country.note));
        }
        text.push_str(&format!("\n{}", s.source.label()));
        if !s.spotter.is_empty() {
            text.push_str(&format!(" de {}", s.spotter));
        }
        if !s.comment.is_empty() {
            let mut c: String = s.comment.chars().take(60).collect();
            if s.comment.chars().count() > 60 {
                c.push('…');
            }
            text.push_str(&format!(": {}", c));
        }
        text.push_str(&format!(
            "\n{} min ago.  Click: tune.  Double-click: tune and send the call to N3FJP.",
            s.received.elapsed().as_secs() / 60
        ));

        let galley =
            painter.layout_no_wrap(text, egui::FontId::monospace(12.0), egui::Color32::WHITE);
        let size = galley.size() + egui::vec2(12.0, 6.0);
        let mut min = egui::pos2(h.rect.left(), h.rect.bottom() + 3.0);
        if min.x + size.x > rect.right() {
            min.x = (rect.right() - size.x).max(rect.left());
        }
        let bg = egui::Rect::from_min_size(min, size);
        painter.rect_filled(
            bg,
            3.0,
            egui::Color32::from_rgba_unmultiplied(15, 17, 22, 235),
        );
        painter.rect_stroke(bg, 3.0, egui::Stroke::new(1.0_f32, s.source.color()));
        painter.galley(min + egui::vec2(6.0, 3.0), galley, egui::Color32::WHITE);
    }

    hovered.map(|h| h.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_n3fjp_spot() {
        let r = "<CMD><DXSPOT><CALL>k1abc</CALL><PFX>K</PFX><FREQ>14.0143</FREQ>\
                 <TIME>14:32</TIME><COUNTRY>USA</COUNTRY><MODE>CW</MODE></CMD>";
        let s = parse_spot(r).unwrap();
        assert_eq!(s.call, "K1ABC");
        assert_eq!(s.freq_hz, 14_014_300);
        assert_eq!(s.time, "14:32");
        assert_eq!(s.mode, "CW");
        assert_eq!(s.source, SpotSource::N3fjp);
        assert_eq!(s.continent, Some(Continent::NA));
    }

    fn spot(source: SpotSource, call: &str, hz: i64) -> Spot {
        Spot::new(source, call.to_string(), hz, Instant::now())
    }

    #[test]
    fn filter_bands_continents_sources() {
        let f = SpotFilter {
            show: [true, true, false],
            hidden_bands: vec![9], // 10 m
            hidden_continents: vec![Continent::NA],
            continent_filter_on: [false, true, false],
            hide_skimmers: false,
        };
        assert!(f.passes(&spot(SpotSource::Cluster, "JA1ABC", 14_025_000)));
        assert!(!f.passes(&spot(SpotSource::Cluster, "K1ABC", 14_025_000)));
        // NA filter is off for N3FJP
        assert!(f.passes(&spot(SpotSource::N3fjp, "K1ABC", 14_025_000)));
        assert!(!f.passes(&spot(SpotSource::Cluster, "JA1ABC", 28_025_000)));
        assert!(!f.passes(&spot(SpotSource::Pota, "DL1ABC", 14_025_000)));
    }

    #[test]
    fn ignores_other_commands() {
        assert!(parse_spot("<CMD><CHANGEFREQ><VALUE>14.07</VALUE></CMD>").is_none());
    }

    #[test]
    fn freq_units() {
        assert_eq!(parse_freq_hz("7.22802"), Some(7_228_020));
        assert_eq!(parse_freq_hz("14025.0"), Some(14_025_000));
        assert_eq!(parse_freq_hz("garbage"), None);
    }
}
