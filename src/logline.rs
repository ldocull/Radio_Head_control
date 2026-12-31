//! The log line: N3FJP's QSO entry boxes mirrored under the panadapter / meters.
//!
//! N3FJP reports every change to its boxes (SETUPDATESTATE, see n3fjp.rs) and each edit
//! here is written back with UPDATE, so both sides show the same QSO. Typing a call and
//! leaving the Call box (Tab, Enter or a click) runs N3FJP's call lookup (CALLTAB), which
//! fills in name, state, country and so on, and gives bearing, distance and continent.
//!
//! COMMENTS has a second row, as long as the line.
//!
//! Keys in the line: Tab / Shift+Tab move right / left and wrap around, Enter logs the QSO,
//! Esc clears every box (here and in N3FJP).

use crate::n3fjp::N3fjpLink;
use crate::needed::{self, Mark, Status};
use eframe::egui;
use std::time::{Duration, Instant};

/// Boxes N3FJP may use for the exchange (label, N3FJP control).
pub const EXCH_BOXES: [(&str, &str); 11] = [
    // Also the NAME box: here so a contest exchange (e.g. MST: NAME, NR) reads in order
    ("Name", "TXTENTRYNAMER"),
    ("Serial Rcvd", "TXTENTRYSERIALNOR"),
    // Filled with the number a CW message sends for {NR}
    ("Serial Sent", "TXTENTRYSERIALNOS"),
    ("Section", "TXTENTRYSECTION"),
    ("Class", "TXTENTRYCLASS"),
    ("Check", "TXTENTRYCHECK"),
    ("SPC #", "TXTENTRYSPCNUM"),
    ("Grid", "TXTENTRYGRID"),
    ("Other 1", "TXTENTRYOTHER1"),
    ("Other 2", "TXTENTRYOTHER2"),
    ("Other 3", "TXTENTRYOTHER3"),
];

/// The three EXCH columns' boxes until changed: serial, check, section.
pub const DEFAULT_EXCH_BOXES: [&str; 3] = ["TXTENTRYSERIALNOR", "TXTENTRYCHECK", "TXTENTRYSECTION"];

struct Field {
    label: &'static str,
    /// N3FJP control; "" for an exchange column, whose box is chosen in the line.
    control: &'static str,
    width: f32,
    upper: bool,
    /// False: shown only (N3FJP fills it and asks that it is not written).
    editable: bool,
}

const FIELDS: [Field; 13] = [
    Field { label: "CALL", control: "TXTENTRYCALL", width: 92.0, upper: true, editable: true },
    Field { label: "SENT", control: "TXTENTRYRSTS", width: 40.0, upper: true, editable: true },
    Field { label: "REC", control: "TXTENTRYRSTR", width: 40.0, upper: true, editable: true },
    Field { label: "EXCH", control: "", width: 64.0, upper: true, editable: true },
    Field { label: "EXCH", control: "", width: 64.0, upper: true, editable: true },
    Field { label: "EXCH", control: "", width: 64.0, upper: true, editable: true },
    Field { label: "NAME", control: "TXTENTRYNAMER", width: 90.0, upper: false, editable: true },
    Field { label: "STATE", control: "TXTENTRYSTATE", width: 40.0, upper: true, editable: true },
    Field { label: "COUNTY", control: "TXTENTRYCOUNTYR", width: 90.0, upper: false, editable: true },
    Field { label: "COUNTRY", control: "TXTENTRYCOUNTRYWORKED", width: 110.0, upper: false, editable: false },
    Field { label: "MODE", control: "TXTENTRYMODE", width: 46.0, upper: true, editable: true },
    Field { label: "POWER", control: "TXTENTRYPOWER", width: 46.0, upper: false, editable: true },
    // A row of its own under the others, as long as they are together
    Field { label: "COMMENTS", control: "TXTENTRYCOMMENTS", width: 0.0, upper: false, editable: true },
];
/// Text and boxes, relative to egui's normal sizes (for readability across the room).
const SCALE: f32 = 1.3;
const CALL: usize = 0;
const COMMENTS: usize = N - 1;
const POWER: usize = COMMENTS - 1;
/// The first of the three exchange columns.
const EXCH: usize = 3;
const EXCH_N: usize = 3;
/// Room kept at the end of the line for the call's bearing / distance / continent.
const LOOKUP_W: f32 = 200.0;
/// The LOG QSO button at the end of the boxes
const LOG_W: f32 = 84.0;
/// In a window as narrow as Larry's smallest these give up what the button needs
const NARROW: [(&str, f32); 3] = [("NAME", 70.0), ("COUNTY", 60.0), ("COUNTRY", 80.0)];
const NARROW_LOOKUP_W: f32 = 182.0;
const N: usize = FIELDS.len();

