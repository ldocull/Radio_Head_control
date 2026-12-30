//! Yaesu radios (FT-710, FT-891) behind the app's K3 CAT.
//!
//! The rest of the app speaks K3 commands. For a Yaesu radio this link sits at the COM port
//! and translates both ways: "FA00014074000;" goes out as "FA014074000;", and the radio's
//! answers come back as the K3's would. The K3 / KX3 never pass through here.
//!
//! Commands with no Yaesu counterpart are dropped. A command starting with '~' goes to the
//! radio as it is, without the '~' (for example "~SS0550000;", the scope span).

use std::{
    collections::VecDeque,
    io::{Error, ErrorKind, Read, Result, Write},
    time::{Duration, Instant},
};

/// Which Yaesu: they share the commands, but not all of their details
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Model {
    Ft710,
    /// No VS (which VFO) and no second mode: VFO A is always the one in use, and VFO B's
    /// mode comes with the OI answer. Below 1.9 kHz (SSB) or 500 Hz (CW) the widths belong
    /// to the NAR setting.
    Ft891,
}

/// The receiver's front end: the preamp (PA: 0 IPO, 1 AMP1, 2 AMP2) and the attenuator
/// (RA: 0 off, then its steps). The radio keeps the two apart, and each has its button.
#[derive(Default)]
struct FrontEnd {
    pre: Option<u8>,
    att: Option<u8>,
    /// Clicks on each button that still have to be carried out, and since when
    pre_clicks: u8,
    att_clicks: u8,
    since: Option<Instant>,
}


/// Keyed by CAT for a program: seen through until the radio says that CAT holds it. An
/// interface that keys by sound (SignaLink) lets go in every dip of the sound, so it must not
/// be the only one holding the radio.
struct Key {
    /// When to look (again)
    next: Instant,
    /// TX1 sent again so far
    again: u8,
    /// The radio's last answer: '1' by CAT, '2' by its own jacks only, '0' not transmitting
    said: Option<char>,
    /// It has been '1'
    taken: bool,
    /// Held by its own jack at the last look
    jack: bool,
    since: Instant,
}

/// TX0 sent: seen through until the radio says that CAT no longer holds it. A key-up it
/// missed would leave it transmitting.
struct LetGo {
    next: Instant,
    again: u32,
    said: Option<char>,
    since: Instant,
}

/// How often TX1 is sent again in one transmission, and how long after the last one
const KEY_AGAIN: u8 = 50;
/// How often to look while the radio's own jack holds it
const KEY_WATCH: Duration = Duration::from_millis(25);
const KEY_LOOK: Duration = Duration::from_millis(120);

/// After A/B or A>B the radio needs a moment, longer when it changes bands, and until then it
/// still answers with the old frequencies. So the app is told the outcome at once, and the
/// radio's answers count again once they agree with it (or have had time enough).
struct VfoChange {
    since: Instant,
    asked: Option<Instant>,
    fa: Option<i64>,
    fb: Option<i64>,
    /// The FT-710's main side (see `vs`), as answered since, and before the change
    vs: Option<bool>,
    vs_was: bool,
    /// By the A/B button here
    button: bool,
}

const VFO_FIRST_ASK: Duration = Duration::from_millis(120);
const VFO_ASK_AGAIN: Duration = Duration::from_millis(150);
const VFO_SETTLED: Duration = Duration::from_millis(1000);

/// What the preamp button says
pub fn preamp_name(model: Model, pre: u8) -> &'static str {
    match (model, pre) {
        (_, 0) => "IPO",
        (Model::Ft891, _) => "AMP",
        (Model::Ft710, 1) => "AMP1",
        (Model::Ft710, _) => "AMP2",
    }
}

/// What the attenuator button says
pub fn attenuator_name(model: Model, att: u8) -> &'static str {
    match (model, att) {
        (_, 0) => "ATT OFF",
        (Model::Ft891, _) | (Model::Ft710, 2) => "ATT12",
        (Model::Ft710, 1) => "ATT6",
        (Model::Ft710, _) => "ATT18",
    }
}

/// The FT-710's filter widths (Hz) by SH number (0 = the mode's default). Its SSB chart has
/// 2250 and 2450 where other Yaesus have 2200 and 2300; 13 = 2400 was checked on the radio.
const SSB_WIDTHS: [u32; 24] = [
    0, 300, 400, 600, 850, 1100, 1200, 1500, 1650, 1800, 1950, 2100, 2250, 2400, 2450, 2500, 2600,
    2700, 2800, 2900, 3000, 3200, 3500, 4000,
];
const CW_WIDTHS: [u32; 22] = [
    0, 50, 100, 150, 200, 250, 300, 350, 400, 450, 500, 600, 800, 1200, 1400, 1700, 2000, 2400,
    3000, 3200, 3500, 4000,
];
/// The FT-891's: numbers 1-9 are its narrow ones
const SSB_WIDTHS_891: [u32; 22] = [
    0, 200, 400, 600, 850, 1100, 1350, 1500, 1650, 1800, 1950, 2100, 2200, 2300, 2400, 2500, 2600,
    2700, 2800, 2900, 3000, 3200,
];
const CW_WIDTHS_891: [u32; 18] = [
    0, 50, 100, 150, 200, 250, 300, 350, 400, 450, 500, 800, 1200, 1400, 1700, 2000, 2400, 3000,
];
/// Meter readings (0-255) against what they mean, from Hamlib's FT-710 calibration.
const S_CAL: [(f32, f32); 16] = [
    // S units to 9, then 9 + (dB over S9) / 5, as the K3's bars count
    (0.0, 0.0), (12.0, 1.0), (27.0, 2.0), (40.0, 3.0), (55.0, 4.0), (65.0, 5.0), (80.0, 6.0),
    (95.0, 7.0), (112.0, 8.0), (130.0, 9.0), (150.0, 11.0), (172.0, 13.0), (190.0, 15.0),
    (220.0, 17.0), (240.0, 19.0), (255.0, 21.0),
];
const PO_CAL: [(f32, f32); 6] =
    [(0.0, 0.0), (27.0, 5.0), (94.0, 25.0), (147.0, 50.0), (176.0, 75.0), (205.0, 100.0)];
const PO_CAL_891: [(f32, f32); 6] =
    [(0.0, 0.0), (10.0, 0.8), (50.0, 8.0), (100.0, 26.0), (150.0, 54.0), (205.0, 100.0)];
const SWR_CAL: [(f32, f32); 8] = [
    (0.0, 1.0), (26.0, 1.2), (52.0, 1.5), (89.0, 2.0), (126.0, 3.0), (173.0, 4.0), (236.0, 5.0),
    (255.0, 25.0),
];

fn interpolate(cal: &[(f32, f32)], x: f32) -> f32 {
    for w in cal.windows(2) {
        let ((x0, y0), (x1, y1)) = (w[0], w[1]);
        if x <= x1 {
            return y0 + (y1 - y0) * (x - x0).max(0.0) / (x1 - x0);
        }
    }
    cal.last().map_or(0.0, |c| c.1)
}

/// Yaesu mode letter -> K3 mode number
fn k3_mode(c: char) -> Option<u8> {
    Some(match c {
        '1' => 1,                   // LSB
        '2' => 2,                   // USB
        '3' => 3,                   // CW-U
        '4' | 'B' | 'A' | 'F' => 4, // FM, FM-N, DATA-FM(-N)
        '5' | 'D' => 5,             // AM, AM-N
        '7' => 7,                   // CW-L
        'C' | '9' | 'E' => 6,       // DATA-U, RTTY-U, PSK
        '8' | '6' => 9,             // DATA-L, RTTY-L
        _ => return None,
    })
}

/// K3 mode number -> Yaesu mode letter
fn yaesu_mode(m: &str) -> Option<char> {
    Some(match m {
        "1" => '1',
        "2" => '2',
        "3" => '3',
        "4" => '4',
        "5" => '5',
        "6" => 'C',
        "7" => '7',
        "9" => '8',
        _ => return None,
    })
}

/// Carrier power for TUNE, watts (less if the radio is already set lower)
const TUNE_WATTS: u32 = 10;

/// TUNE: there is no such button on a Yaesu, so a carrier is made by hand. The mode and
/// power are read, CW and 10 W are set, and only when the radio says it has them is it
/// keyed. If no power shows (in CW, some radios wait for the key itself) it goes on in RTTY,
/// which sends a steady carrier. Afterwards the mode and power are put back, and checked.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Tune {
    Off,
    /// Reading the mode and power to go back to
    Ask { until: Instant },
    /// Setting the tune mode and power, until the radio confirms both
    Set { next: Instant, tries: u32 },
    /// Keyed
    On { since: Instant, checked: bool },
    /// Unkeyed, with TUNE's mode and power kept for the next time (the analyzer)
    Held,
    /// Unkeyed, putting the mode and power back until the radio confirms both
    Restore { next: Instant, tries: u32 },
}

/// The keyer memory CW text goes through (the last of the radio's five)
const CW_MEMORY: char = '5';
/// Characters one keyer memory holds
const CW_MEMORY_CHARS: usize = 50;
/// Text arrives in pieces: play it once this long has passed without more
const CW_GATHER: Duration = Duration::from_millis(350);
/// After this long with no CW, the radio's own message and break-in setting go back
const CW_IDLE: Duration = Duration::from_secs(20);

/// CW text, in place of the K3's KY: it is written to a keyer memory and played, one
/// memoryful after another. (Never with TX1, which in CW sends a carrier.)
#[derive(Clone, Copy, PartialEq, Debug)]
enum Cw {
    Idle,
    /// Asked whether break-in is on and what the memory holds
    Ask { until: Instant },
    /// Text written; it is played once the memory reads back as `loading`
    Load { next: Instant, tries: u32 },
    /// Playing; it should be over at `until`
    Play { until: Instant, asked: Instant },
}

/// Length of `text` in Morse, in dots, with the gap after it
fn morse_dots(text: &str) -> u32 {
    text.chars()
        .map(|c| {
            let code = match c {
                ' ' => return 4, // after a letter's 3, makes 7
                'A' => ".-", 'B' => "-...", 'C' => "-.-.", 'D' => "-..", 'E' => ".", 'F' => "..-.",
                'G' => "--.", 'H' => "....", 'I' => "..", 'J' => ".---", 'K' => "-.-", 'L' => ".-..",
                'M' => "--", 'N' => "-.", 'O' => "---", 'P' => ".--.", 'Q' => "--.-", 'R' => ".-.",
                'S' => "...", 'T' => "-", 'U' => "..-", 'V' => "...-", 'W' => ".--", 'X' => "-..-",
                'Y' => "-.--", 'Z' => "--..", '0' => "-----", '1' => ".----", '2' => "..---",
                '3' => "...--", '4' => "....-", '5' => ".....", '6' => "-....", '7' => "--...",
                '8' => "---..", '9' => "----.",
                _ => "-.-.-.",
            };
            code.chars().map(|e| if e == '-' { 4 } else { 2 }).sum::<u32>() + 2
        })
        .sum()
}

/// The K3's text as the radio can send it. `=` (BT), `+` (AR) and `(` (KN) are the same
/// Morse; the K3's other prosign characters are spelled out.
fn yaesu_text(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        match c {
            'A'..='Z' | '0'..='9' | ' ' | '.' | ',' | '?' | '/' | '-' | '=' | '+' | '(' | ')' | '\'' | '"' | ':' => {
                out.push(c)
            }
            '*' => out.push_str("SK"),
            '%' => out.push_str("AS"),
            '!' => out.push_str("VE"),
            _ => {}
        }
    }
    out
}

pub struct YaesuLink<P> {
    port: P,
    model: Model,
    /// FT-891: the NAR setting, and whether SH takes its on / off digit (Yaesu's older
    /// FT-891 CAT book has none; the radio's first answer shows which it is)
    narrow: bool,
    front_end: FrontEnd,
    /// Where this mode's sound comes from, as the menu says
    sound: Option<char>,
    /// Speech processor: level and on / off. The FT-710's is off at level 0, so its last level
    /// is kept here, and when OFF was asked for.
    proc_level: Option<u16>,
    proc_on: Option<bool>,
    proc_off: Option<Instant>,
    /// VFO B's mode, as the K3's number
    mode_b: Option<u8>,
    /// A/B or A>B was just sent: see `vfo_step`
    vfos: Option<VfoChange>,
    sh_switch: bool,
    cw: Cw,
    cw_text: String,
    /// When text last came, and when the last of it was played
    cw_last: Instant,
    wpm: u32,
    /// What the keyer memory held, and break-in as it was, while they are borrowed
    memory_was: Option<String>,
    /// The text being written to the memory, and what the memory last read back as
    loading: String,
    got_memory: Option<String>,
    break_in_was_off: bool,
    got_break_in: Option<bool>,
    /// The same for the FT-891's KEYER switch: with it off no memory plays
    keyer_was_off: bool,
    got_keyer: Option<bool>,
    got_tx: Option<bool>,
    /// Keyed by the app's own PTT
    ptt: bool,
    tune: Tune,
    /// Watts for TUNE, at most (the analyzer may want less)
    tune_watts: u32,
    /// The analyzer keys again and again: TUNE keeps its mode and power in between
    tune_hold: bool,
    /// The analyzer asked for the mode by the radio's own letter
    raw_mode: bool,
    /// Mode and watts before TUNE
    before: (char, u32),
    /// CW, or RTTY once CW has been seen to give no carrier
    tune_mode: char,
    /// Latest answers, taken when used: the mode, the power setting, the power meter
    got_mode: Option<char>,
    got_watts: Option<u32>,
    got_po: Option<u32>,
    rx: String,
    /// K3-style answers, ready for read()
    out: VecDeque<u8>,
    /// Questions sent and not yet answered
    waiting: usize,
    last_heard: Instant,
    // What the radio last said, or was last told
    fa: i64,
    fb: i64,
    mode: char,
    /// The FT-710 swaps its VFOs by choosing which of the two is on its main side (VS1: VFO B),
    /// while FA and FB stay with their own VFO. The app's VFO A is the main side.
    vs: bool,
    /// VS was set just now: until then answers may still tell the old side
    vs_set: Option<Instant>,
    /// SV turned the sides over (and did not exchange the contents), as seen the last time
    sv_turns: bool,
    /// PTT by CAT, being watched
    key: Option<Key>,
    /// The end of it, being watched
    let_go: Option<LetGo>,
    /// The CW audio peak filter
    apf: bool,
    /// The FT-891 has one SSB, one CW and one DATA mode (MD01 and MD02 alike, and so on). Which
    /// sideband: a menu for each (`side_menu`), for all bands, '0' USB, '1' LSB, '2' AUTO (by
    /// the frequency). None: not read yet
    bfo: [Option<char>; 3],
    /// The band on which the app chose the SSB sideband AUTO would not. On another one: AUTO again
    bfo_band: Option<u8>,
    /// A band just chosen (BN): the frequency is not read from there yet
    going: Option<(u8, Instant)>,
    /// The app receives on its VFO B (FR1)
    vfo_b: bool,
    split: bool,
    nr: bool,
    notch: bool,
    pitch: u32,
    width: u32,
}

