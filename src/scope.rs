//! The Audio deck: what the radio sends to the PC's sound input, close up. On the left the
//! passband's spectrum with a waterfall, on the right the sound itself over the last seconds:
//! the keying in CW, the modulation in SSB, AM, FM and data. Receive only (Larry: transmitted
//! audio "is usually a mess because of the dynamic range"); while transmitting it holds.
//!
//! The sound is what is heard: after the radio's filter, noise reduction and AGC.

use crate::audio;
use crate::comms::RigState;
use eframe::egui;
use rustfft::{num_complex::Complex, Fft, FftPlanner};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Sound is left out this long after transmitting (sidetone, the receiver coming back)
const AFTER_TX: Duration = Duration::from_millis(250);
/// Enough for 5 kHz of audio
const RATE: u32 = 12_000;
const TOP_HZ: f32 = 5_000.0;
const FFT: usize = 4096;
/// Spectra (waterfall rows) a second
const ROWS_PER_S: usize = 40;
/// The times the wheel goes through, seconds; the last is what is kept
pub const SECONDS: [f32; 7] = [0.1, 0.5, 1.0, 3.0, 5.0, 10.0, 20.0];
const KEEP_S: usize = 20;
const IMAGE_W: usize = 360;

/// What to show, from the radio's state
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct View {
    pub cw: bool,
    /// The spectrum's ends, audio Hz
    pub lo: f32,
    pub hi: f32,
    /// The radio's filter, when it is known
    pub filter: Option<(f32, f32)>,
    /// CW: where a zero-beat signal is heard
    pub pitch: Option<f32>,
}

impl View {
    /// `mode` is the K3's code (3 and 7: CW), `center` and `width` its filter's, audio Hz
    pub fn new(mode: Option<u8>, center: Option<u32>, width: Option<u32>, pitch: Option<u32>) -> Self {
        let cw = matches!(mode, Some(3) | Some(7));
        let filter = center.zip(width).filter(|f| f.1 > 0).map(|(c, w)| {
            let (c, w) = (c as f32, w as f32);
            ((c - w / 2.0).max(0.0), c + w / 2.0)
        });
        if cw {
            let pitch = pitch.unwrap_or(600) as f32;
            // The filter with some room beside it, and always the pitch
            let (a, b) = filter.unwrap_or((pitch - 200.0, pitch + 200.0));
            let room = ((b - a) * 0.15).max(50.0);
            let (mut lo, mut hi) = (a.min(pitch) - room, b.max(pitch) + room);
            if hi - lo < 400.0 {
                let mid = (lo + hi) / 2.0;
                (lo, hi) = (mid - 200.0, mid + 200.0);
            }
            let lo = lo.max(0.0);
            View { cw, lo, hi: hi.clamp(lo + 100.0, TOP_HZ), filter, pitch: Some(pitch) }
        } else {
            let hi = filter.map_or(3_000.0, |f| (f.1 + 200.0).max(3_000.0));
            View { cw, lo: 0.0, hi: hi.min(TOP_HZ), filter, pitch: None }
        }
    }
}

struct Inner {
    view: View,
    dec: audio::Decimator,
    rate: u32,
    fft: Arc<dyn Fft<f32>>,
    /// The sound of the last KEEP_S seconds, and how many samples there ever were
    wave: VecDeque<f32>,
    total: u64,
    to_row: usize,
    /// Spectra, dB per bin up to TOP_HZ, the newest first
    rows: VecDeque<Vec<f32>>,
    /// The newest ones averaged, for the line
    line: Vec<f32>,
    /// The spectrum's scale: the noise in the band, and its strongest signal
    floor: f32,
    peak: f32,
    /// The sound's scale: its loudest, forgotten slowly
    full: f32,
    clipped: Option<Instant>,
    sent: Option<Instant>,
    status: (String, bool),
    texture: Option<egui::TextureHandle>,
}

impl Default for Inner {
    fn default() -> Self {
        Inner {
            view: View::new(None, None, None, None),
            dec: Default::default(),
            rate: RATE,
            fft: FftPlanner::new().plan_fft_forward(FFT),
            wave: VecDeque::new(),
            total: 0,
            to_row: 0,
            rows: VecDeque::new(),
            line: Vec::new(),
            floor: -90.0,
            peak: -60.0,
            full: 0.001,
            clipped: None,
            sent: None,
            status: Default::default(),
            texture: None,
        }
    }
}

impl Inner {
    fn bin_hz(&self) -> f32 {
        self.rate as f32 / FFT as f32
    }

    fn clear(&mut self) {
        self.wave.clear();
        self.rows.clear();
        self.line.clear();
        (self.to_row, self.full) = (0, 0.001);
    }