/// After a new call, wait this long for N3FJP's lookup before logging on Enter.
const LOOKUP_WAIT: Duration = Duration::from_millis(500);
/// Two clicks on LOG QSO closer than this are one
const LOG_AGAIN: Duration = Duration::from_millis(1500);
/// Read every box again this long after a clear or a logged QSO, in case N3FJP did not
/// report each box it emptied.
const RESYNC_DELAY: Duration = Duration::from_millis(400);

/// Ignore N3FJP's value for a box this long after it was edited here.
const ECHO_HOLD: Duration = Duration::from_millis(600);

/// What the line did this frame, for the app.
#[derive(Default)]
pub struct LineEvents {
    /// Enter or Esc was used here: the app's own Enter / Esc handling must skip it.
    pub took_key: bool,
    /// Asked N3FJP to log the QSO.
    pub logging: bool,
    /// Cleared the entry.
    pub cleared: bool,
    /// An exchange column's box was changed (save the setting).
    pub exch_changed: bool,
}

#[derive(Default)]
pub struct LogLine {
    vals: [String; N],
    /// When the value shown was last taken from N3FJP (or written to it).
    seen: [Option<Instant>; N],
    /// When each box was last edited here: N3FJP's echoes of the keystrokes are ignored
    /// for a moment after, so the text does not flicker.
    edited: [Option<Instant>; N],
    /// The call N3FJP last looked up (or was given with its lookup already run).
    tabbed_call: String,
    /// When N3FJP was last asked from here to look a call up
    tabbed_at: Option<Instant>,
    /// LOG QSO was clicked: a second click of the same is not another contact
    log_clicked: Option<Instant>,
    pending_enter: Option<Instant>,
    resync_at: Option<Instant>,
    was_connected: bool,
    focus_to: Option<usize>,
    /// The power written to N3FJP from the radio, for this contact
    auto_power: Option<String>,
    /// Another one was put there by hand, here or in N3FJP: it stays until the next contact
    own_power: bool,
    /// The one to write, and since when it has been the same
    power_wish: Option<(String, Instant)>,
}

/// What to do about N3FJP's POWER box, which holds `now`: Some(true) write ours, Some(false)
/// it was changed by hand
fn power_step(wish: &str, now: &str, auto: Option<&str>) -> Option<bool> {
    if now == wish {
        None
    } else if auto.is_some_and(|a| a != now && !now.is_empty()) {
        Some(false)
    } else {
        Some(true)
    }
}

/// A box's width; in a narrow window some give way
fn width_of(f: &Field, narrow: bool) -> f32 {
    let less = NARROW.iter().find(|n| narrow && n.0 == f.label);
    less.map_or(f.width, |n| n.1) * SCALE
}

/// N3FJP's Comments box can hold several lines (a callbook's address): shown as one
fn one_line(v: &str) -> String {
    v.split(['\r', '\n']).map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(", ")
}

/// An EXCH column on a box that is no longer offered (Comments, which has its own row now) goes
/// to the first of the usual ones that is free
fn known_boxes(exch: &mut [String; EXCH_N]) -> bool {
    let mut changed = false;
    for k in 0..EXCH_N {
        if !EXCH_BOXES.iter().any(|(_, c)| *c == exch[k]) {
            let free = DEFAULT_EXCH_BOXES.iter().find(|b| !exch.iter().any(|e| e == *b));
            exch[k] = free.unwrap_or(&DEFAULT_EXCH_BOXES[k]).to_string();
            changed = true;
        }
    }
    changed
}

fn field_id(i: usize) -> egui::Id {
    egui::Id::new(("n3fjp_log_line", i))
}