impl<P: Read + Write> YaesuLink<P> {
    pub fn new(port: P, model: Model) -> Self {
        YaesuLink {
            port,
            model,
            narrow: false,
            front_end: FrontEnd::default(),
            sound: None,
            proc_level: None,
            proc_on: None,
            proc_off: None,
            mode_b: None,
            vfos: None,
            sh_switch: true,
            cw: Cw::Idle,
            cw_text: String::new(),
            cw_last: Instant::now(),
            wpm: 20,
            memory_was: None,
            loading: String::new(),
            got_memory: None,
            break_in_was_off: false,
            got_break_in: None,
            keyer_was_off: false,
            got_keyer: None,
            got_tx: None,
            ptt: false,
            tune: Tune::Off,
            tune_watts: TUNE_WATTS,
            tune_hold: false,
            raw_mode: false,
            before: ('2', 0),
            tune_mode: '3',
            got_mode: None,
            got_watts: None,
            got_po: None,
            rx: String::new(),
            out: VecDeque::new(),
            waiting: 0,
            last_heard: Instant::now(),
            fa: 0,
            fb: 0,
            mode: '2',
            vs: false,
            vs_set: None,
            sv_turns: false,
            key: None,
            let_go: None,
            apf: false,
            bfo: [None; 3],
            bfo_band: None,
            going: None,
            vfo_b: false,
            split: false,
            nr: false,
            notch: false,
            pitch: 600,
            width: 2400,
        }
    }

    #[cfg(test)]
    pub fn radio(&self) -> &P {
        &self.port
    }

    /// Questions still unanswered (none once the radio has been silent for a second)
    pub fn waiting(&self) -> usize {
        if self.last_heard.elapsed() > Duration::from_secs(1) {
            0
        } else {
            self.waiting
        }
    }

    /// Send the radio its own commands, counting the questions among them
    fn send(&mut self, cmds: &str) -> Result<()> {
        if cmds.is_empty() {
            return Ok(());
        }
        if self.waiting() == 0 {
            // Starting afresh: the second of patience counts from now
            self.waiting = 0;
            self.last_heard = Instant::now();
        }
        self.waiting += cmds.split(';').filter(|c| is_question(c)).count();
        crate::comms::cat_log("  >yaesu", cmds);
        if self.ptt {
            // Whatever else goes to the radio while a program has it keyed
            let other: Vec<&str> = cmds.split(';').filter(|c| !c.is_empty() && !matches!(*c, "TX" | "TX1" | "RM5" | "RM6")).collect();
            if !other.is_empty() {
                crate::comms::ptt_log(&format!("sent while keyed: {};", other.join(";")));
            }
        }
        // Whoever unkeys it here (PTT, TUNE, CW): make sure that it happens
        match cmds.split(';').rev().find(|c| matches!(*c, "TX0" | "TX1")) {
            Some("TX1") => self.let_go = None,
            Some(_) if self.let_go.is_none() => {
                let now = Instant::now();
                self.let_go = Some(LetGo { next: now + KEY_LOOK, again: 0, said: None, since: now });
            }
            _ => {}
        }
        self.port.write_all(cmds.as_bytes())
    }

    /// Set a mode and power, then ask for both
    fn set_and_ask(&mut self, mode: char, watts: u32) -> String {
        self.got_mode = None;
        self.got_watts = None;
        format!("PC{:03};MD0{};PC{:03};MD0;PC;", watts, mode, watts)
    }

    /// RTTY's mode letter: 9 is RTTY in every edition of the FT-891's CAT book
    fn rtty(&self) -> char {
        match self.model {
            Model::Ft710 => '6',
            Model::Ft891 => '9',
        }
    }

    /// Text as it goes into the memory. The FT-891 marks the end with '}'.
    fn cw_load(&self) -> String {
        let end = if self.model == Model::Ft891 { "}" } else { "" };
        format!("KM{}{}{};", CW_MEMORY, self.loading, end)
    }

    /// Play the CW memory
    fn cw_play(&self) -> String {
        match self.model {
            Model::Ft710 => format!("KY0{};", CW_MEMORY),
            // 6 to A are the five text memories; 1 to 5 play what was recorded with a paddle
            Model::Ft891 => "KYA;".into(),
        }
    }