    /// Returns whether there is something new to draw
    fn push(&mut self, sound: &[f32], rate: u32) -> bool {
        if sound.iter().any(|v| v.abs() >= 0.99) {
            self.clipped = Some(Instant::now());
        }
        let mut low = Vec::new();
        let rate = self.dec.run(sound, rate, RATE, &mut low);
        if rate != self.rate {
            self.rate = rate.max(1000);
            self.clear();
        }
        let mut new = false;
        for x in low {
            self.wave.push_back(x);
            self.total += 1;
            self.to_row += 1;
            self.full = self.full.max(x.abs());
            if self.to_row >= self.rate as usize / ROWS_PER_S {
                self.to_row = 0;
                self.row();
                new = true;
            }
        }
        let keep = self.rate as usize * KEEP_S;
        let over = self.wave.len().saturating_sub(keep + 1000);
        self.wave.drain(..over);
        new
    }

    /// One more spectrum, of the newest sound
    fn row(&mut self) {
        // Short for CW, so that dots stay apart; longer for finer lines otherwise
        let secs = if self.view.cw { 0.06 } else { 0.1 };
        let n = ((self.rate as f32 * secs) as usize).min(FFT);
        if self.wave.len() < n {
            return;
        }
        let mut b = vec![Complex::new(0.0f32, 0.0); FFT];
        for (i, (c, x)) in b.iter_mut().zip(self.wave.range(self.wave.len() - n..)).enumerate() {
            let w = 0.5 - 0.5 * (std::f32::consts::TAU * (i as f32 + 0.5) / n as f32).cos();
            c.re = x * w * 4.0 / n as f32; // (a full sine is 0 dB)
        }
        self.fft.process(&mut b);
        let bins = ((TOP_HZ / self.bin_hz()) as usize).min(FFT / 2);
        let row: Vec<f32> = b[..bins].iter().map(|c| 10.0 * (c.norm_sqr() + 1e-12).log10()).collect();
        if self.line.len() != row.len() {
            self.line = row.clone();
        }
        for (l, r) in self.line.iter_mut().zip(&row) {
            *l += (r - *l) * 0.25;
        }
        let (a, z) = ((self.view.lo / self.bin_hz()) as usize, (self.view.hi / self.bin_hz()) as usize);
        let mut band = row[a.min(bins - 1)..z.clamp(a.min(bins - 1) + 1, bins)].to_vec();
        band.sort_by(f32::total_cmp);
        let (quiet, loud) = (band[band.len() / 4], band[band.len() - 1]);
        let first = self.rows.is_empty();
        self.floor += (quiet - self.floor) * if first { 1.0 } else { 0.04 };
        self.peak = if first || loud > self.peak { loud } else { self.peak - 3.0 / ROWS_PER_S as f32 };
        self.full = (self.full * (-1.0 / (8.0 * ROWS_PER_S as f32)).exp()).max(0.001);
        self.rows.push_front(row);
        self.rows.truncate(KEEP_S * ROWS_PER_S);
    }

    /// dB at the bottom and the top of the spectrum
    fn scale(&self) -> (f32, f32) {
        let top = self.peak.max(self.floor + 30.0) + 3.0;
        (self.floor.max(top - 60.0) - 3.0, top)
    }

    /// The loudest and quietest of each of `columns` equal parts of the last `secs`, oldest
    /// first. The parts keep their samples while they move, so the picture does not shimmer.
    fn trace(&self, secs: f32, columns: usize) -> Vec<Option<(f32, f32)>> {
        let step = (secs as f64 * self.rate as f64 / columns as f64).max(1.0);
        let last = (self.total as f64 / step).floor() as i64;
        let start = self.total as i64 - self.wave.len() as i64;
        (0..columns as i64)
            .map(|c| {
                let k = last - columns as i64 + c;
                let (a, b) = ((k as f64 * step) as i64 - start, ((k + 1) as f64 * step) as i64 - start);
                if a < 0 || b <= a {
                    return None;
                }
                let part = self.wave.range(a as usize..(b as usize).min(self.wave.len()));
                Some(part.fold((f32::MAX, f32::MIN), |m, &x| (m.0.min(x), m.1.max(x))))
            })
            .collect()
    }
}

/// Where the sound goes: from this PC's input, or at a remote from the network
#[derive(Clone, Default)]
pub struct Sink(Arc<Mutex<Inner>>);

impl Sink {
    pub fn push(&self, sound: &[f32], rate: u32, is_tx: bool) -> bool {
        let mut s = self.0.lock().unwrap();
        if is_tx {
            s.sent = Some(Instant::now());
        }
        if s.sent.is_some_and(|t| t.elapsed() < AFTER_TX) {
            return false;
        }
        s.push(sound, rate)
    }
}