impl LogLine {
    fn control<'a>(&self, i: usize, exch: &'a [String; EXCH_N]) -> &'a str {
        if (EXCH..EXCH + EXCH_N).contains(&i) {
            &exch[i - EXCH]
        } else {
            FIELDS[i].control
        }
    }

    /// What is in the CALL box (trimmed, upper case).
    pub fn call(&self) -> String {
        self.vals[CALL].trim().to_ascii_uppercase()
    }

    /// Forget what is shown and read every box from N3FJP again shortly.
    pub fn reset(&mut self) {
        self.vals = Default::default();
        self.seen = Default::default();
        self.edited = Default::default();
        self.tabbed_call.clear();
        self.pending_enter = None;
        self.resync_at = Some(Instant::now() + RESYNC_DELAY);
        self.auto_power = None;
        self.own_power = false;
    }

    /// Keep the POWER box at the radio's (or amplifier's) power, unless it was filled by hand
    fn fill_power(&mut self, n3: &N3fjpLink, power: Option<String>, focused: bool) {
        /// So that a value on its way somewhere else is not written
        const STEADY: Duration = Duration::from_millis(1000);
        let Some(p) = power else {
            self.power_wish = None;
            return;
        };
        if self.power_wish.as_ref().map_or(true, |w| w.0 != p) {
            self.power_wish = Some((p.clone(), Instant::now()));
        }
        // (after a clear N3FJP is asked for its boxes first)
        let steady = self.power_wish.as_ref().is_some_and(|w| w.1.elapsed() >= STEADY);
        let known = self.seen[POWER].is_some_and(|t| t.elapsed() >= Duration::from_millis(300));
        let echo = self.edited[POWER].is_some_and(|t| t.elapsed() < ECHO_HOLD);
        if focused || self.own_power || echo || !steady || !known || self.resync_at.is_some() {
            return;
        }
        match power_step(&p, self.vals[POWER].trim(), self.auto_power.as_deref()) {
            Some(true) => {
                n3.update_field(FIELDS[POWER].control, &p);
                self.seen[POWER] = n3.field(FIELDS[POWER].control).map(|(_, t)| t);
                self.vals[POWER] = p.clone();
                self.auto_power = Some(p);
            }
            Some(false) => self.own_power = true,
            None => self.auto_power = Some(p),
        }
    }

    fn resync(&mut self, n3: &N3fjpLink, exch: &[String; EXCH_N]) {
        let controls: Vec<&str> = (0..N).map(|i| self.control(i, exch)).collect();
        n3.request_fields(&controls);
    }

    fn enter(&mut self, n3: &N3fjpLink, ev: &mut LineEvents) {
        let call = self.vals[CALL].trim().to_string();
        if !call.is_empty() && call != self.tabbed_call {
            // Let N3FJP look the call up first, then log
            n3.call_tab();
            self.tabbed_call = call;
            self.pending_enter = Some(Instant::now() + LOOKUP_WAIT);
        } else if n3.enter_qso() {
            ev.logging = true;
        }
        self.focus_to = Some(CALL);
    }

    /// The LOG QSO button. The click took the cursor out of CALL, which has just sent the call
    /// to be looked up: that comes first, as for Enter.
    fn click_log(&mut self, n3: &N3fjpLink, ev: &mut LineEvents) {
        if self.pending_enter.is_some() || self.log_clicked.is_some_and(|t| t.elapsed() < LOG_AGAIN) {
            return;
        }
        self.log_clicked = Some(Instant::now());
        match self.tabbed_at.filter(|t| t.elapsed() < LOOKUP_WAIT) {
            Some(t) if self.vals[CALL].trim() == self.tabbed_call => {
                self.pending_enter = Some(t + LOOKUP_WAIT);
                self.focus_to = Some(CALL);
            }
            _ => self.enter(n3, ev),
        }
    }

    fn clear(&mut self, n3: &N3fjpLink, ev: &mut LineEvents) {
        n3.clear_qso();
        n3.clear_lookup();
        self.reset();
        self.focus_to = Some(CALL);
        ev.cleared = true;
    }

    /// One box to type in: writes to N3FJP, looks a call up, logs on Enter, clears on Esc
    #[allow(clippy::too_many_arguments)]
    fn edit_box(&mut self, ui: &mut egui::Ui, i: usize, width: f32, mono: f32, n3: &N3fjpLink, exch: &[String; EXCH_N], ev: &mut LineEvents) {
        let f = &FIELDS[i];
        let r = ui.add_enabled(
            n3.is_connected(),
            egui::TextEdit::singleline(&mut self.vals[i])
                .id(field_id(i))
                .desired_width(width)
                .lock_focus(true)
                .font(egui::FontId::monospace(mono)),
        );
        if r.changed() {
            if f.upper {
                self.vals[i] = self.vals[i].to_uppercase();
            }
            self.own_power |= i == POWER;
            if i == CALL {
                self.vals[i].retain(|c| c.is_ascii_alphanumeric() || c == '/');
            }
            let control = self.control(i, exch).to_string();
            n3.update_field(&control, &self.vals[i]);
            self.edited[i] = Some(Instant::now());
            self.seen[i] = n3.field(&control).map(|(_, t)| t);
        }
        if r.lost_focus() {
            let (enter, esc) = ui.input(|inp| {
                (inp.key_pressed(egui::Key::Enter), inp.key_pressed(egui::Key::Escape))
            });
            if esc {
                ev.took_key = true;
                self.clear(n3, ev);
            } else if enter {
                ev.took_key = true;
                self.enter(n3, ev);
            } else if i == CALL {
                // Left the Call box (Tab or a click): look the call up
                let call = self.vals[CALL].trim().to_string();
                if !call.is_empty() && call != self.tabbed_call {
                    n3.call_tab();
                    self.tabbed_call = call;
                    self.tabbed_at = Some(Instant::now());
                }
            }
        }
    }

    /// Draw the line (centred) and handle its keys. `exch` are the N3FJP boxes the three
    /// EXCH columns fill.
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        n3: &N3fjpLink,
        exch: &mut [String; EXCH_N],
        power: Option<String>,
        needed: Option<Status>,
        alert: u8,
    ) -> LineEvents {
        let mut ev = LineEvents { exch_changed: known_boxes(exch), ..Default::default() };
        let connected = n3.is_connected();
        if connected && !self.was_connected {
            self.reset();
            self.resync_at = Some(Instant::now());
        }
        self.was_connected = connected;
        if self.resync_at.is_some_and(|t| Instant::now() >= t) {
            self.resync_at = None;
            self.resync(n3, exch);
        }
        if self.pending_enter.is_some_and(|t| Instant::now() >= t) {
            self.pending_enter = None;
            if n3.enter_qso() {
                ev.logging = true;
            }
        }

        let focused: Option<usize> =
            (0..N).find(|&i| ui.memory(|m| m.has_focus(field_id(i))));

        // N3FJP's values, except in the box being typed in
        for i in 0..N {
            if focused == Some(i) || self.edited[i].is_some_and(|t| t.elapsed() < ECHO_HOLD) {
                continue;
            }
            if let Some((v, t)) = n3.field(self.control(i, exch)) {
                if self.seen[i].map_or(true, |s| t > s) {
                    self.seen[i] = Some(t);
                    if i == CALL && v != self.vals[CALL] {
                        // A call put in N3FJP (typed there, or a double-clicked spot) has
                        // had its lookup run already
                        self.tabbed_call = v.trim().to_string();
                    }
                    self.vals[i] = if i == COMMENTS { one_line(&v) } else { v };
                }
            }
        }

        if connected {
            self.fill_power(n3, power, focused == Some(POWER));
        }

        // Tab / Shift+Tab: next / previous box, wrapping around (the boxes lock Tab, so
        // egui does not move the focus itself)
        if let Some(f) = focused {
            let (tab, back) = ui.input(|i| {
                (
                    i.key_pressed(egui::Key::Tab),
                    i.modifiers.shift || i.modifiers.alt,
                )
            });
            if tab {
                let mut next = f;
                loop {
                    next = if back { (next + N - 1) % N } else { (next + 1) % N };
                    if FIELDS[next].editable || next == f {
                        break;
                    }
                }
                self.focus_to = Some(next);
            }
        }
        if let Some(i) = self.focus_to.take() {
            ui.memory_mut(|m| m.request_focus(field_id(i)));
        }

        // The labels have to be read at a glance: not the theme's weak gray
        let (label, edge) = if ui.visuals().dark_mode {
            (egui::Color32::from_rgb(214, 220, 230), egui::Color32::from_rgb(92, 100, 114))
        } else {
            (egui::Color32::from_rgb(32, 38, 48), egui::Color32::from_rgb(140, 149, 163))
        };
        let mono = egui::TextStyle::Monospace.resolve(ui.style()).size * SCALE;
        let small = egui::TextStyle::Small.resolve(ui.style()).size * SCALE;
        let body = egui::TextStyle::Body.resolve(ui.style()).size * SCALE;
        // Centred like the rows above it; wraps on a window too narrow for it
        let gap = 4.0 * SCALE;
        let line_w = |narrow: bool| {
            FIELDS[..COMMENTS].iter().map(|f| width_of(f, narrow) + gap).sum::<f32>()
                + LOG_W + gap + 8.0 + if narrow { NARROW_LOOKUP_W } else { LOOKUP_W }
        };
        let narrow = ui.available_width() < line_w(false);
        let lookup_w = if narrow { NARROW_LOOKUP_W } else { LOOKUP_W };
        let line_w = line_w(narrow);
        let pad = ((ui.available_width() - line_w) / 2.0).max(0.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            // An edge on the boxes and drop-downs, and arrows as dark or light as the labels
            let w = &mut ui.visuals_mut().widgets;
            w.inactive.bg_stroke = egui::Stroke::new(1.0_f32, edge);
            w.inactive.fg_stroke.color = label;
            ui.add_space(pad);
            for i in 0..COMMENTS {
                let f = &FIELDS[i];
                let width = width_of(f, narrow);
                ui.vertical(|ui| {
                    ui.set_width(width);
                    if (EXCH..EXCH + EXCH_N).contains(&i) {
                        let k = i - EXCH;
                        let current = EXCH_BOXES
                            .iter()
                            .find(|(_, c)| *c == exch[k].as_str())
                            .map(|(l, _)| *l)
                            .unwrap_or("EXCH");
                        egui::ComboBox::from_id_salt(("n3fjp_exch_box", k))
                            .width(width - 8.0)
                            .selected_text(egui::RichText::new(current).size(small).color(label))
                            .show_ui(ui, |ui| {
                                for (name, control) in EXCH_BOXES {
                                    if ui
                                        .selectable_label(exch[k].as_str() == control, name)
                                        .clicked()
                                        && exch[k].as_str() != control
                                    {
                                        exch[k] = control.to_string();
                                        self.vals[i].clear();
                                        self.seen[i] = None;
                                        n3.request_fields(&[control]);
                                        ev.exch_changed = true;
                                    }
                                }
                            })
                            .response
                            .on_hover_text("Which N3FJP box EXCH fills: depends on the contest");
                    } else if let Some((s, m)) = needed.filter(|_| f.label == "COUNTRY").and_then(|s| Some((s, needed::mark(alert, s)?))) {
                        // As N3FJP's own red "New" box
                        let (fill, ink) = crate::spots::mark_colors(m);
                        let word = if m == Mark::New { " COUNTRY: NEW " } else { " COUNTRY: NEED " };
                        ui.label(egui::RichText::new(word).size(small).strong().color(ink).background_color(fill))
                            .on_hover_text(s.text());
                    } else {
                        ui.label(egui::RichText::new(f.label).size(small).color(label));
                    }

                    if !f.editable {
                        let text = if self.vals[i].is_empty() {
                            n3.lookup()
                                .filter(|l| l.call == self.vals[CALL].trim())
                                .map(|l| l.country)
                                .unwrap_or_default()
                        } else {
                            self.vals[i].clone()
                        };
                        egui::Frame::none()
                            .inner_margin(egui::Margin::symmetric(2.0, 3.0))
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(egui::RichText::new(text).size(body).strong())
                                        .truncate(),
                                );
                            });
                        return;
                    }

                    self.edit_box(ui, i, width, mono, n3, exch, &mut ev);
                });
            }

            let call = self.vals[CALL].trim().to_string();
            let button = egui::Button::new(egui::RichText::new("LOG QSO").size(body).strong())
                .min_size(egui::vec2(LOG_W, 40.0))
                .stroke(egui::Stroke::new(1.0_f32, edge));
            let r = ui.add_enabled(connected && !call.is_empty() && self.pending_enter.is_none(), button);
            let r = r
                .on_hover_text("Logs the contact in N3FJP. (\"Enter logs\" need not be ticked)")
                .on_disabled_hover_text(if connected { "No call to log" } else { "Needs the N3FJP link (Setup)" });
            if r.clicked() {
                self.click_log(n3, &mut ev);
            }

            // N3FJP's lookup for the call: bearing, distance, continent
            ui.add_space(8.0);
            // (two lines, given their height beforehand so that they stand level with the boxes
            // and clear of the row below)
            let two = 2.0 * ui.fonts(|f| f.row_height(&egui::FontId::proportional(body)));
            ui.allocate_ui(egui::vec2(lookup_w, two), |ui| {
            ui.set_width(lookup_w);
            ui.spacing_mut().item_spacing.y = 0.0;
            if !call.is_empty() {
                let lookup = n3.lookup().filter(|l| l.call == call);
                let cont = lookup
                    .as_ref()
                    .map(|l| l.cont.clone())
                    .filter(|c| !c.is_empty())
                    .or_else(|| crate::dxcc::continent_of(&call).map(|c| c.code().to_string()));
                ui.vertical(|ui| {
                    let accent = if ui.visuals().dark_mode {
                        egui::Color32::from_rgb(110, 200, 255)
                    } else {
                        egui::Color32::from_rgb(0, 90, 160)
                    };
                    match &lookup {
                        Some(l) if !l.bearing.is_empty() => {
                            let lp = if l.long_path.is_empty() {
                                String::new()
                            } else {
                                format!("  LP {}°", l.long_path)
                            };
                            ui.label(
                                egui::RichText::new(format!("Bearing {}°{}", l.bearing, lp))
                                    .size(body)
                                    .color(crate::widgets::readable(accent))
                                    .strong(),
                            );
                        }
                        _ => {
                            ui.label(egui::RichText::new("Bearing --").size(small).color(label));
                        }
                    }
                    let mut parts = Vec::new();
                    if let Some(l) = lookup.as_ref().filter(|l| !l.distance.is_empty()) {
                        parts.push(format!("{} mi", l.distance));
                    }
                    if let Some(c) = cont {
                        parts.push(c);
                    }
                    if let Some(l) = lookup.as_ref().filter(|l| !l.cq_zone.is_empty()) {
                        parts.push(format!("CQ {}", l.cq_zone));
                    }
                    ui.label(egui::RichText::new(parts.join("  ·  ")).size(body).color(crate::widgets::readable(accent)));
                });
            }
            });
        });
        // Comments, a second row from CALL to the end of the line
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            ui.visuals_mut().widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, edge);
            let left = ui.cursor().left();
            ui.add_space(pad);
            ui.label(egui::RichText::new(FIELDS[COMMENTS].label).size(small).color(label));
            let used = ui.cursor().left() - left - pad;
            let width = (line_w.min(ui.available_width() + used) - used - 8.0).max(100.0);
            self.edit_box(ui, COMMENTS, width, mono, n3, exch, &mut ev);
        });
        ev
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn comments() {
        use super::*;
        assert_eq!((FIELDS[POWER].label, FIELDS[COMMENTS].label), ("POWER", "COMMENTS"));
        assert_eq!(one_line("123 Main St\r\nTown, IN \r\n"), "123 Main St, Town, IN");
        assert_eq!(one_line("new K3, 100 W "), "new K3, 100 W");
        // A column that was on Comments
        let mut e = ["TXTENTRYSERIALNOR", "TXTENTRYCOMMENTS", "TXTENTRYCHECK"].map(String::from);
        assert!(known_boxes(&mut e));
        assert_eq!(e, ["TXTENTRYSERIALNOR", "TXTENTRYSECTION", "TXTENTRYCHECK"]);
        assert!(!known_boxes(&mut e));
    }

    #[test]
    fn power_is_filled_in_unless_by_hand() {
        // Empty, or what N3FJP had there before this contact: ours goes in
        assert_eq!(super::power_step("50", "", None), Some(true));
        assert_eq!(super::power_step("50", "80", None), Some(true));
        assert_eq!(super::power_step("50", "50", None), None);
        // The radio's power changed
        assert_eq!(super::power_step("490", "50", Some("50")), Some(true));
        // Changed in N3FJP's own window, or emptied there
        assert_eq!(super::power_step("50", "KW", Some("50")), Some(false));
        assert_eq!(super::power_step("50", "", Some("50")), Some(true));
    }
}