    /// End a playing memory. (The FT-891 has no command for it but TX0.)
    fn cw_end(&self) -> &'static str {
        match self.model {
            Model::Ft710 => "KY00;",
            Model::Ft891 => "TX0;",
        }
    }

    /// Stop CW: the FT-710 ignores TX0 alone while a memory plays
    fn cw_stop(&mut self) -> &'static str {
        self.cw_text.clear();
        self.cw_last = Instant::now();
        if std::mem::replace(&mut self.cw, Cw::Idle) == Cw::Idle {
            ""
        } else {
            self.cw_end()
        }
    }

    /// CW's next step, if it is time for one
    fn cw_step(&mut self) -> String {
        let now = Instant::now();
        match self.cw {
            Cw::Idle if !self.cw_text.trim().is_empty() => {
                let gathered = now >= self.cw_last + CW_GATHER || self.cw_text.len() >= CW_MEMORY_CHARS;
                if !gathered || self.tune != Tune::Off || self.ptt || !self.is_cw() {
                    if !self.is_cw() {
                        self.cw_text.clear();
                    }
                    return String::new();
                }
                self.got_break_in = None;
                self.got_keyer = None;
                let keyer = if self.model == Model::Ft891 { "KR;" } else { "" };
                self.cw = Cw::Ask { until: now + Duration::from_millis(400) };
                let memory = if self.memory_was.is_none() { format!("KM{};", CW_MEMORY) } else { String::new() };
                return format!("BI;KS;{}{}", keyer, memory);
            }
            Cw::Idle => {
                if (self.memory_was.is_some() || self.break_in_was_off || self.keyer_was_off) && now >= self.cw_last + CW_IDLE {
                    return self.cw_give_back();
                }
            }
            Cw::Ask { until } => {
                let keyer = self.got_keyer.is_some() || self.model != Model::Ft891;
                if (self.got_break_in.is_some() && keyer && self.memory_was.is_some()) || now >= until {
                    let mut send = String::new();
                    if self.got_break_in == Some(false) {
                        // Without break-in the radio only makes the sidetone
                        self.break_in_was_off = true;
                        send.push_str("BI1;");
                    }
                    if self.got_keyer == Some(false) {
                        self.keyer_was_off = true;
                        send.push_str("KR1;");
                    }
                    // (room for the FT-891's end mark)
                    let room = CW_MEMORY_CHARS - (self.model == Model::Ft891) as usize;
                    // As much as fits, up to a space if there is one
                    let text = self.cw_text.trim_start().to_string();
                    let cut = if text.len() <= room {
                        text.len()
                    } else {
                        text[..=room].rfind(' ').filter(|&i| i > 0).unwrap_or(room)
                    };
                    let part = text[..cut].trim_end().to_string();
                    self.cw_text = text[cut..].to_string();
                    self.loading = part;
                    self.got_memory = None;
                    self.cw_last = now;
                    self.cw = Cw::Load { next: now + Duration::from_millis(150), tries: 0 };
                    send.push_str(&format!("{}KM{};", self.cw_load(), CW_MEMORY));
                    return send;
                }
            }
            Cw::Load { next, tries } => {
                let same = self.got_memory.as_ref().is_some_and(|m| {
                    m.split('}').next().unwrap_or("").trim() == self.loading.trim()
                });
                // (after a second, play it anyway: the radio may write it back differently)
                if same || (now >= next && tries >= 6) {
                    let ms = morse_dots(&self.loading) as u64 * 1200 / self.wpm.max(4) as u64;
                    let until = now + Duration::from_millis(ms + 250);
                    self.got_tx = None;
                    self.cw = Cw::Play { until, asked: until };
                    self.cw_last = until;
                    return self.cw_play();
                }
                if now >= next {
                    self.cw = Cw::Load { next: now + Duration::from_millis(150), tries: tries + 1 };
                    // Still storing, or it missed the text: every other time, send that again
                    return if tries % 2 == 1 {
                        format!("{}KM{};", self.cw_load(), CW_MEMORY)
                    } else {
                        format!("KM{};", CW_MEMORY)
                    };
                }
            }
            Cw::Play { until, asked } if now >= until => {
                // Over when the radio says it is receiving
                if self.got_tx == Some(false) && asked > until {
                    self.cw = Cw::Idle;
                    self.cw_last = now - if self.cw_text.is_empty() { Duration::ZERO } else { CW_GATHER };
                } else if now >= until + Duration::from_secs(6) {
                    // It should have stopped long ago: make sure
                    self.cw = Cw::Idle;
                    if !self.ptt {
                        self.cw_text.clear();
                        return format!("{}TX0;", self.cw_end());
                    }
                } else if now >= asked {
                    self.got_tx = None;
                    self.cw = Cw::Play { until, asked: now + Duration::from_millis(100) };
                    return "TX;".into();
                }
            }
            Cw::Play { .. } => {}
        }
        String::new()
    }

    /// Put back the radio's own message and break-in setting
    fn cw_give_back(&mut self) -> String {
        let mut send = String::new();
        if let Some(m) = self.memory_was.take().filter(|m| !m.is_empty()) {
            send.push_str(&format!("KM{}{};", CW_MEMORY, m));
        }
        if std::mem::take(&mut self.break_in_was_off) {
            send.push_str("BI0;");
        }
        if std::mem::take(&mut self.keyer_was_off) {
            send.push_str("KR0;");
        }
        send
    }

    fn tune_start(&mut self) -> String {
        match self.tune {
            Tune::Off => {
                self.got_mode = None;
                self.got_watts = None;
                self.tune = Tune::Ask { until: Instant::now() + Duration::from_secs(2) };
                format!("{}MD0;PC;", self.cw_stop())
            }
            Tune::Held => {
                self.tune = Tune::On { since: Instant::now(), checked: true };
                "TX1;".into()
            }
            // Pressed again before everything was back: `before` still holds
            Tune::Restore { .. } => self.tune_set(0),
            // Pressed while tuning: whatever the app thought, that means stop
            _ => self.tune_stop(),
        }
    }

    fn tune_set(&mut self, tries: u32) -> String {
        self.tune = Tune::Set { next: Instant::now() + Duration::from_millis(200), tries };
        let watts = self.before.1.min(self.tune_watts);
        self.set_and_ask(self.tune_mode, watts)
    }

    /// Unkey, and put everything back if TUNE had changed it
    fn tune_stop(&mut self) -> String {
        self.tune = match self.tune {
            Tune::Off | Tune::Ask { .. } => Tune::Off,
            r @ Tune::Restore { .. } => r,
            Tune::On { checked: true, .. } | Tune::Held if self.tune_hold => Tune::Held,
            // The radio takes a moment to leave transmit before it accepts a mode
            _ => Tune::Restore { next: Instant::now() + Duration::from_millis(120), tries: 0 },
        };
        "TX0;".into()
    }

    /// TUNE's next step, if it is time for one
    fn tune_step(&mut self) -> String {
        let now = Instant::now();
        let has = |s: &Self, mode: char, watts: u32| s.got_mode == Some(mode) && s.got_watts == Some(watts);
        match self.tune {
            Tune::Off => {}
            Tune::Ask { until } => {
                if let (Some(m), Some(w)) = (self.got_mode, self.got_watts) {
                    self.before = (m, w);
                    return self.tune_set(0);
                }
                if now > until {
                    self.tune = Tune::Off; // no answer: never key
                }
            }
            Tune::Set { next, tries } => {
                if has(self, self.tune_mode, self.before.1.min(self.tune_watts)) {
                    self.got_po = None;
                    self.tune = Tune::On { since: now, checked: false };
                    return "TX1;".into();
                }
                if now >= next {
                    if tries >= 8 {
                        return self.tune_stop();
                    }
                    return self.tune_set(tries + 1);
                }
            }
            Tune::On { since, checked: false } if now >= since + Duration::from_millis(500) => {
                match self.got_po.take() {
                    None => {
                        // Ask (again, a little later)
                        self.tune = Tune::On { since: since + Duration::from_millis(150), checked: false };
                        return "RM5;".into();
                    }
                    Some(po) if po < 8 && self.tune_mode == '3' => {
                        self.tune_mode = self.rtty();
                        self.tune = Tune::Set { next: now + Duration::from_millis(150), tries: 0 };
                        // (not confirmed yet, so this unkeys now and sets RTTY when due)
                        self.got_mode = None;
                        self.got_watts = None;
                        return "TX0;".into();
                    }
                    Some(_) => self.tune = Tune::On { since, checked: true },
                }
            }
            Tune::On { .. } | Tune::Held => {}
            Tune::Restore { next, tries } => {
                if tries > 0 && has(self, self.before.0, self.before.1) {
                    self.mode = self.before.0;
                    self.tune = Tune::Off;
                } else if now >= next {
                    if tries >= 12 {
                        self.tune = Tune::Off;
                        return String::new();
                    }
                    self.tune = Tune::Restore { next: now + Duration::from_millis(250), tries: tries + 1 };
                    let (m, w) = self.before;
                    return self.set_and_ask(m, w);
                }
            }
        }
        String::new()
    }

    fn say(&mut self, k3: &str) {
        self.out.extend(k3.bytes());
    }

    /// The menu entry that says where the transmit sound comes from in the mode in use (None:
    /// CW and RTTY take none)
    fn sound_menu(&self) -> Option<&'static str> {
        Some(match (self.model, self.mode) {
            (Model::Ft891, '1' | '2') => "EX1105",
            (Model::Ft891, '8' | 'C') => "EX0809",
            (Model::Ft891, '4' | 'B') => "EX0901",
            (Model::Ft891, '5' | 'D') => "EX0605",
            (Model::Ft710, '1' | '2') => "EX010114",
            (Model::Ft710, '8' | 'C' | 'E') => "EX010414",
            (Model::Ft710, '4' | 'B' | 'A' | 'F') => "EX010313",
            (Model::Ft710, '5' | 'D') => "EX010214",
            _ => return None,
        })
    }

    /// Where the mic's gain is: the FT-891 has a menu for each kind of mode
    fn mic_menu(&self) -> &'static str {
        match (self.model, self.mode) {
            (Model::Ft891, '1' | '2') => "EX1607",
            (Model::Ft891, '5' | 'D') => "EX1608",
            (Model::Ft891, '4' | 'B') => "EX1609",
            (Model::Ft891, '8' | 'C') => "EX1610",
            _ => "MG",
        }
    }

    /// The menu with the gain of the input programs use in this mode
    fn level_menu(&self) -> Option<&'static str> {
        let rear = self.sound == Some('2');
        Some(match (self.model, self.mode) {
            (Model::Ft891, '1' | '2') => "EX1611",
            (Model::Ft891, '8' | 'C') => "EX1614",
            (Model::Ft891, '4' | 'B') => "EX1613",
            (Model::Ft891, '5' | 'D') => "EX1612",
            // USB MOD GAIN, or REAR MOD GAIN after it
            (Model::Ft710, '1' | '2') => if rear { "EX010116" } else { "EX010115" },
            (Model::Ft710, '8' | 'C' | 'E') => if rear { "EX010416" } else { "EX010415" },
            (Model::Ft710, '4' | 'B' | 'A' | 'F') => if rear { "EX010315" } else { "EX010314" },
            (Model::Ft710, '5' | 'D') => if rear { "EX010216" } else { "EX010215" },
            _ => return None,
        })
    }

    /// The speech processor on or off. The FT-891 has a switch for it (0 / 1). The FT-710's PROC
    /// LEVEL is one control, OFF at 0: never its `PR`, where 1 is OFF.
    fn set_proc(&mut self, on: bool) -> String {
        match (self.model, on) {
            (Model::Ft891, _) => format!("PR0{};PR0;", u8::from(on)),
            (Model::Ft710, true) => self.set_proc_level(self.proc_level.unwrap_or(1).max(1)),
            (Model::Ft710, false) => self.set_proc_level(0),
        }
    }

    fn set_proc_level(&mut self, v: u16) -> String {
        self.proc_off = (v == 0 && self.model == Model::Ft710).then(Instant::now);
        format!("PL{:03};", v)
    }

    /// The manual names 001-100 for setting PROC LEVEL, 000 only as an answer. Should a radio not
    /// take 000, its switch turns it off.
    fn proc_not_off(&mut self) -> &'static str {
        if self.proc_off.is_none_or(|t| t.elapsed() < Duration::from_millis(400)) {
            return "";
        }
        self.proc_off = None;
        if self.proc_on == Some(true) { "PR01;" } else { "" }
    }

    fn got_proc_level(&mut self, v: u16) {
        if self.model == Model::Ft710 {
            self.proc_on = Some(v > 0);
        }
        if v > 0 || self.proc_level.is_none() || self.model == Model::Ft891 {
            self.proc_level = Some(v);
        }
        self.say_proc();
    }

    fn say_proc(&mut self) {
        if let (Some(l), Some(on)) = (self.proc_level, self.proc_on) {
            self.say(&format!("XP{:03}{};", l, u8::from(on)));
        }
    }

    fn is_cw(&self) -> bool {
        matches!(self.mode, '3' | '7')
    }

    fn widths(&self) -> &'static [u32] {
        match (self.model, self.mode) {
            (Model::Ft710, '1' | '2') => &SSB_WIDTHS,
            (Model::Ft710, _) => &CW_WIDTHS,
            (Model::Ft891, '1' | '2') => &SSB_WIDTHS_891,
            (Model::Ft891, _) => &CW_WIDTHS_891,
        }
    }

    /// A/B (or A>B): tell the app how the VFOs stand after it
    fn vfo_change(&mut self, swap: bool) {
        if self.fa == 0 || self.fb == 0 {
            return; // not read yet: the next answers will tell
        }
        let mode_a = k3_mode(self.mode);
        if swap {
            std::mem::swap(&mut self.fa, &mut self.fb);
            if let Some(m) = self.mode_b {
                self.say(&format!("MD{};", m));
                self.mode = yaesu_mode(&m.to_string()).unwrap_or(self.mode);
            }
        } else {
            self.fb = self.fa;
        }
        self.mode_b = mode_a.or(self.mode_b);
        if let Some(m) = self.mode_b {
            self.say(&format!("MD${};", m));
        }
        self.say_vfos();
        self.vfos = Some(VfoChange {
            since: Instant::now(),
            asked: None,
            fa: None,
            fb: None,
            vs: None,
            vs_was: self.vs,
            button: false,
        });
    }

    /// Does the FT-891 take LSB on this frequency with its SSB BFO on AUTO?
    fn auto_lsb(hz: i64) -> bool {
        hz < 10_000_000 && !(5_000_000..5_500_000).contains(&hz)
    }

    /// The FT-891's menu for the sideband in this mode: its place in `bfo`, its number, and the
    /// mode's name on USB and on LSB
    fn side_menu(m: char) -> Option<(usize, &'static str, char, char)> {
        Some(match m {
            '1' | '2' => (0, "1107", '2', '1'), // SSB BFO
            '3' | '7' => (1, "0707", '3', '7'), // CW BFO
            '8' | 'C' => (2, "0812", 'C', '8'), // DATA BFO
            _ => return None,
        })
    }

    /// The radio's mode, with the sideband an FT-891 really is on
    fn true_mode(&self, m: char, hz: i64) -> char {
        if self.model != Model::Ft891 {
            return m;
        }
        let Some((i, _, usb, lsb)) = Self::side_menu(m) else {
            return m;
        };
        match self.bfo[i] {
            Some('0') => usb,
            Some('1') => lsb,
            Some(_) if hz != 0 => if Self::auto_lsb(hz) { lsb } else { usb },
            _ => m,
        }
    }

    /// The question for the menu of the mode in use
    fn ask_side(&self) -> String {
        Self::side_menu(self.mode).map(|(_, n, ..)| format!("EX{};", n)).unwrap_or_default()
    }

    /// A mode on the FT-891, with its sideband
    fn set_side(&mut self, m: char) -> String {
        let Some((i, menu, _, l)) = Self::side_menu(m) else {
            return format!("MD0{};", m);
        };
        // (just after a change of band the frequency known is still the old one)
        let going = self.going.filter(|(_, t)| t.elapsed() < Duration::from_secs(2)).map(|(b, _)| b);
        let (band, auto_lsb) = match going {
            Some(b) => (Some(b), matches!(b, 0 | 1 | 3)),
            None => (Self::band_code(self.fa), Self::auto_lsb(self.fa)),
        };
        let lsb = m == l;
        let have = match self.bfo[i] {
            Some('2') => lsb == auto_lsb,
            Some(b) => lsb == (b == '1'),
            None => false,
        };
        if have {
            return format!("MD0{};", m);
        }
        // In SSB the menu goes for as little and as short as can be: AUTO where that gives it
        let natural = i == 0 && lsb == auto_lsb;
        let v = if natural { '2' } else if lsb { '1' } else { '0' };
        self.bfo[i] = Some(v);
        if i == 0 {
            self.bfo_band = if natural { None } else { band };
        }
        format!("EX{}{};MD0{};EX{};", menu, v, m, menu)
    }

    /// The app's VFO A is the radio's VFO B, and the other way round
    fn crossed(&self) -> bool {
        self.model == Model::Ft710 && self.vs != self.vfo_b
    }

    /// What the radio calls the app's FA or FB (and the other way round)
    fn vfo_name(&self, name: &str) -> &'static str {
        if (name == "FB") != self.crossed() { "FB" } else { "FA" }
    }

    /// Tell the app both frequencies and their bands
    fn say_vfos(&mut self) {
        self.say(&format!("FA{:011};FB{:011};", self.fa, self.fb));
        for (name, hz) in [("BN", self.fa), ("BN$", self.fb)] {
            if let Some(b) = Self::band_code(hz) {
                self.say(&format!("{}{:02};", name, b));
            }
        }
    }

    /// Ask the radio until it has carried out A/B or A>B
    fn vfo_step(&mut self) -> String {
        let Some(v) = &mut self.vfos else { return String::new() };
        let age = v.since.elapsed();
        let sides = self.model == Model::Ft710;
        if let (Some(fa), Some(fb), true) = (v.fa, v.fb, v.vs.is_some() || !sides || age >= VFO_SETTLED) {
            let vs = v.vs.unwrap_or(self.vs);
            let (fa, fb) = if sides && vs != self.vfo_b { (fb, fa) } else { (fa, fb) };
            if (fa, fb) == (self.fa, self.fb) || age >= VFO_SETTLED {
                if v.button && (vs != v.vs_was || fa != fb) {
                    self.sv_turns = vs != v.vs_was;
                }
                self.vs = vs;
                self.vs_set = None;
                self.vfos = None;
                if (fa, fb) != (self.fa, self.fb) {
                    // It did something else: the radio is right
                    (self.fa, self.fb) = (fa, fb);
                    self.say_vfos();
                }
                return match self.model {
                    Model::Ft710 => "MD0;MD1;".into(),
                    Model::Ft891 => "MD0;OI;".into(),
                };
            }
        } else if age >= VFO_SETTLED * 2 {
            self.vfos = None; // no answers
            return String::new();
        }
        if age >= VFO_FIRST_ASK && v.asked.is_none_or(|t| t.elapsed() >= VFO_ASK_AGAIN) {
            v.asked = Some(Instant::now());
            return if sides { "VS;FA;FB;" } else { "FA;FB;" }.into();
        }
        String::new()
    }

    /// Carry out clicks on the preamp button (IPO, AMP1, AMP2 and round) and the attenuator
    /// button (18, 12, 6 dB, off and round), from where the radio says each is now.
    fn let_go_step(&mut self) -> String {
        let Some(l) = self.let_go.as_mut().filter(|l| Instant::now() >= l.next) else {
            return String::new();
        };
        l.next = Instant::now() + KEY_LOOK;
        match l.said.take() {
            // (asked now, as an answer from just before TX0 may still say 1)
            None => "TX;".into(),
            // As often as it takes: nothing else here holds it
            Some('1') => {
                l.again += 1;
                crate::comms::ptt_log(&format!("THE RADIO STILL TRANSMITS BY CAT {} ms after the key-up: TX0 again", l.since.elapsed().as_millis()));
                "TX0;TX;".into()
            }
            Some(c) => {
                if l.again > 0 {
                    crate::comms::ptt_log(&format!("let go after {} ms, TX0 sent {}x", l.since.elapsed().as_millis(), l.again + 1));
                }
                if c == '2' {
                    crate::comms::ptt_log("CAT let go, but the radio's own jack, mic or RTS line holds it");
                }
                self.let_go = None;
                String::new()
            }
        }
    }

    fn key_step(&mut self) -> String {
        let Some(k) = self.key.as_mut().filter(|k| Instant::now() >= k.next) else {
            return String::new();
        };
        k.next = Instant::now() + KEY_LOOK;
        match k.said.take() {
            None => "TX;".into(),
            Some('1') => String::new(),
            // Held by its own jack: it takes no TX1 then. When that lets go it is the moment
            Some('2') => {
                if !std::mem::replace(&mut k.jack, true) {
                    crate::comms::ptt_log(&format!("the radio is held by its own jack (sound or mic), not by CAT, after {} ms", k.since.elapsed().as_millis()));
                }
                k.next = Instant::now() + KEY_WATCH;
                "TX;".into()
            }
            // It went to receive after all was well: somebody at the radio wants that
            Some(_) if k.taken && !k.jack => String::new(),
            Some(_) if k.again >= KEY_AGAIN => String::new(),
            Some(_) => {
                k.again += 1;
                let what = if std::mem::take(&mut k.jack) { "was let go by its own jack" } else { "is not transmitting" };
                crate::comms::ptt_log(&format!("the radio {} after {} ms: TX1 again", what, k.since.elapsed().as_millis()));
                "TX1;TX;".into()
            }
        }
    }

    fn front_end_step(&mut self) -> String {
        let f = &mut self.front_end;
        if f.pre_clicks == 0 && f.att_clicks == 0 {
            return String::new();
        }
        if f.since.is_none_or(|t| t.elapsed() > Duration::from_secs(1)) {
            // No answer: do nothing rather than guess
            (f.pre_clicks, f.att_clicks) = (0, 0);
            return String::new();
        }
        // How many settings there are of each
        let (pres, atts) = match self.model {
            Model::Ft710 => (3, 4),
            Model::Ft891 => (2, 2),
        };
        let mut send = String::new();
        if let (Some(now), 1..) = (f.pre, f.pre_clicks) {
            let next = (now.min(pres - 1) + std::mem::take(&mut f.pre_clicks)) % pres;
            send.push_str(&format!("PA0{};PA0;", next));
        }
        if let (Some(now), 1..) = (f.att, f.att_clicks) {
            let down = std::mem::take(&mut f.att_clicks) % atts;
            let next = (now.min(atts - 1) + atts - down) % atts;
            send.push_str(&format!("RA0{};RA0;", next));
        }
        send
    }

    /// Tell the app the front end as the radio has it
    fn say_front_end(&mut self) {
        if let (Some(pre), Some(att)) = (self.front_end.pre, self.front_end.att) {
            self.say(&format!("FE{}{};", pre.min(9), att.min(9)));
        }
    }

    /// The width with none chosen
    fn default_width(&self) -> u32 {
        match (self.model, self.mode, self.narrow) {
            (Model::Ft891, '1' | '2', true) => 1500,
            (Model::Ft891, '1' | '2', false) => 2400,
            (Model::Ft891, '3' | '7', true) => 500,
            (Model::Ft891, '3' | '7', false) => 2400,
            (Model::Ft891, _, true) => 300,
            (Model::Ft891, _, false) => 500,
            _ if self.is_cw() => 500,
            _ => 2400,
        }
    }

    /// The audio frequency an unshifted filter is centred on
    fn centre(&self) -> i64 {
        match self.mode {
            '3' | '7' => self.pitch as i64,
            '4' | '5' | 'A' | 'B' | 'D' | 'F' => 0,
            // Wider than 3 kHz the filter can only grow upwards
            _ => 1500.max(self.width as i64 / 2),
        }
    }

    fn band_code(hz: i64) -> Option<u8> {
        crate::rigctl::band_of_hz(hz)
    }

    /// One K3 command (no ';') -> what to send the radio. Questions the radio need not be
    /// asked are answered here.
    fn translate(&mut self, c: &str) -> String {
        if let Some(raw) = c.strip_prefix('~') {
            return format!("{};", raw);
        }
        let on = |b: bool| if b { '1' } else { '0' };
        if self.model == Model::Ft891 {
            match c {
                "MD$" => return "OI;".into(),
                "MD" if self.vfos.is_none() => {
                    let moved = self.going.is_none_or(|(_, t)| t.elapsed() >= Duration::from_secs(2));
                    let left = self.bfo_band.is_some_and(|b| Self::band_code(self.fa).is_some_and(|now| now != b));
                    if left && moved && self.tune == Tune::Off {
                        self.bfo_band = None;
                        self.bfo[0] = Some('2');
                        return format!("EX11072;MD0;{}", self.ask_side());
                    }
                    return format!("MD0;{}", self.ask_side());
                }
                "FR" => {
                    self.say("FR0;");
                    return String::new();
                }
                "BW" => return "NA0;SH0;".into(),
                "SWT42" => return if self.is_cw() { "ZI;".into() } else { String::new() },
                // (VFO B's mode, and receiving on VFO B, cannot be set)
                _ if c.starts_with("MD$") || c.starts_with("FR") => return String::new(),
                _ => {}
            }
        }
        if self.vfos.is_some() && matches!(c, "FA" | "FB" | "MD" | "MD$") {
            return String::new(); // asked by vfo_step
        }
        match c {
            "FA" | "FB" | "KS" | "LK" | "VX" | "PC" => return format!("{};", c),
            "MD" => return "MD0;".into(),
            "MD$" => return "MD1;".into(),
            "BN" | "BN$" => {
                let hz = if c == "BN" { self.fa } else { self.fb };
                if let Some(b) = Self::band_code(hz) {
                    self.say(&format!("{}{:02};", c, b));
                }
                return String::new();
            }
            // For the analyzer: the mode as the radio names it, its own tuner, the clarifier
            "XM" => {
                self.raw_mode = true;
                return "MD0;".into();
            }
            // Is TUNE over, with what it changed put back?
            "XT" => {
                self.say(if matches!(self.tune, Tune::Off | Tune::Held) { "XT0;" } else { "XT1;" });
                return String::new();
            }
            "XH1" => {
                self.tune_hold = true;
                return String::new();
            }
            "XH0" => {
                self.tune_hold = false;
                return if self.tune == Tune::Held { self.tune_stop() } else { String::new() };
            }
            "XA" => return "AC;".into(),
            "XA0" => return "AC000;".into(),
            "XA1" => return "AC001;".into(),
            "IF" => return "IF;".into(),
            "FR" => return "VS;".into(),
            "FT" => return "ST;".into(),
            "TQ" => return "TX;".into(),
            "BG" => return "SM0;".into(),
            "PO" => return "RM5;".into(),
            "SW" => return "RM6;".into(),
            "BW" => return "SH0;".into(),
            "IS" => return "IS0;".into(),
            "CW" => return "KP;".into(),
            "NB" => return "NB0;".into(),
            "GT" => return "GT0;".into(),
            // The front end: what it is, and the next setting of the preamp (PA+) or the
            // attenuator (RA+). A click asks the radio first, so a change made on its own
            // panel counts.
            "FE" => return "PA0;RA0;".into(),
            // Transmit sound levels: the mic's, the programs' input, the speech processor
            "MG" => return format!("{};", self.mic_menu()),
            "CP" => return if self.model == Model::Ft891 { "PL;PR0;" } else { "PL;" }.into(),
            "TL" => {
                let level = self.level_menu().map(|m| format!("{};", m)).unwrap_or_default();
                let proc = if self.model == Model::Ft891 { "PL;PR0;" } else { "PL;" };
                return format!("{}{};{}{}", self.proc_not_off(), self.mic_menu(), level, proc);
            }
            "XP0" | "XP1" => return self.set_proc(c == "XP1"),
            // Where the transmit sound comes from
            "XS" => match self.sound_menu() {
                Some(m) => return format!("{};", m),
                None => {
                    self.say("XS9;");
                    return String::new();
                }
            },
            // FT-891: the mic, or the rear jack (the FT-710's AUTO needs no switching)
            "XS0" | "XS1" => {
                return match self.sound_menu() {
                    Some(m) if self.model == Model::Ft891 => format!("{}{};{};", m, &c[2..], m),
                    _ => String::new(),
                }
            }
            "PA+" => {
                let f = &mut self.front_end;
                f.pre_clicks = (f.pre_clicks + 1).min(12);
                f.since = Some(Instant::now());
                if f.pre_clicks > 1 {
                    return String::new();
                }
                f.pre = None;
                return "PA0;".into();
            }
            "RA+" => {
                let f = &mut self.front_end;
                f.att_clicks = (f.att_clicks + 1).min(12);
                f.since = Some(Instant::now());
                if f.att_clicks > 1 {
                    return String::new();
                }
                f.att = None;
                return "RA0;".into();
            }
            "PA" => return "PA0;".into(),
            "RA" => return "RA0;".into(),
            // NR and notch, which the K3 reports together
            "DS" => return "NR0;BC0;".into(),
            // The K3's icons, of which only APF is wanted
            "IC" => return if self.is_cw() { "CO02;".into() } else { String::new() },
            "TX" => {
                self.ptt = true;
                self.key = Some(Key { next: Instant::now() + KEY_LOOK, again: 0, said: None, taken: false, jack: false, since: Instant::now() });
                return format!("{}TX1;", self.cw_stop());
            }
            "RX" => {
                self.ptt = false;
                self.key = None;
                return format!("{}{}", self.cw_stop(), self.tune_stop());
            }
            // Room for more text?
            "KY" => {
                self.say(if self.cw_text.len() < 3 * CW_MEMORY_CHARS { "KY0;" } else { "KY1;" });
                return String::new();
            }
            // The K3's buttons
            "SWT11" => {
                self.vfo_change(true);
                if let Some(v) = &mut self.vfos {
                    v.button = true;
                }
                if self.sv_turns {
                    // (so that tuning right after goes to the right one)
                    self.vs = !self.vs;
                    self.vs_set = Some(Instant::now());
                }
                return "SV;".into();
            }
            "SWT13" => {
                let crossed = self.crossed() && self.fa != 0;
                self.vfo_change(false);
                if crossed {
                    // AB would copy the radio's VFO A, the one not in use, over the other
                    return format!("FA{:09};MD1{};", self.fa, self.mode);
                }
                return "AB;".into();
            }
            "SWH13" => {
                self.split = !self.split;
                return format!("ST{};", on(self.split));
            }
            "SWT42" => {
                // ZIN: tune to the CW signal being heard
                return if self.is_cw() { "ZI0;".into() } else { String::new() };
            }
            "SWH16" => return self.tune_start(),
            "SWT34" => {
                self.nr = !self.nr;
                return format!("NR0{};", on(self.nr));
            }
            "SWT20" if self.is_cw() => {
                self.apf = !self.apf;
                return format!("CO02000{};", on(self.apf));
            }
            "SWT32" => {
                self.notch = !self.notch;
                return format!("BC0{};", on(self.notch));
            }
            _ => {}
        }
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        // One tuning step up or down (the K3's UP3 / DN3: 50 Hz)
        for (p, b, d) in [("UPB", true, 50), ("DNB", true, -50), ("UP", false, 50), ("DN", false, -50)] {
            if c.strip_prefix(p).is_some_and(digits) {
                let f = if b { &mut self.fb } else { &mut self.fa };
                if *f == 0 {
                    return String::new();
                }
                *f += d;
                let f = *f;
                return format!("{}{:09};", self.vfo_name(if b { "FB" } else { "FA" }), f);
            }
        }
        if c.len() > 2 && c.is_char_boundary(2) {
            let (name, arg) = c.split_at(2);
            match name {
                "FA" | "FB" if digits(arg) => {
                    let hz: i64 = arg.parse().unwrap_or(0);
                    self.vfos = None; // tuned since: no longer the outcome told
                    if name == "FA" {
                        self.fa = hz;
                        self.going = None;
                    } else {
                        self.fb = hz;
                    }
                    return format!("{}{:09};", self.vfo_name(name), hz);
                }
                "KY" => {
                    if arg.contains('\u{4}') {
                        return format!("{}TX0;", self.cw_stop());
                    }
                    // (a space, then the text)
                    self.cw_text.push_str(&yaesu_text(arg.strip_prefix(' ').unwrap_or(arg)));
                    self.cw_last = Instant::now();
                }
                "XM" if arg.len() == 1 && arg.bytes().all(|b| b.is_ascii_hexdigit()) => {
                    self.mode = arg.chars().next().unwrap_or(self.mode);
                    return format!("MD0{};", arg);
                }
                "XW" if digits(arg) => {
                    self.tune_watts = arg.parse().unwrap_or(TUNE_WATTS).clamp(5, TUNE_WATTS);
                }
                // The same band numbers on both
                "BN" if digits(arg) => {
                    self.going = arg.parse().ok().map(|b| (b, Instant::now()));
                    return format!("BS{};", arg);
                }
                // RF power in watts (5-100 on both)
                "PC" if digits(arg) && arg.len() == 3 => {
                    let w: u32 = arg.parse().unwrap_or(0);
                    return format!("PC{:03};", w.clamp(5, 100));
                }
                "MG" | "CP" | "XL" if is_level(arg) => {
                    let v = arg.parse::<u16>().unwrap_or(0).min(100);
                    return match (&c[..2], self.level_menu()) {
                        ("MG", _) => format!("{}{:03};", self.mic_menu(), v),
                        ("CP", _) => self.set_proc_level(v),
                        (_, Some(m)) => format!("{}{:03};", m, v),
                        _ => String::new(),
                    };
                }
                "MD" => {
                    let (side, m) = match arg.strip_prefix('$') {
                        Some(m) => ('1', m),
                        None => ('0', arg),
                    };
                    if let Some(y) = yaesu_mode(m) {
                        if side == '0' {
                            self.mode = y;
                            if self.model == Model::Ft891 {
                                return self.set_side(y);
                            }
                        }
                        return format!("MD{}{};", side, y);
                    }
                }
                // RX on VFO A or B, then TX: split is "TX on the other one"
                "FR" if digits(arg) => {
                    let crossed = self.crossed();
                    self.vfo_b = arg == "1";
                    self.vs = self.vfo_b != crossed;
                    self.vs_set = Some(Instant::now());
                    return format!("VS{};", on(self.vs));
                }
                "FT" if digits(arg) => {
                    self.split = (arg == "1") != self.vfo_b;
                    return format!("ST{};", on(self.split));
                }
                "NB" if digits(arg) => return format!("NB0{};", on(arg != "0")),
                // One dial lock for both VFOs
                "LK" => {
                    let a = arg.trim_start_matches('$');
                    if digits(a) {
                        return format!("LK{};", on(a == "1"));
                    }
                }
                "KS" if digits(arg) => {
                    self.wpm = arg.parse::<u32>().unwrap_or(20).clamp(4, 60);
                    return format!("KS{:03};", self.wpm);
                }
                "BW" if digits(arg) => {
                    if matches!(self.mode, '4' | '5' | 'A' | 'B' | 'D' | 'F') {
                        return String::new();
                    }
                    let want = arg.parse::<u32>().unwrap_or(240) * 10;
                    let table = self.widths();
                    // The nearest width; on the way past one, always at least one step
                    let i = (1..table.len()).min_by_key(|&i| table[i].abs_diff(want)).unwrap_or(1);
                    let now = table.iter().position(|&w| w == self.width).unwrap_or(i);
                    let i = match want.cmp(&self.width) {
                        std::cmp::Ordering::Greater => i.max((now + 1).min(table.len() - 1)),
                        std::cmp::Ordering::Less => i.min(now.saturating_sub(1).max(1)),
                        std::cmp::Ordering::Equal => i,
                    };
                    self.width = table[i];
                    return match self.model {
                        Model::Ft710 => format!("SH00{:02};", i),
                        // The NAR setting first, or the number is refused
                        Model::Ft891 => {
                            self.narrow = i <= 9;
                            let sw = if self.sh_switch { "1" } else { "" };
                            format!("NA0{};SH0{}{:02};", on(self.narrow), sw, i)
                        }
                    };
                }
                "IS" => {
                    if let Ok(v) = arg.trim().parse::<i64>() {
                        // (9999 is the K3's way to say "centre it", not a frequency)
                        let shift = if v == 9999 { 0 } else { v - self.centre() };
                        let shift = (shift as f64 / 20.0).round() as i64 * 20;
                        let shift = shift.clamp(-1200, 1200);
                        // (the FT-891's second digit turns the shift on)
                        let sw = on(self.model == Model::Ft891 && shift != 0);
                        return format!("IS0{}{}{:04};", sw, if shift < 0 { '-' } else { '+' }, shift.abs());
                    }
                }
                _ => {}
            }
        }
        String::new()
    }

    /// One answer from the radio (no ';') -> the K3's
    fn answer(&mut self, a: &str) {
        self.waiting = self.waiting.saturating_sub(1);
        if a.len() < 3 || !a.is_ascii() {
            return; // "?" = not understood
        }
        let (name, arg) = a.split_at(2);
        let flag = |s: &str| if s.starts_with('0') { '0' } else { '1' };
        match name {
            "FA" | "FB" => {
                if let Ok(hz) = arg.trim().parse::<i64>() {
                    if let Some(v) = &mut self.vfos {
                        // (an answer to a question from before the change does not count)
                        if v.asked.is_some() {
                            *(if name == "FA" { &mut v.fa } else { &mut v.fb }) = Some(hz);
                        }
                        return;
                    }
                    let name = self.vfo_name(name);
                    if name == "FA" {
                        self.fa = hz;
                        if self.going.is_some_and(|(b, _)| Self::band_code(hz) == Some(b)) {
                            self.going = None; // arrived
                        }
                    } else {
                        self.fb = hz;
                    }
                    self.say(&format!("{}{:011};", name, hz));
                }
            }
            "MD" => {
                let mut ch = arg.chars();
                if let (Some(side), Some(m)) = (ch.next(), ch.next()) {
                    if side == '0' {
                        self.got_mode = Some(m);
                        if std::mem::take(&mut self.raw_mode) {
                            self.say(&format!("XM{};", m));
                        }
                    }
                    if self.vfos.is_some() {
                        return; // maybe still the old one
                    }
                    let m = self.true_mode(m, if side == '0' { self.fa } else { self.fb });
                    if side == '0' {
                        self.mode = m;
                        if self.tune != Tune::Off {
                            return; // TUNE's own mode: the app need not know
                        }
                    }
                    if let Some(k) = k3_mode(m) {
                        if side != '0' {
                            self.mode_b = Some(k);
                        }
                        self.say(&format!("MD{}{};", if side == '0' { "" } else { "$" }, k));
                    }
                }
            }
            "AC" => {
                if let Some(c) = arg.chars().nth(2) {
                    self.say(&format!("XA{};", if c == '0' { '0' } else { '1' }));
                }
            }
            // Memory channel, frequency, clarifier, and whether it is on in receive and transmit
            "IF" if arg.len() >= 20 => {
                let c = &arg[17..19];
                let fa = self.fa;
                self.say(&format!("IF{:011}     +0000{} 0000000001 ;", fa, c));
            }
            "VS" => {
                let vs = flag(arg) == '1';
                if let Some(v) = &mut self.vfos {
                    if v.asked.is_some() {
                        v.vs = Some(vs);
                    }
                } else if vs == self.vs {
                    self.vs_set = None;
                } else if self.vs_set.is_none_or(|t| t.elapsed() >= VFO_SETTLED) {
                    // Its own A/B button
                    self.vs_set = None;
                    self.vs = vs;
                    self.vfo_change(true);
                }
                self.say(if self.vfo_b { "FR1;" } else { "FR0;" });
            }
            "ST" => {
                self.split = flag(arg) == '1';
                self.say(if self.split != self.vfo_b { "FT1;" } else { "FT0;" });
            }
            "TX" => {
                let tx = flag(arg);
                self.got_tx = Some(tx == '1');
                if let (Some(l), Some(c)) = (&mut self.let_go, arg.chars().next()) {
                    l.said = Some(c);
                }
                if let (Some(k), Some(c)) = (&mut self.key, arg.chars().next()) {
                    k.said = Some(c);
                    if c == '1' && !std::mem::replace(&mut k.taken, true) {
                        crate::comms::ptt_log(&format!("CAT holds the radio after {} ms, TX1 sent {}x", k.since.elapsed().as_millis(), k.again + 1));
                    }
                }
                if let Cw::Play { until, .. } = self.cw {
                    // Break-in drops to receive between words: still sending
                    if Instant::now() < until {
                        return self.say("TQ1;");
                    }
                }
                match self.tune {
                    // Between CW and RTTY, and until the carrier has been seen: still tuning,
                    // as far as the app knows (an answer from just before keying may say 0,
                    // and would put the button out)
                    Tune::Set { .. } if self.tune_mode != '3' => self.say("TQ1;"),
                    Tune::On { checked: false, .. } => self.say("TQ1;"),
                    // Unkeyed at the radio: put things back
                    Tune::On { checked: true, since } if tx == '0' && self.tune_hold && since.elapsed() < Duration::from_millis(300) => {}
                    Tune::On { checked: true, .. } if tx == '0' => {
                        self.say("TQ0;");
                        self.tune = Tune::Restore { next: Instant::now(), tries: 0 };
                    }
                    _ => self.say(&format!("TQ{};", tx)),
                }
            }
            "PC" => {
                self.got_watts = arg.trim().parse().ok();
                // The power TUNE uses for a moment is not the one to show
                if let (Some(w), Tune::Off) = (self.got_watts, &self.tune) {
                    self.say(&format!("PC{:03};", w));
                }
            }
            "MG" if is_level(arg) => self.say(&format!("MG{};", arg)),
            "PL" if is_level(arg) => {
                self.got_proc_level(arg.parse().unwrap_or(0));
            }
            "PR" if self.model == Model::Ft891 && matches!(arg, "00" | "01") => {
                self.proc_on = Some(arg == "01");
                self.say_proc();
            }
            "SM" => {
                if let Ok(v) = arg[1..].parse::<f32>() {
                    self.say(&format!("BG{:02};", interpolate(&S_CAL, v).round() as u32));
                }
            }
            "RM" if arg.len() >= 4 => {
                if let Ok(v) = arg[1..4].parse::<f32>() {
                    if arg.starts_with('5') {
                        self.got_po = Some(v as u32);
                    }
                    let po_cal = match self.model {
                        Model::Ft710 => &PO_CAL,
                        Model::Ft891 => &PO_CAL_891,
                    };
                    match arg.as_bytes()[0] {
                        // Four digits (the KX3 sends three): tenths of a watt up to 100 W
                        b'5' => self.say(&format!("PO{:04};", (interpolate(po_cal, v) * 10.0).round() as u32)),
                        b'6' => {
                            let swr = (interpolate(&SWR_CAL, v) * 10.0).round() as u32;
                            // (209 is the K3's "no reading")
                            self.say(&format!("SW{:03};", if swr == 209 { 210 } else { swr }));
                        }
                        _ => {}
                    }
                }
            }
            // For the app: 0 the mic, 1 what programs use, 2 a jack they do not
            "EX" => {
                let side = ['1', '3', '8'].iter().filter_map(|&m| Self::side_menu(m));
                let side = side.filter_map(|(i, n, ..)| Some((i, arg.strip_prefix(n)?))).next();
                if let (Model::Ft891, Some((i, v))) = (self.model, side) {
                    self.bfo[i] = v.chars().next().filter(|v| matches!(v, '0'..='2')).or(self.bfo[i]);
                    let m = self.true_mode(self.mode, self.fa);
                    if m != self.mode && self.vfos.is_none() && self.tune == Tune::Off {
                        self.mode = m;
                        if let Some(k) = k3_mode(m) {
                            self.say(&format!("MD{};", k));
                        }
                    }
                    return;
                }
                if let Some(v) = arg.strip_prefix(&self.mic_menu()[2..]).filter(|v| self.mic_menu() != "MG" && is_level(v)) {
                    return self.say(&format!("MG{};", v));
                }
                if let Some(v) = self.level_menu().and_then(|m| arg.strip_prefix(&m[2..])).filter(|v| is_level(v)) {
                    return self.say(&format!("XL{};", v));
                }
                let menu = self.sound_menu().and_then(|m| arg.strip_prefix(&m[2..]));
                if let Some(v) = menu {
                    self.sound = v.chars().next();
                }
                match (self.model, menu) {
                    (_, Some("0")) => self.say("XS0;"),
                    (Model::Ft891, Some("1")) | (Model::Ft710, Some("1" | "3")) => self.say("XS1;"),
                    (Model::Ft710, Some("2")) => self.say("XS2;"),
                    _ => {}
                }
            }
            "NA" => self.narrow = flag(&arg[1..]) == '1',
            // VFO B: memory channel, frequency, clarifier (5) and its two switches, then mode
            "OI" => {
                let m = arg.chars().nth(19).map(|m| self.true_mode(m, self.fb));
                if let (Some(k), None) = (m.and_then(k3_mode), &self.vfos) {
                    self.mode_b = Some(k);
                    self.say(&format!("MD${};", k));
                }
            }
            "SH" if arg.len() >= 3 => {
                self.sh_switch = arg.len() >= 4;
                let off = self.model == Model::Ft891 && self.sh_switch && arg[1..].starts_with('0');
                let i = arg[arg.len() - 2..].parse::<usize>().map(|i| if off { 0 } else { i });
                if let Ok(i) = i {
                    let hz = match self.mode {
                        '5' => 9000,
                        'D' => 6000,
                        '4' | 'A' => 16000,
                        'B' | 'F' => 9000,
                        _ => match self.widths().get(i) {
                            Some(0) => self.default_width(),
                            Some(&w) => w,
                            None => return,
                        },
                    };
                    self.width = hz;
                    self.say(&format!("BW{:04};", hz / 10));
                }
            }
            "IS" => {
                if let Some(Ok(shift)) = arg.find(['+', '-']).map(|i| arg[i..].parse::<i64>()) {
                    let off = self.model == Model::Ft891 && arg.starts_with("00");
                    let shift = if off { 0 } else { shift };
                    let c = (self.centre() + shift).max(0);
                    self.say(&format!("IS {:04};", c));
                }
            }
            "KP" => {
                if let Ok(v) = arg.parse::<u32>() {
                    self.pitch = 300 + v * 10;
                    let p = (self.pitch / 10).min(99);
                    self.say(&format!("CW{:02};", p));
                }
            }
            "NB" => self.say(&format!("NB{};", flag(&arg[1..]))),
            "NR" => self.nr = flag(&arg[1..]) == '1',
            "BC" => {
                self.notch = flag(&arg[1..]) == '1';
                // The K3's display answer: 8 characters, an icon byte, then NR and notch
                let f = 0x80 | (self.nr as u8) << 2 | (self.notch as u8) << 1;
                self.out.extend(b"DS        \x80");
                self.out.push_back(f);
                self.out.push_back(b';');
            }
            "CO" if arg.starts_with("02") && arg.len() > 2 => {
                self.apf = arg.ends_with('1');
                // The K3's icon answer: five bytes of flags, APF is bit 5 of the third
                let c = 0x80 | (self.apf as u8) << 5;
                self.out.extend([b'I', b'C', 0x80, 0x80, c, 0x80, 0x80, b';']);
            }
            "LK" => {
                let f = flag(arg);
                self.say(&format!("LK{};LK${};", f, f));
            }
            "GT" => {
                let slow = matches!(arg.as_bytes().get(1), Some(b'3' | b'6'));
                self.say(if slow { "GT004;" } else { "GT002;" });
            }
            "PA" => {
                self.front_end.pre = arg[1..].parse().ok();
                self.say(&format!("PA{};", flag(&arg[1..])));
                self.say_front_end();
            }
            "RA" => {
                self.front_end.att = arg[1..].parse().ok();
                self.say(&format!("RA0{};", flag(&arg[1..])));
                self.say_front_end();
            }
            "VX" => self.say(&format!("VX{};", flag(arg))),
            "KS" => {
                self.wpm = arg.parse().unwrap_or(self.wpm);
                self.say(&format!("KS{};", arg));
            }
            "BI" => self.got_break_in = Some(flag(arg) == '1'),
            "KR" => self.got_keyer = Some(flag(arg) == '1'),
            "KM" if arg.starts_with(CW_MEMORY) => {
                // Before anything is written, it is the radio's own message
                if matches!(self.cw, Cw::Ask { .. }) && self.memory_was.is_none() {
                    self.memory_was = Some(arg[1..].to_string());
                } else {
                    self.got_memory = Some(arg[1..].to_string());
                }
            }
            _ => {}
        }
    }
}