#[derive(Default)]
pub struct Scope {
    pub sink: Sink,
    /// The input it reads ("" when stopped)
    device: String,
    running: Arc<AtomicBool>,
}

impl Scope {
    /// Read this input; None stops. Nothing happens when it already does.
    pub fn set(&mut self, device: Option<&str>, rig: &Arc<Mutex<RigState>>, ctx: &egui::Context) {
        let want = device.unwrap_or("");
        if want == self.device {
            return;
        }
        self.running.store(false, Ordering::SeqCst);
        self.device = want.to_string();
        // (a reader that is on its way out may still have a block to hand over)
        self.sink = Sink::default();
        if want.is_empty() {
            return;
        }
        self.running = Arc::new(AtomicBool::new(true));
        let (running, sink) = (Arc::clone(&self.running), self.sink.clone());
        let (device, rig, ctx) = (self.device.clone(), Arc::clone(rig), ctx.clone());
        thread::spawn(move || {
            audio::read_input(
                &device,
                &running,
                |text, ok| {
                    sink.0.lock().unwrap().status = (text, ok);
                    ctx.request_repaint();
                },
                |sound, rate| {
                    let is_tx = rig.lock().unwrap().is_tx;
                    if sink.push(sound, rate, is_tx) {
                        ctx.request_repaint();
                    }
                },
            )
        });
    }

    /// Draw it in `rect`. `missing`: why there is no sound to show, if that is known.
    pub fn draw(&self, ui: &egui::Ui, rect: egui::Rect, view: View, secs: f32, is_tx: bool, missing: Option<&str>) {
        let mut s = self.sink.0.lock().unwrap();
        s.view = view;
        let p = ui.painter().with_clip_rect(rect);
        let grid = egui::Color32::from_gray(48);
        let text = egui::Color32::from_gray(190);
        let amber = egui::Color32::from_rgb(230, 170, 40);
        let font = egui::FontId::proportional(12.0);
        // (dark in both themes, as the panadapter is)
        p.rect_filled(rect, 6.0, egui::Color32::from_rgb(14, 16, 20));
        let inner = rect.shrink(8.0);
        let head = 18.0;
        // Half each, parted in the middle of the window
        let middle = ui.ctx().screen_rect().center().x.clamp(inner.left() + 60.0, inner.right() - 60.0);
        let left = egui::Rect::from_min_max(inner.min + egui::vec2(0.0, head), egui::pos2(middle - 7.0, inner.bottom()));
        let right = egui::Rect::from_min_max(egui::pos2(middle + 7.0, left.top()), inner.max);
        let label = |x: f32, align: egui::Align2, t: String, c: egui::Color32| {
            p.text(egui::pos2(x, inner.top()), align, t, font.clone(), c);
        };
        label(left.left(), egui::Align2::LEFT_TOP, "Passband".into(), text);
        let title = if view.cw { "Keying" } else { "Modulation" };
        label(right.left(), egui::Align2::LEFT_TOP, title.into(), text);
        let span = if secs < 1.0 { format!("last {:.0} ms", secs * 1000.0) } else { format!("last {:.0} s", secs) };
        label(right.right(), egui::Align2::RIGHT_TOP, span, text);

        let note = match missing {
            Some(m) => Some(m.to_string()),
            None if !s.status.1 && !s.status.0.is_empty() => Some(s.status.0.clone()),
            None if s.rows.is_empty() => Some("Waiting for the radio's sound...".into()),
            None if is_tx => Some("Transmitting: held".into()),
            None if s.clipped.is_some_and(|t| t.elapsed().as_secs() < 2) => {
                Some("Too loud for the sound input: turn its level down".into())
            }
            None => None,
        };
        if let Some(n) = note {
            label(right.center().x, egui::Align2::CENTER_TOP, n, amber);
        }

        // ---- the spectrum over its waterfall, with the frequencies between
        let ticks_h = 14.0;
        let split = left.top() + (left.height() - ticks_h) * 0.45;
        let upper = egui::Rect::from_min_max(left.min, egui::pos2(left.right(), split));
        let lower = egui::Rect::from_min_max(egui::pos2(left.left(), split + ticks_h), left.max);
        let x_of = |hz: f32| left.left() + (hz - view.lo) / (view.hi - view.lo) * left.width();
        if let Some((a, b)) = view.filter {
            let bar = egui::Rect::from_x_y_ranges(x_of(a).max(left.left())..=x_of(b).min(left.right()), upper.y_range());
            p.rect_filled(bar, 0.0, egui::Color32::from_rgb(26, 34, 46));
        }
        let width = view.hi - view.lo;
        let every = [100.0, 200.0, 500.0, 1000.0].into_iter().find(|e| width / e <= 8.0).unwrap_or(1000.0);
        let mut hz = (view.lo / every).ceil() * every;
        while hz <= view.hi {
            let x = x_of(hz);
            p.vline(x, upper.y_range(), egui::Stroke::new(1.0_f32, grid));
            let align = if x < left.left() + 14.0 {
                egui::Align2::LEFT_TOP
            } else if x > left.right() - 14.0 {
                egui::Align2::RIGHT_TOP
            } else {
                egui::Align2::CENTER_TOP
            };
            p.text(egui::pos2(x, split + 1.0), align, format!("{:.0}", hz), egui::FontId::proportional(11.0), text);
            hz += every;
        }
        let (floor, top) = s.scale();
        let bin = s.bin_hz();
        if !s.line.is_empty() {
            let n = (upper.width() as usize).max(2);
            let points = (0..n)
                .map(|i| {
                    let f = i as f32 / (n - 1) as f32;
                    let at = (view.lo + f * width) / bin;
                    let k = (at as usize).min(s.line.len() - 1);
                    let db = s.line[k] + (s.line[(k + 1).min(s.line.len() - 1)] - s.line[k]) * at.fract();
                    let h = ((db - floor) / (top - floor)).clamp(0.0, 1.0);
                    egui::pos2(upper.left() + f * upper.width(), upper.bottom() - h * upper.height())
                })
                .collect();
            p.add(egui::Shape::line(points, egui::Stroke::new(1.4_f32, egui::Color32::from_rgb(92, 200, 240))));
        }
        // The waterfall reaches back as far as the sound beside it (a second at least)
        let rows = ((secs.max(1.0) * ROWS_PER_S as f32) as usize).max(1);
        let mut image = egui::ColorImage::new([IMAGE_W, rows], egui::Color32::BLACK);
        for (row, px) in s.rows.iter().zip(image.pixels.chunks_exact_mut(IMAGE_W)) {
            for (i, c) in px.iter_mut().enumerate() {
                // (the strongest of the bins under it)
                let at = |i: usize| ((view.lo + i as f32 / IMAGE_W as f32 * width) / bin) as usize;
                let (a, b) = (at(i).min(row.len() - 1), at(i + 1).min(row.len()));
                let db = row[a..b.max(a + 1)].iter().fold(f32::MIN, |m, &v| m.max(v));
                *c = crate::iq::heat((db - floor - 4.0) / (top - floor));
            }
        }
        match &mut s.texture {
            Some(t) => t.set(image, egui::TextureOptions::LINEAR),
            t => *t = Some(ui.ctx().load_texture("audio_waterfall", image, egui::TextureOptions::LINEAR)),
        }
        if let Some(t) = &s.texture {
            let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
            p.image(t.id(), lower, uv, egui::Color32::WHITE);
        }
        if let Some(f) = view.pitch {
            let line = egui::Stroke::new(1.0_f32, amber);
            p.extend(egui::Shape::dashed_line(&[egui::pos2(x_of(f), left.top()), egui::pos2(x_of(f), left.bottom())], line, 3.0, 4.0));
        }

        // ---- the sound
        let mid = right.center().y;
        let parts = if secs < 1.0 { 5 } else { if secs > 10.0 { secs as usize / 2 } else { (secs as usize).max(2) } };
        for i in 0..=parts {
            let x = right.left() + right.width() * i as f32 / parts as f32;
            p.vline(x, right.y_range(), egui::Stroke::new(1.0_f32, grid));
        }
        p.hline(right.x_range(), mid, egui::Stroke::new(1.0_f32, grid));
        let green = egui::Color32::from_rgb(70, 200, 122);
        let half = right.height() / 2.0 - 1.0;
        let y_of = |v: f32| mid - (v / (s.full * 1.05)).clamp(-1.0, 1.0) * half;
        let columns = (right.width() as usize).max(2);
        let mut last: Option<egui::Pos2> = None;
        for (i, c) in s.trace(secs, columns).into_iter().enumerate() {
            let x = right.left() + i as f32 + 0.5;
            let Some((lo, hi)) = c else {
                last = None;
                continue;
            };
            // Joined to the one before, so that a wave drawn wide has no gaps
            let (mut a, mut b) = (y_of(hi), y_of(lo));
            if let Some(l) = last {
                (a, b) = (a.min(l.y), b.max(l.x));
            }
            last = Some(egui::pos2(y_of(hi), y_of(lo)));
            p.vline(x, a..=b.max(a + 1.0), egui::Stroke::new(1.2_f32, green));
        }
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(hz: f32, secs: f32, rate: u32, on: impl Fn(f32) -> f32) -> Vec<f32> {
        (0..(secs * rate as f32) as usize)
            .map(|i| i as f32 / rate as f32)
            .map(|t| on(t) * (std::f32::consts::TAU * hz * t).sin())
            .collect()
    }

    #[test]
    fn views_fit_the_filter() {
        // CW: 400 Hz about the pitch, with room
        let v = View::new(Some(3), Some(600), Some(400), Some(600));
        assert!(v.cw && v.pitch == Some(600.0) && v.filter == Some((400.0, 800.0)));
        assert_eq!((v.lo, v.hi), (340.0, 860.0));
        // A very narrow one is not blown up without end, and a shifted one keeps the pitch
        let v = View::new(Some(7), Some(600), Some(50), Some(600));
        assert_eq!((v.lo, v.hi), (400.0, 800.0));
        let v = View::new(Some(3), Some(1000), Some(200), Some(500));
        assert!(v.lo < 500.0 && v.hi > 1100.0);
        // Voice: 0 to 3 kHz, further for a wide filter, and without any answer from the radio
        assert_eq!(View::new(Some(2), Some(1500), Some(2700), None).hi, 3_050.0);
        assert_eq!(View::new(Some(5), Some(2500), Some(6000), None).hi, TOP_HZ);
        let v = View::new(None, None, None, None);
        assert!(!v.cw && v.filter.is_none() && (v.lo, v.hi) == (0.0, 3_000.0));
    }

    #[test]
    fn spectrum_and_level_are_right() {
        for rate in [48_000, 44_100, 16_000, 8_000, 96_000] {
            let mut s = Inner { view: View::new(Some(2), None, None, None), ..Default::default() };
            for b in tone(1_000.0, 2.0, rate, |_| 0.1).chunks(480) {
                s.push(b, rate);
            }
            let row = &s.rows[0];
            let k = (0..row.len()).max_by(|&a, &b| row[a].total_cmp(&row[b])).unwrap();
            assert!((k as f32 * s.bin_hz() - 1_000.0).abs() < 6.0, "{} at {}", k as f32 * s.bin_hz(), rate);
            assert!((row[k] + 20.0).abs() < 0.5, "{} dB at {}", row[k], rate);
            assert!((s.rows.len() as i64 - 78).abs() <= 3, "{} rows at {}", s.rows.len(), rate);
            assert!((s.full - 0.1).abs() < 0.01);
        }
    }

    /// Dots 48 ms long (25 WPM) are apart in the trace and in the waterfall
    #[test]
    fn keying_shows() {
        let mut s = Inner { view: View::new(Some(3), Some(600), Some(400), Some(600)), ..Default::default() };
        for b in tone(600.0, 3.0, 48_000, |t| if (t / 0.048) as u32 % 2 == 0 { 0.3 } else { 0.0 }).chunks(441) {
            s.push(b, 48_000);
        }
        let t: Vec<f32> = s.trace(0.96, 200).into_iter().map(|c| c.map_or(0.0, |c| c.1)).collect();
        let edges = t.windows(2).filter(|w| (w[0] > 0.15) != (w[1] > 0.15)).count();
        assert!((18..=21).contains(&edges), "{} edges", edges);
        let k = (600.0 / s.bin_hz()).round() as usize;
        let lit = s.rows.iter().take(38).filter(|r| r[k] > -16.0).count();
        assert!((10..=28).contains(&lit), "{} of 38 rows", lit);
        // It keeps no more than it shows
        for _ in 0..KEEP_S + 2 {
            s.push(&vec![0.0; 48_000], 48_000);
        }
        assert!(s.rows.len() == KEEP_S * ROWS_PER_S && s.wave.len() <= 12_000 * KEEP_S + 1000);
        // The scale has come down, but not to nothing
        assert!(s.full < 0.1 && s.full >= 0.001 && s.trace(20.0, 700).iter().all(|c| c.is_some()));
    }

    #[test]
    fn transmitting_holds() {
        let s = Sink::default();
        let sound = vec![0.1; 4_800];
        assert!(s.push(&sound, 48_000, false));
        let n = s.0.lock().unwrap().total;
        assert!(!s.push(&sound, 48_000, true) && !s.push(&sound, 48_000, false));
        assert_eq!(s.0.lock().unwrap().total, n);
        thread::sleep(AFTER_TX + Duration::from_millis(20));
        assert!(s.push(&sound, 48_000, false));
    }
}