/// Three digits
fn is_level(s: &str) -> bool {
    s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit())
}

/// Commands that are questions: the radio answers these
fn is_question(cmd: &str) -> bool {
    matches!(
        cmd,
        "FA" | "FB" | "MD0" | "MD1" | "VS" | "ST" | "TX" | "SM0" | "RM5" | "RM6" | "SH0" | "IS0" | "KP"
            | "PC" | "BI" | "KM5" | "NB0" | "NR0" | "BC0" | "GT0" | "PA0" | "RA0" | "VX" | "LK" | "KS" | "NA0"
            | "OI" | "IF" | "AC" | "KR" | "EX1105" | "CO02" | "EX1107" | "EX0707" | "EX0812" | "EX0809" | "EX0901" | "EX0605" | "EX010114" | "EX010414" | "EX010313" | "EX010214"
            | "MG" | "PL" | "PR0" | "EX1607" | "EX1608" | "EX1609" | "EX1610" | "EX1611" | "EX1612" | "EX1613" | "EX1614" | "EX010115" | "EX010116" | "EX010215" | "EX010216"
            | "EX010314" | "EX010315" | "EX010415" | "EX010416"
    )
}

impl<P: Read + Write> Read for YaesuLink<P> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let step = self.tune_step();
        self.send(&step)?;
        let step = self.cw_step();
        self.send(&step)?;
        let step = self.let_go_step();
        self.send(&step)?;
        let step = self.key_step();
        self.send(&step)?;
        let step = self.front_end_step();
        self.send(&step)?;
        let step = self.vfo_step();
        self.send(&step)?;
        if self.out.is_empty() {
            let mut tmp = [0u8; 512];
            let n = self.port.read(&mut tmp)?;
            if n > 0 {
                self.last_heard = Instant::now();
                self.rx.extend(tmp[..n].iter().map(|&b| b as char));
                while let Some(i) = self.rx.find(';') {
                    let msg: String = self.rx.drain(..=i).collect();
                    let msg = msg.trim_end_matches(';').trim().to_string();
                    crate::comms::cat_log("  <yaesu", &msg);
                    self.answer(&msg);
                }
                if self.rx.len() > 1024 {
                    self.rx.clear();
                }
            }
            if self.out.is_empty() {
                return Err(Error::from(ErrorKind::TimedOut));
            }
        }
        let n = buf.len().min(self.out.len());
        for (i, b) in self.out.drain(..n).enumerate() {
            buf[i] = b;
        }
        Ok(n)
    }
}

impl<P: Read + Write> Write for YaesuLink<P> {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        let text: String = buf.iter().map(|&b| b as char).collect();
        let mut send = String::new();
        // (spaces count in CW text)
        for c in text.split(';').map(|c| c.trim_matches(['\r', '\n'])).filter(|c| !c.is_empty()) {
            send.push_str(&self.translate(c));
        }
        self.send(&send)?;
        Ok(buf.len())
    }
    fn flush(&mut self) -> Result<()> {
        self.port.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A port that keeps what is written and gives back what it is told to
    #[derive(Default)]
    struct Fake {
        sent: String,
        reply: VecDeque<u8>,
    }
    impl Read for Fake {
        fn read(&mut self, b: &mut [u8]) -> Result<usize> {
            if self.reply.is_empty() {
                return Err(ErrorKind::TimedOut.into());
            }
            let n = b.len().min(self.reply.len());
            self.reply.drain(..n).enumerate().for_each(|(i, x)| b[i] = x);
            Ok(n)
        }
    }
    impl Write for Fake {
        fn write(&mut self, b: &[u8]) -> Result<usize> {
            self.sent.push_str(std::str::from_utf8(b).unwrap());
            Ok(b.len())
        }
        fn flush(&mut self) -> Result<()> {
            Ok(())
        }
    }

    fn sent(l: &mut YaesuLink<Fake>, k3: &str) -> String {
        l.port.sent.clear();
        l.write_all(k3.as_bytes()).unwrap();
        l.port.sent.clone()
    }
    fn heard(l: &mut YaesuLink<Fake>, yaesu: &str) -> String {
        l.port.reply.extend(yaesu.bytes());
        let mut b = [0u8; 512];
        let n = l.read(&mut b).unwrap_or(0);
        b[..n].iter().map(|&c| c as char).collect()
    }
    fn link() -> YaesuLink<Fake> {
        YaesuLink::new(Fake::default(), Model::Ft710)
    }
    fn link_891() -> YaesuLink<Fake> {
        YaesuLink::new(Fake::default(), Model::Ft891)
    }

    /// Click a front end button, answer as the radio stands, and return what is then set
    fn front_end_click(l: &mut YaesuLink<Fake>, clicks: &str, asks: &str, radio: &str) -> String {
        assert_eq!(sent(l, clicks), asks); // asks first
        heard(l, radio);
        l.port.sent.clear();
        while heard(l, "") != "" {}
        l.port.sent.clone()
    }

    #[test]
    fn where_the_transmit_sound_comes_from() {
        let mut l = link(); // FT-710, USB
        assert_eq!(sent(&mut l, "XS;"), "EX010114;");
        assert_eq!(heard(&mut l, "EX0101143;"), "XS1;", "AUTO");
        assert_eq!(heard(&mut l, "EX0101140;"), "XS0;", "MIC");
        assert_eq!(heard(&mut l, "EX0101142;"), "XS2;", "REAR");
        assert_eq!(sent(&mut l, "XS1;"), "", "never changed on the FT-710");
        l.mode = 'C';
        assert_eq!(sent(&mut l, "XS;"), "EX010414;");
        assert_eq!(heard(&mut l, "EX0101140;"), "", "an answer for the mode before");
        l.model = Model::Ft891;
        assert_eq!(sent(&mut l, "XS;"), "EX0809;");
        l.mode = '2';
        assert_eq!(sent(&mut l, "XS1;"), "EX11051;EX1105;");
        assert_eq!(heard(&mut l, "EX11051;"), "XS1;");
        assert_eq!(heard(&mut l, "EX11050;"), "XS0;");
    }

    #[test]
    fn rf_power_passes_both_ways() {
        let mut l = link();
        assert_eq!(sent(&mut l, "K22;PC;K20;"), "PC;", "the K22 / K20 mean nothing here");
        assert_eq!(sent(&mut l, "PC050;PC;"), "PC050;PC;");
        assert_eq!(sent(&mut l, "PC001;"), "PC005;", "5 W is its least");
        assert_eq!(heard(&mut l, "PC050;"), "PC050;");
    }

    #[test]
    fn front_end_buttons_step_from_where_the_radio_is() {
        let mut l = link();
        assert_eq!(sent(&mut l, "FE;"), "PA0;RA0;");
        assert_eq!(heard(&mut l, "PA02;RA00;"), "PA1;RA00;FE20;");
        // Preamp: IPO, AMP1, AMP2, IPO. The attenuator is left alone.
        for (now, next) in [("PA00;", "PA01;PA0;"), ("PA01;", "PA02;PA0;"), ("PA02;", "PA00;PA0;")] {
            assert_eq!(front_end_click(&mut l, "PA+;", "PA0;", now), next);
        }
        // Attenuator: off, 18, 12, 6, off. The preamp is left alone.
        for (now, next) in [("RA00;", "RA03;RA0;"), ("RA03;", "RA02;RA0;"), ("RA02;", "RA01;RA0;"), ("RA01;", "RA00;RA0;")] {
            assert_eq!(front_end_click(&mut l, "RA+;", "RA0;", now), next);
        }
        // Quick clicks are as many steps, on both buttons at once too
        assert_eq!(front_end_click(&mut l, "PA+;PA+;", "PA0;", "PA00;"), "PA02;PA0;");
        assert_eq!(front_end_click(&mut l, "RA+;RA+;RA+;", "RA0;", "RA00;"), "RA01;RA0;");
        assert_eq!(front_end_click(&mut l, "PA+;RA+;", "PA0;RA0;", "PA01;RA02;"), "PA02;PA0;RA01;RA0;");
        // No answer: nothing is set, then or later
        assert_eq!(sent(&mut l, "PA+;RA+;"), "PA0;RA0;");
        l.front_end.since = Some(Instant::now() - Duration::from_secs(2));
        l.port.sent.clear();
        heard(&mut l, "");
        heard(&mut l, "PA00;RA00;");
        heard(&mut l, "");
        assert_eq!(l.port.sent, "");
        // FT-891: one preamp, one attenuator step
        let mut l = link_891();
        assert_eq!(front_end_click(&mut l, "PA+;", "PA0;", "PA01;"), "PA00;PA0;");
        assert_eq!(front_end_click(&mut l, "RA+;", "RA0;", "RA00;"), "RA01;RA0;");
        assert_eq!(front_end_click(&mut l, "RA+;", "RA0;", "RA01;"), "RA00;RA0;");
        assert_eq!([0, 1, 2].map(|p| preamp_name(Model::Ft710, p)), ["IPO", "AMP1", "AMP2"]);
        assert_eq!([0, 1, 2, 3].map(|a| attenuator_name(Model::Ft710, a)), ["ATT OFF", "ATT6", "ATT12", "ATT18"]);
        assert_eq!((preamp_name(Model::Ft891, 1), attenuator_name(Model::Ft891, 1)), ("AMP", "ATT12"));
    }

    /// A radio that takes `lag` to swap or copy its VFOs, polled as the app does. Returns every
    /// frequency and mode the app was told after the click.
    fn vfo_click(l: &mut YaesuLink<Fake>, click: &str, lag: u64, mut v: [i64; 2], mut m: [char; 2]) -> Vec<String> {
        let ft891 = l.model == Model::Ft891;
        let mut told = String::new();
        let mut due: Option<(Instant, String)> = None;
        let start = Instant::now();
        let mut polls = 0;
        l.port.sent.clear();
        l.write_all(format!("FA;FB;{};FA;FB;", click).as_bytes()).unwrap();
        while start.elapsed() < Duration::from_millis(1500) {
            if start.elapsed().as_millis() / 100 > polls {
                polls += 1;
                l.write_all(b"FA;FB;MD;MD$;").unwrap();
            }
            if let Some((_, c)) = due.take_if(|(t, _)| Instant::now() >= *t) {
                if c == "SV" {
                    v.swap(0, 1);
                    m.swap(0, 1);
                } else {
                    (v[1], m[1]) = (v[0], m[0]);
                }
            }
            for c in std::mem::take(&mut l.port.sent).split(';') {
                let r = match c {
                    "FA" => format!("FA{:09};", v[0]),
                    "FB" => format!("FB{:09};", v[1]),
                    "MD0" => format!("MD0{};", m[0]),
                    "MD1" if !ft891 => format!("MD1{};", m[1]),
                    "OI" if ft891 => format!("OI000{:09}+000000{}0000;", v[1], m[1]),
                    "SV" | "AB" => {
                        due = Some((Instant::now() + Duration::from_millis(lag), c.into()));
                        continue;
                    }
                    "" => continue,
                    _ => "?;".into(),
                };
                l.port.reply.extend(r.bytes());
            }
            told += &heard(l, "");
            std::thread::sleep(Duration::from_millis(2));
        }
        told.split(';').filter(|s| !s.is_empty()).map(String::from).collect()
    }

    #[test]
    fn vfo_buttons_never_show_the_old_state_again() {
        for mut l in [link(), link_891()] {
            for (lag, click) in [(0, "SWT11"), (300, "SWT11"), (300, "SWT13")] {
                heard(&mut l, "FA014074000;FB007030000;MD02;");
                l.mode_b = Some(3);
                let told = vfo_click(&mut l, click, lag, [14_074_000, 7_030_000], ['2', '3']);
                let want = if click == "SWT11" {
                    ["FA00007030000", "FB00014074000", "BN03", "BN$05", "MD3", "MD$2"]
                } else {
                    ["FA00014074000", "FB00014074000", "BN05", "BN$05", "MD2", "MD$2"]
                };
                // Told at once, and nothing else after it
                assert!(told.iter().all(|s| want.contains(&s.as_str())), "{} {}: {:?}", click, lag, told);
                assert!(told[..4].iter().any(|s| s == want[1]), "{:?}", told);
                assert!(l.vfos.is_none());
            }
        }
    }

    /// A radio (FT-710) that swaps by turning its sides over: FA and FB stay as they are
    #[derive(Clone)]
    struct Sides {
        fa: i64,
        fb: i64,
        vs: char,
        main: char,
        sub: char,
    }

    impl Sides {
        fn turn(&mut self) {
            self.vs = if self.vs == '0' { '1' } else { '0' };
            std::mem::swap(&mut self.main, &mut self.sub);
        }
        /// Run for `ms`, polled as the app does it; what the app was told
        fn run(&mut self, l: &mut YaesuLink<Fake>, ms: u64, lag: u64) -> Vec<String> {
            let (start, mut told, mut polls, mut due) = (Instant::now(), String::new(), 0, None);
            while start.elapsed() < Duration::from_millis(ms) {
                if start.elapsed().as_millis() / 100 >= polls {
                    polls += 1;
                    l.write_all(b"FA;FB;MD;MD$;FR;").unwrap();
                }
                if due.is_some_and(|t| Instant::now() >= t) {
                    due = None;
                    self.turn();
                }
                for c in std::mem::take(&mut l.port.sent).split(';') {
                    let r = match (c, c.len()) {
                        ("FA", _) => format!("FA{:09};", self.fa),
                        ("FB", _) => format!("FB{:09};", self.fb),
                        ("VS", _) => format!("VS{};", self.vs),
                        ("MD0", _) => format!("MD0{};", self.main),
                        ("MD1", _) => format!("MD1{};", self.sub),
                        ("SV", _) => {
                            due = Some(Instant::now() + Duration::from_millis(lag));
                            continue;
                        }
                        (_, 11) if c.starts_with("FA") => {
                            self.fa = c[2..].parse().unwrap();
                            continue;
                        }
                        (_, 11) if c.starts_with("FB") => {
                            self.fb = c[2..].parse().unwrap();
                            continue;
                        }
                        (_, 4) if c.starts_with("MD1") => {
                            self.sub = c.chars().nth(3).unwrap();
                            continue;
                        }
                        ("", _) => continue,
                        _ => panic!("sent {}", c),
                    };
                    l.port.reply.extend(r.bytes());
                }
                told += &heard(l, "");
                std::thread::sleep(Duration::from_millis(2));
            }
            told.split(';').filter(|s| !s.is_empty()).map(String::from).collect()
        }
    }

    #[test]
    fn ft710_turns_its_sides_over() {
        let last = |told: &[String], p: &str| {
            let is = |s: &&String| s.starts_with(p) && s[p.len()..].bytes().all(|b| b.is_ascii_digit());
            told.iter().filter(is).next_back().unwrap()[p.len()..].parse::<i64>().unwrap()
        };
        let (x, y) = (14_074_000, 7_030_000);
        let mut l = link();
        let mut r = Sides { fa: x, fb: y, vs: '0', main: '2', sub: '3' };
        let told = r.run(&mut l, 300, 0);
        assert_eq!((last(&told, "FA"), last(&told, "FB")), (x, y));
        // A/B here, again and again: told at once, and never the old state after it
        for (i, lag) in [0u64, 300, 300, 0].into_iter().enumerate() {
            let (a, b, ma, mb) = if i % 2 == 0 { (y, x, "MD3", "MD$2") } else { (x, y, "MD2", "MD$3") };
            l.write_all(b"SWT11;FA;FB;").unwrap();
            let told = r.run(&mut l, 1300, lag);
            for s in &told {
                let want = [format!("FA{:011}", a), format!("FB{:011}", b), ma.into(), mb.into(), "FR0".into()];
                assert!(s.starts_with("BN") || want.contains(s), "{} {}: {:?}", i, lag, told);
            }
            assert_eq!((last(&told, "FA"), last(&told, "FB")), (a, b));
        }
        // Tuning straight after A/B goes to the one now in use
        l.write_all(b"SWT11;").unwrap();
        l.write_all(b"FA00007040000;FA;").unwrap();
        let told = r.run(&mut l, 1500, 0);
        assert_eq!((r.fa, r.fb), (x, 7_040_000));
        assert_eq!((last(&told, "FA"), last(&told, "FB")), (7_040_000, x));
        // The radio's own button
        r.turn();
        let told = r.run(&mut l, 1500, 0);
        assert_eq!((last(&told, "FA"), last(&told, "FB"), last(&told, "MD")), (x, 7_040_000, 2));
        r.turn();
        let told = r.run(&mut l, 1500, 0);
        assert_eq!((last(&told, "FA"), last(&told, "FB"), last(&told, "MD")), (7_040_000, x, 3));
        // A>B: the one in use onto the other
        l.write_all(b"SWT13;").unwrap();
        let told = r.run(&mut l, 1300, 0);
        assert_eq!((r.fa, r.fb, r.main, r.sub), (7_040_000, 7_040_000, '3', '3'));
        assert_eq!(last(&told, "FB"), 7_040_000);
        // The wheel on each card
        assert_eq!(sent(&mut l, "UP3;"), "FB007040050;");
        assert_eq!(sent(&mut l, "DNB3;"), "FA007039950;");
        // Started with the sides turned already
        let mut l = link();
        let mut r = Sides { fa: x, fb: y, vs: '1', main: '3', sub: '2' };
        let told = r.run(&mut l, 1500, 0);
        assert_eq!((last(&told, "FA"), last(&told, "FB")), (y, x));
    }

    #[test]
    fn vfo_button_the_radio_did_not_follow() {
        // (locked, say) The app goes back to what the radio has
        let mut l = link();
        heard(&mut l, "FA014074000;FB007030000;MD02;");
        let told = vfo_click(&mut l, "SWT11", 60_000, [14_074_000, 7_030_000], ['2', '3']);
        assert!(told.iter().any(|s| s == "FA00007030000"));
        assert_eq!(told.iter().rfind(|s| s.starts_with("FA")).unwrap(), "FA00014074000");
        assert_eq!(told.iter().rfind(|s| s.starts_with("MD") && !s.contains('$')).unwrap(), "MD2");
    }

    #[test]
    fn ft891_differences() {
        let mut l = link_891();
        // No VS; VFO B's mode from OI
        assert_eq!(sent(&mut l, "FR;FT;MD$;FR1;MD$3;"), "ST;OI;");
        assert_eq!(heard(&mut l, "ST1;OI000007030000+000000301000;"), "FR0;");
        assert_eq!(heard(&mut l, ""), "FT1;MD$3;");
        // Width: NAR with it, on / off digit, and the default when off
        assert_eq!(sent(&mut l, "BW;"), "NA0;SH0;");
        assert_eq!(heard(&mut l, "MD02;NA00;SH0114;IS01+0200;"), "MD2;BW0240;IS 1700;");
        assert_eq!(sent(&mut l, "BW0270;BW0150;IS 1500;IS 1400;"), "NA00;SH0117;NA01;SH0107;IS00+0000;IS01-0100;");
        assert_eq!(sent(&mut l, "IS 9999;"), "IS00+0000;");
        assert_eq!(heard(&mut l, "NA01;SH0014;IS00+0200;"), "BW0150;IS 1500;");
        // As in Yaesu's older CAT book, without that digit
        assert_eq!(heard(&mut l, "SH014;IS0-0200;"), "BW0240;IS 1300;");
        assert_eq!(sent(&mut l, "BW0270;"), "NA00;SH017;");
        assert_eq!(heard(&mut l, "MD03;"), "MD3;");
        assert_eq!(sent(&mut l, "SWT42;"), "ZI;");
        assert_eq!(heard(&mut l, "RM5205;RM6052;"), "PO1000;SW015;");
    }

    #[test]
    fn ft891_cw_and_tune() {
        let (mut l, mut log, mut over) = (link_891(), vec![], Instant::now());
        heard(&mut l, "MD03;");
        l.write_all(b"KY CQ CQ DE WR9R;").unwrap();
        keyer(&mut l, 1300, &mut log, &mut over, true);
        assert_eq!(log, ["KR1", "KM5CQ CQ DE WR9R}", "KYA"]);
        l.write_all("KY \u{4};".as_bytes()).unwrap();
        keyer(&mut l, 50, &mut log, &mut over, true);
        assert!(log.last().unwrap() == "TX0" && !log.iter().any(|c| c == "TX1"));
        // The radio's own message, break-in and keyer settings go back
        l.cw = Cw::Idle;
        l.cw_last = Instant::now() - CW_IDLE;
        log.clear();
        keyer(&mut l, 50, &mut log, &mut over, true);
        assert_eq!(log, ["KM5MY OWN MESSAGE", "KR0"]);
        // Long text leaves room for the end mark
        over = Instant::now();
        l.write_all(format!("KY {};", "E".repeat(60)).as_bytes()).unwrap();
        keyer(&mut l, 900, &mut log, &mut over, true);
        assert!(log.contains(&format!("KM5{}}}", "E".repeat(49))), "{:?}", log);
        let (mut l, mut r) = (link_891(), radio(false));
        l.write_all(b"SWH16;").unwrap();
        r.run(&mut l, 1600);
        assert!(r.tx && r.keyed == [('3', 10), ('9', 10)], "{:?}", r.keyed);
        l.write_all(b"RX;").unwrap();
        r.run(&mut l, 700);
        assert!(!r.tx && (r.mode, r.watts) == ('2', 100));
    }

    #[test]
    fn frequency_band_and_mode() {
        let mut l = link();
        assert_eq!(sent(&mut l, "FA00014074000;FA;"), "FA014074000;FA;");
        assert_eq!(heard(&mut l, "FA007074000;"), "FA00007074000;");
        assert_eq!(sent(&mut l, "BN;"), ""); // answered here, from the frequency
        assert_eq!(heard(&mut l, ""), "BN03;");
        assert_eq!(sent(&mut l, "BN05;"), "BS05;");
        assert_eq!(sent(&mut l, "MD6;MD;MD$1;"), "MD0C;MD0;MD11;");
        assert_eq!(heard(&mut l, "MD08;MD13;"), "MD9;MD$3;");
        assert_eq!(sent(&mut l, "UP3;"), "FA007074050;");
    }

    #[test]
    fn only_tx_and_tune_can_transmit() {
        let mut l = link();
        // TX; asks on a Yaesu and transmits on a K3: they must never be mixed up
        assert_eq!(sent(&mut l, "TQ;"), "TX;");
        assert_eq!(sent(&mut l, "TX;"), "TX1;");
        assert_eq!(sent(&mut l, "RX;"), "TX0;");
        assert_eq!(heard(&mut l, "TX2;TX0;"), "TQ1;TQ0;");
        for c in [
            "TT0;FB;FT;FR;LK;LK$;KS;", "AN;GT;PA;RA;BW;IS;CW;VX;NB;IC;", "K31;DS;K30;", "TM0;", "TB;",
            "FA;FB;BN;MD;LK;LK$;KS;TQ;", "BG;SW;PO;", "KY CQ TEST;KY;", "SWT42;", // (text waits to be gathered) "#SPN;#MFA 00014074000;",
            "MN015;MP000;MN053;UP;UP;UP;MN255;", "SB1;SB;", "SWH11;", "BW0270;IS 1500;",
        ] {
            let s = sent(&mut l, c);
            assert!(!s.contains("TX1") && !s.contains("AC"), "{} -> {}", c, s);
            assert!(!s.contains("KY") && !s.contains("KM"), "{} -> {}", c, s);
        }
    }

    #[test]
    fn ft891_sideband_is_its_menu() {
        let mut l = link_891();
        assert_eq!(heard(&mut l, "FA007200000;FB014200000;EX11072;MD02;"), "FA00007200000;FB00014200000;MD1;MD1;");
        assert_eq!(heard(&mut l, "OI000014200000+00000010000;"), "MD$2;");
        // What AUTO gives already needs no menu
        assert_eq!(sent(&mut l, "MD1;MD;"), "MD01;MD0;EX1107;");
        // USB on 40 m, and what the radio then says
        assert_eq!(sent(&mut l, "MD2;MD;"), "EX11070;MD02;EX1107;MD0;EX1107;");
        assert_eq!(heard(&mut l, "EX11070;MD01;EX11070;"), "MD2;");
        // and back: AUTO, not LSB for all bands
        assert_eq!(sent(&mut l, "MD1;"), "EX11072;MD01;EX1107;");
        assert_eq!(heard(&mut l, "EX11072;MD02;"), "MD1;");
        // The other sideband is for this band only
        assert_eq!(sent(&mut l, "MD2;"), "EX11070;MD02;EX1107;");
        assert_eq!(heard(&mut l, "EX11070;FA003800000;"), "FA00003800000;");
        assert_eq!(sent(&mut l, "MD;"), "EX11072;MD0;EX1107;");
        assert_eq!(heard(&mut l, "MD02;EX11072;"), "MD1;");
        assert_eq!(sent(&mut l, "MD;"), "MD0;EX1107;");
        // Band and sideband chosen together, the frequency still the old band's
        assert_eq!(sent(&mut l, "BN05;MD2;"), "BS05;MD02;"); // USB on 20 m is AUTO
        assert_eq!(heard(&mut l, "FA014200000;MD02;"), "FA00014200000;MD2;");
        assert_eq!(sent(&mut l, "BN03;MD2;MD;"), "BS03;EX11070;MD02;EX1107;MD0;EX1107;");
        assert_eq!(heard(&mut l, "FA007200000;MD02;EX11070;"), "FA00007200000;MD2;");
        assert_eq!(sent(&mut l, "MD;"), "MD0;EX1107;");
        // By the band buttons too: AUTO as soon as the radio is there
        assert_eq!(sent(&mut l, "BN01;MD;"), "BS01;MD0;EX1107;");
        heard(&mut l, "FA003800000;MD02;EX11070;");
        assert_eq!(sent(&mut l, "MD;"), "EX11072;MD0;EX1107;");
        heard(&mut l, "FA007200000;MD02;EX11072;");
        // Set to LSB at the radio itself: shown, and left alone
        let mut l = link_891();
        assert_eq!(heard(&mut l, "FA014200000;MD02;EX11071;"), "FA00014200000;MD2;MD1;");
        assert_eq!(sent(&mut l, "MD1;MD;"), "MD01;MD0;EX1107;");
        // CW and DATA have their own menus, USB and LSB only
        assert_eq!(heard(&mut l, "FA007030000;MD03;EX07070;"), "FA00007030000;MD3;");
        assert_eq!(sent(&mut l, "MD3;MD;"), "MD03;MD0;EX0707;");
        assert_eq!(sent(&mut l, "MD7;"), "EX07071;MD07;EX0707;");
        assert_eq!(heard(&mut l, "MD03;EX07071;"), "MD7;");
        assert_eq!(heard(&mut l, "FA014030000;"), "FA00014030000;");
        assert_eq!(sent(&mut l, "MD;"), "MD0;EX0707;");
        assert_eq!(sent(&mut l, "MD3;"), "EX07070;MD03;EX0707;");
        assert_eq!(heard(&mut l, "MD07;EX07070;"), "MD3;");
        assert_eq!(heard(&mut l, "MD0C;EX08121;"), "MD6;MD9;");
        assert_eq!(sent(&mut l, "MD6;"), "EX08120;MD0C;EX0812;");
        assert_eq!(heard(&mut l, "MD08;EX08120;"), "MD6;");
        // AM has none, nor has the FT-710
        assert_eq!(sent(&mut l, "MD5;MD;"), "MD05;MD0;");
        assert_eq!(sent(&mut link(), "MD1;MD;"), "MD01;MD0;");
    }

    #[test]
    fn apf_in_cw() {
        for mut l in [link(), link_891()] {
            heard(&mut l, "MD02;");
            assert_eq!(sent(&mut l, "SWT20;IC;"), ""); // not in SSB
            heard(&mut l, "MD03;");
            assert_eq!(sent(&mut l, "SWT20;IC;"), "CO020001;CO02;");
            assert_eq!(heard(&mut l, "CO020001;"), "IC\u{80}\u{80}\u{a0}\u{80}\u{80};");
            assert_eq!(sent(&mut l, "SWT20;"), "CO020000;");
            assert_eq!(heard(&mut l, "CO020000;"), "IC\u{80}\u{80}\u{80}\u{80}\u{80};");
            // Turned on at the radio: the next click turns it off
            heard(&mut l, "CO020001;");
            assert_eq!(sent(&mut l, "SWT20;"), "CO020000;");
        }
    }

    #[test]
    fn ptt_by_cat_is_seen_through() {
        // A radio that misses the first `deaf` TX1; `jack`: a SignaLink keys it meanwhile
        let run = |l: &mut YaesuLink<Fake>, mut deaf: usize, jack: bool, ms: u64| {
            let (mut cat, mut keyed, start) = (false, 0, Instant::now());
            while start.elapsed() < Duration::from_millis(ms) {
                for c in std::mem::take(&mut l.port.sent).split(';') {
                    match c {
                        "TX1" => {
                            keyed += 1;
                            cat |= deaf == 0;
                            deaf = deaf.saturating_sub(1);
                        }
                        "TX0" => cat = false,
                        "TX" => l.port.reply.extend(if cat { *b"TX1;" } else if jack { *b"TX2;" } else { *b"TX0;" }),
                        _ => {}
                    }
                }
                heard(l, "");
                std::thread::sleep(Duration::from_millis(3));
            }
            (cat, keyed)
        };
        for mut l in [link(), link_891()] {
            // Taken at once: sent once
            l.write_all(b"TX;").unwrap();
            assert_eq!(run(&mut l, 0, true, 500), (true, 1));
            // Back to receive at the radio itself: not keyed again
            assert_eq!(run(&mut l, 9, false, 500), (false, 0));
            l.write_all(b"RX;").unwrap();
            assert_eq!(run(&mut l, 0, false, 300), (false, 0));
            // Missed
            l.write_all(b"TX;").unwrap();
            assert_eq!(run(&mut l, 2, false, 900), (true, 3));
            l.write_all(b"RX;").unwrap();
            assert_eq!(run(&mut l, 0, false, 400), (false, 0));
            // A SignaLink was first: left alone, and keyed by CAT the moment it lets go
            l.write_all(b"TX;").unwrap();
            assert_eq!(run(&mut l, 1, true, 700), (false, 1));
            assert_eq!(run(&mut l, 0, false, 100), (true, 1));
            l.write_all(b"RX;").unwrap();
            assert_eq!(run(&mut l, 0, true, 400), (false, 0));
        }
    }

    #[test]
    fn sound_levels() {
        // FT-710: the USB input's gain, or the rear jack's when the menu says so
        let mut l = link();
        l.mode = '2';
        assert_eq!(sent(&mut l, "TL;"), "MG;EX010115;PL;");
        assert_eq!(heard(&mut l, "MG045;EX010115050;"), "MG045;XL050;");
        assert_eq!(heard(&mut l, "EX010415033;"), "", "another mode's");
        assert_eq!(sent(&mut l, "MG046;XL051;CP020;"), "MG046;EX010115051;PL020;");
        heard(&mut l, "EX0101142;");
        assert_eq!(sent(&mut l, "XL052;"), "EX010116052;");
        l.mode = 'C';
        l.sound = Some('3');
        assert_eq!(sent(&mut l, "XL150;"), "EX010415100;");
        // Its PROC LEVEL is one control, off at 0: PR (1 = OFF there) is not touched
        assert_eq!(heard(&mut l, "PL020;"), "XP0201;");
        assert_eq!(sent(&mut l, "CP025;XP1;TL;"), "PL025;PL020;MG;EX010415;PL;", "(the app does not send both)");
        assert_eq!(sent(&mut l, "XP0;TL;"), "PL000;MG;EX010415;PL;");
        assert_eq!(heard(&mut l, "PL000;"), "XP0200;", "the level it had");
        l.proc_off = Some(Instant::now() - Duration::from_secs(1));
        assert_eq!(sent(&mut l, "TL;"), "MG;EX010415;PL;");
        assert_eq!(sent(&mut l, "XP1;"), "PL020;");
        assert_eq!(heard(&mut l, "PR01;PL020;"), "XP0201;");
        // One that does not take 000: by its switch, once
        sent(&mut l, "XP0;");
        heard(&mut l, "PL020;");
        l.proc_off = Some(Instant::now() - Duration::from_secs(1));
        assert_eq!(sent(&mut l, "TL;TL;"), "PR01;MG;EX010415;PL;MG;EX010415;PL;");
        // FT-891: a menu for each kind of mode; no such thing in CW
        let mut l = link_891();
        for (m, menu, mic) in [('1', "EX1611", "EX1607"), ('C', "EX1614", "EX1610"), ('4', "EX1613", "EX1609"), ('5', "EX1612", "EX1608")] {
            l.mode = m;
            assert_eq!(sent(&mut l, "XL007;MG008;MG;"), format!("{menu}007;{mic}008;{mic};"));
            assert_eq!(heard(&mut l, &format!("{mic}008;{menu}007;")), "MG008;XL007;");
        }
        l.mode = '3';
        assert_eq!(sent(&mut l, "TL;XL007;"), "MG;PL;PR0;");
        assert_eq!(sent(&mut l, "XP1;XP0;"), "PR01;PR0;PR00;PR0;");
        assert_eq!(heard(&mut l, "PR01;PL100;PR00;"), "XP1001;XP1000;");
    }

    #[test]
    fn a_missed_key_up_is_sent_again() {
        // `cat`: keyed by CAT; the radio misses the first `deaf` TX0
        let run = |l: &mut YaesuLink<Fake>, cat: &mut bool, mut deaf: usize, jack: bool, ms: u64| {
            let (mut ups, start) = (0, Instant::now());
            while start.elapsed() < Duration::from_millis(ms) {
                for c in std::mem::take(&mut l.port.sent).split(';') {
                    match c {
                        "TX1" => *cat = true,
                        "TX0" => {
                            ups += 1;
                            *cat &= deaf > 0;
                            deaf = deaf.saturating_sub(1);
                        }
                        "TX" => l.port.reply.extend(if jack { *b"TX2;" } else if *cat { *b"TX1;" } else { *b"TX0;" }),
                        _ => {}
                    }
                }
                heard(l, "");
                std::thread::sleep(Duration::from_millis(3));
            }
            ups
        };
        for mut l in [link(), link_891()] {
            let mut cat = false;
            for (deaf, jack, want) in [(0, false, 1), (3, false, 4), (12, false, 13), (0, true, 1)] {
                l.write_all(b"TX;").unwrap();
                assert_eq!(run(&mut l, &mut cat, 0, false, 300), 0);
                assert!(cat);
                l.write_all(b"RX;").unwrap();
                assert_eq!(run(&mut l, &mut cat, deaf, jack, 2500), want, "{deaf} {jack}");
                assert!(!cat);
            }
            // Keyed again before that was settled: left alone
            l.write_all(b"RX;").unwrap();
            l.write_all(b"TX;").unwrap();
            assert_eq!(run(&mut l, &mut cat, 0, false, 600), 1);
            assert!(cat);
        }
    }

    #[test]
    fn split_and_vfos() {
        let mut l = link();
        assert_eq!(sent(&mut l, "FR0;FT1;FR;FT;"), "VS0;ST1;VS;ST;");
        assert_eq!(heard(&mut l, "VS0;ST1;"), "FR0;FT1;");
        assert_eq!(sent(&mut l, "FR1;FT1;"), "VS1;ST0;"); // all on VFO B: not split
        assert_eq!(heard(&mut l, "VS1;ST0;"), "FR1;FT1;");
        assert_eq!(sent(&mut l, "SWH13;"), "ST1;");
        assert_eq!(sent(&mut l, "SWT11;SWT13;"), "SV;AB;");
    }

    #[test]
    fn filter_width_and_shift() {
        let mut l = link();
        assert_eq!(heard(&mut l, "MD02;SH0013;"), "MD2;BW0240;"); // as on WR9R's radio
        assert_eq!(heard(&mut l, "MD02;SH0014;IS00+0000;"), "MD2;BW0245;IS 1500;");
        assert_eq!(sent(&mut l, "BW0270;IS 1700;"), "SH0017;IS00+0200;");
        // A double click on the filter centres it
        assert_eq!(sent(&mut l, "IS 9999;"), "IS00+0000;");
        assert_eq!(heard(&mut l, "SH0017;IS00-0300;"), "BW0270;IS 1200;");
        // A small step always moves to the next width, never sticks
        assert_eq!(sent(&mut l, "BW0275;"), "SH0018;");
        assert_eq!(sent(&mut l, "BW0275;"), "SH0017;");
        assert_eq!(heard(&mut l, "MD03;KP30;SH0010;IS00+0000;"), "MD3;CW60;BW0050;IS 0600;");
        assert_eq!(sent(&mut l, "IS 9999;"), "IS00+0000;");
    }

    #[test]
    fn meters_and_switches() {
        let mut l = link();
        assert_eq!(heard(&mut l, "SM0130;"), "BG09;");
        assert_eq!(heard(&mut l, "SM0172;"), "BG13;"); // S9+20
        assert_eq!(heard(&mut l, "RM5205000;RM6052000;"), "PO1000;SW015;");
        assert_eq!(sent(&mut l, "K31;DS;K30;"), "NR0;BC0;");
        assert_eq!(heard(&mut l, "NR01;BC00;"), "DS        \u{80}\u{84};");
        assert_eq!(sent(&mut l, "SWT34;"), "NR00;");
        assert_eq!(heard(&mut l, "?;"), "");
    }

    #[test]
    fn counts_unanswered_questions() {
        let mut l = link();
        sent(&mut l, "FA;FB;FA00014000000;");
        assert_eq!(l.waiting(), 2);
        heard(&mut l, "FA014000000;");
        assert_eq!(l.waiting(), 1);
    }

    /// A pretend radio: takes settings, answers questions, and makes power or not
    struct Radio {
        mode: char,
        watts: u32,
        tx: bool,
        cw_carrier: bool,
        /// (mode, watts) each time it was keyed
        keyed: Vec<(char, u32)>,
        deaf: bool,
    }
    impl Radio {
        fn run(&mut self, l: &mut YaesuLink<Fake>, ms: u64) {
            let end = Instant::now() + Duration::from_millis(ms);
            while Instant::now() < end {
                let mut b = [0u8; 512];
                let _ = l.read(&mut b);
                for c in std::mem::take(&mut l.port.sent).split(';') {
                    let mut r = String::new();
                    match c {
                        "MD0" => r = format!("MD0{};", self.mode),
                        "PC" => r = format!("PC{:03};", self.watts),
                        "RM5" => {
                            let po = self.tx && (matches!(self.mode, '6' | '9') || self.cw_carrier);
                            r = format!("RM5{}000;", if po { "044" } else { "000" });
                        }
                        "TX1" => {
                            self.tx = true;
                            self.keyed.push((self.mode, self.watts));
                        }
                        "TX0" => self.tx = false,
                        // Settings are refused while transmitting, or when deaf
                        _ if self.tx || self.deaf => {}
                        _ if c.starts_with("MD0") => self.mode = c.chars().nth(3).unwrap(),
                        _ if c.starts_with("PC") => self.watts = c[2..].parse().unwrap(),
                        _ => {}
                    }
                    l.port.reply.extend(r.bytes());
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
    fn radio(cw_carrier: bool) -> Radio {
        Radio { mode: '2', watts: 100, tx: false, cw_carrier, keyed: vec![], deaf: false }
    }

    #[test]
    fn tune_in_cw_and_back() {
        let (mut l, mut r) = (link(), radio(true));
        l.write_all(b"SWH16;").unwrap();
        r.run(&mut l, 1000);
        assert!(r.tx && r.keyed == [('3', 10)]);
        l.write_all(b"RX;").unwrap();
        r.run(&mut l, 700);
        assert!(!r.tx && (r.mode, r.watts) == ('2', 100) && l.tune == Tune::Off);
    }

    #[test]
    fn tune_goes_to_rtty_when_cw_gives_nothing() {
        let (mut l, mut r) = (link(), radio(false));
        l.write_all(b"SWH16;").unwrap();
        r.run(&mut l, 1600);
        assert!(r.tx && r.keyed == [('3', 10), ('6', 10)], "{:?}", r.keyed);
        l.write_all(b"RX;").unwrap();
        r.run(&mut l, 700);
        assert!(!r.tx && (r.mode, r.watts) == ('2', 100));
        // An answer from just before keying does not read as "stopped"
        l.tune = Tune::On { since: Instant::now(), checked: false };
        assert_eq!(heard(&mut l, "TX0;"), "TQ1;");
        l.tune = Tune::Off;
        // It remembers: straight to RTTY next time
        l.write_all(b"SWH16;").unwrap();
        r.run(&mut l, 500);
        assert_eq!(r.keyed.last(), Some(&('6', 10)));
        assert_eq!(r.keyed.len(), 3);
        // A second press always unkeys
        l.write_all(b"SWH16;").unwrap();
        r.run(&mut l, 700);
        assert!(!r.tx && (r.mode, r.watts) == ('2', 100));
    }

    #[test]
    fn tune_never_keys_at_full_power() {
        // A radio that ignores the power setting is never keyed
        let (mut l, mut r) = (link(), radio(true));
        r.deaf = true;
        l.write_all(b"SWH16;").unwrap();
        r.run(&mut l, 2500);
        assert!(r.keyed.is_empty());
        // Stopped before it was keyed: it stays unkeyed, and is put back
        let (mut l, mut r) = (link(), radio(true));
        l.write_all(b"SWH16;").unwrap();
        l.write_all(b"RX;").unwrap();
        r.run(&mut l, 700);
        assert!(r.keyed.is_empty() && (r.mode, r.watts) == ('2', 100));
        // Already lower than 10 W: not raised
        let (mut l, mut r) = (link(), radio(true));
        r.watts = 5;
        l.write_all(b"SWH16;").unwrap();
        r.run(&mut l, 700);
        assert_eq!(r.keyed, [('3', 5)]);
    }

    /// Run the link against a keyer that plays what is in its memory
    /// and takes `STORE` to store it, ignoring a play meanwhile
    fn keyer(l: &mut YaesuLink<Fake>, ms: u64, log: &mut Vec<String>, over: &mut Instant, break_in: bool) {
        const STORE: Duration = Duration::from_millis(220);
        let mut stored = Instant::now();
        let end = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < end {
            let _ = l.read(&mut [0u8; 512]);
            for c in std::mem::take(&mut l.port.sent).split(';').filter(|c| !c.is_empty()) {
                let playing = Instant::now() < *over;
                let r = match c {
                    "TX" => format!("TX{};", if playing { 2 } else { 0 }),
                    "KR" => "KR0;".into(),
                    "BI" => format!("BI{};", break_in as u8),
                    "KS" => "KS060;".into(),
                    "KM5" => {
                        let new = log.iter().rev().find(|c| c.starts_with("KM5")).filter(|_| Instant::now() >= stored);
                        format!("{};", new.map_or("KM5MY OWN MESSAGE", |s| s.as_str()))
                    }
                    _ => {
                        if c.starts_with("KM5") {
                            if log.last().is_some_and(|l| l == c) {
                                continue; // sent again while storing
                            }
                            stored = Instant::now() + STORE;
                        }
                        if c == "KY05" || c == "KYA" {
                            assert!(Instant::now() >= stored, "played before it was stored");
                            assert!(!playing, "played over the last one");
                            let text = log.iter().rev().find(|c| c.starts_with("KM5")).unwrap();
                            *over = Instant::now() + Duration::from_millis(morse_dots(&text[3..]) as u64 * 20);
                        }
                        if c == "KY00" {
                            *over = Instant::now();
                        }
                        log.push(c.to_string());
                        String::new()
                    }
                };
                l.port.reply.extend(r.bytes());
            }
            std::thread::sleep(Duration::from_millis(4));
        }
    }

    #[test]
    fn cw_text_plays_from_a_memory() {
        let (mut l, mut log, mut over) = (link(), vec![], Instant::now());
        heard(&mut l, "MD03;");
        // In pieces, as the app's keyer hands it over: spaces at the joins must survive
        for p in ["KY CQ CQ DE WR9R ;KY;", "KY WR9R = *;KY;"] {
            l.write_all(p.as_bytes()).unwrap();
        }
        keyer(&mut l, 1500, &mut log, &mut over, true);
        assert_eq!(log, ["KM5CQ CQ DE WR9R WR9R = SK", "KY05"]);
        // Left alone for a while, the radio gets its own message back
        l.cw = Cw::Idle;
        l.cw_last = Instant::now() - CW_IDLE;
        keyer(&mut l, 50, &mut log, &mut over, true);
        assert_eq!(log.last().unwrap(), "KM5MY OWN MESSAGE");
    }

    #[test]
    fn long_cw_goes_in_turn_and_stops_at_once() {
        let (mut l, mut log, mut over) = (link(), vec![], Instant::now());
        heard(&mut l, "MD03;");
        l.write_all(format!("KY {};", "EE ".repeat(34)).as_bytes()).unwrap(); // 102 characters
        keyer(&mut l, 5500, &mut log, &mut over, false);
        let sent: Vec<_> = log.iter().filter(|c| c.starts_with("KM5")).collect();
        assert_eq!(log[0], "BI1"); // break-in was off
        assert!(sent.len() >= 2 && sent.iter().all(|c| c.len() <= 53), "{:?}", sent);
        assert!(sent.iter().all(|c| !c.contains("EEE")), "words kept whole");
        let (mut l, mut log, mut over) = (link(), vec![], Instant::now());
        heard(&mut l, "MD03;");
        l.write_all(format!("KY {};", "PARIS ".repeat(20)).as_bytes()).unwrap();
        keyer(&mut l, 1300, &mut log, &mut over, true);
        l.write_all("KY \u{4};".as_bytes()).unwrap();
        keyer(&mut l, 800, &mut log, &mut over, true);
        assert_eq!(log[log.len() - 2..], ["KY00", "TX0"]);
        assert_eq!(log.iter().filter(|c| *c == "KY05").count(), 1);
        assert!(!log.iter().any(|c| c == "TX1"), "TX1 in CW sends a carrier");
    }

    #[test]
    fn no_cw_outside_cw_modes() {
        let (mut l, mut log, mut over) = (link(), vec![], Instant::now());
        heard(&mut l, "MD02;");
        l.write_all(b"KY CQ;").unwrap();
        keyer(&mut l, 600, &mut log, &mut over, true);
        assert!(log.is_empty());
        assert_eq!(morse_dots("PARIS "), 50);
    }
}
