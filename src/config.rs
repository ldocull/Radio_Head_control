//! Persistent application configuration (p3_config.json).

use serde::{Deserialize, Serialize};
use std::fs;

pub const CONFIG_FILE: &str = "p3_config.json";
/// Shown in the title bar. APP_VERSION comes from the git release tag (see build.rs).
pub const VERSION: &str = env!("APP_VERSION");

#[derive(Serialize, Deserialize, Clone)]
pub struct AppConfig {
    pub video_source: u32,
    pub comm_port: String,
    pub comm_rate: u32,
    pub stay_on_top: bool,
    pub dark_mode: bool,
    #[serde(default = "default_true")]
    pub show_meters: bool,
    // A P3 panadapter (video capture) is fitted. Without one the video area shows a
    // K3-style LCD display instead, and the P3-only controls are hidden.
    #[serde(default = "default_true")]
    pub p3_present: bool,
    // With a P3: what the bottom deck shows. Unset in older configs, where the
    // show_meters checkbox decides (see deck_view).
    #[serde(default)]
    pub p3_deck: Option<DeckView>,
    // With no panadapter: what fills the window (None polls no meters at all). Unset in
    // older configs, where the LCD shows, with the meters if show_meters is on.
    #[serde(default)]
    pub bare_deck: Option<DeckView>,
    /// The Audio deck, over what the two above say. Apart from them, because a version that
    /// does not know a deck's name could not read its settings file at all.
    #[serde(default)]
    pub pan_audio: bool,
    #[serde(default)]
    pub bare_audio: bool,
    /// The CW skimmer's deck, in the same way
    #[serde(default)]
    pub pan_skim: bool,
    #[serde(default)]
    pub bare_skim: bool,
    /// Seconds of sound the Audio deck shows (scope::SECONDS)
    #[serde(default = "default_audio_secs")]
    pub audio_secs: f32,
    // The classic meter in the upper left corner, whatever the deck shows (None: off)
    #[serde(default)]
    pub classic_meter: Option<ClassicMeter>,
    // Last mic input / speaker count sent to the K3 from this app (None: never sent). The
    // K3 cannot report these over CAT, so this is not necessarily what the radio is set to.
    #[serde(default)]
    pub mic_line_in: Option<bool>,
    #[serde(default)]
    pub two_speakers: Option<bool>,
    #[serde(default)]
    pub cw_decode_enabled: bool,
    // The sound input that carries the radio's received audio, to decode CW from ("" = none:
    // an Elecraft's own decoding is shown then)
    #[serde(default)]
    pub cw_audio_in: String,
    // The radio is at another PC running this program (the base): where, and its password.
    // While on, the radio and panadapter kind below follow the base; remote_was holds this
    // PC's own.
    #[serde(default)]
    pub remote_on: bool,
    #[serde(default)]
    pub remote_host: String,
    #[serde(default = "default_remote_port")]
    pub remote_port: u16,
    #[serde(default)]
    pub remote_password: String,
    // The radio's sound at the remote: the speaker ("" = the PC's default output), its volume
    // (0 to 1) and mute, and an output that feeds WSJT-X and the like ("" = none)
    #[serde(default)]
    pub remote_speaker: String,
    #[serde(default = "default_remote_volume")]
    pub remote_volume: f32,
    #[serde(default)]
    pub remote_mute: bool,
    #[serde(default)]
    pub remote_feed: String,
    // Make a sidetone for CW and TUNE sent from here (the radio's own does not come over)
    #[serde(default = "default_true")]
    pub remote_sidetone: bool,
    /// The spectrum from the base, pictures a second at most: 0 = none, 100 = all it makes
    #[serde(default = "default_remote_spectrum")]
    pub remote_spectrum: u32,
    /// The sound both ways at about this many samples a second (0: as the sound cards run)
    #[serde(default)]
    pub remote_sound_rate: u32,
    // Sending from the remote: the microphone ("" = the PC's default input) and its gain, the
    // input that carries WSJT-X's sound ("" = none), and the space bar as PTT
    #[serde(default)]
    pub remote_mic: String,
    #[serde(default = "default_one")]
    pub remote_mic_gain: f32,
    #[serde(default)]
    pub remote_programs: String,
    #[serde(default)]
    pub remote_space_ptt: bool,
    // How loud the speaker here plays what a program (WSJT-X) is sending, 0 = not at all
    #[serde(default = "default_monitor")]
    pub remote_monitor: f32,
    // The base's N3FJP stands on this PC's localhost, for this program and WSJT-X
    #[serde(default = "default_true")]
    pub remote_logger: bool,
    #[serde(default)]
    pub remote_was: Option<RemoteWas>,
    // This PC's radio is shared with one remote on the home network
    #[serde(default)]
    pub share_enabled: bool,
    #[serde(default = "default_remote_port")]
    pub share_port: u16,
    #[serde(default)]
    pub share_password: String,
    // The remote may transmit, and the watchdog's time (see remote.rs)
    #[serde(default)]
    pub share_tx: bool,
    #[serde(default = "default_watchdog_ms")]
    pub share_watchdog_ms: u32,
    // The sound output that feeds the radio, for a remote's voice and data ("" = none; per rig)
    #[serde(default)]
    pub radio_sound_out: String,
    // The radio's sound played on this PC's speaker, at the shack ("" = not played; per rig).
    // Volume and Mute are the remote's (remote_volume, remote_mute).
    #[serde(default)]
    pub pc_speaker: String,
    // App Audio Interface at the shack (programs.rs; per rig): the output that programs hear
    // ("" = off, programs use the radio's sound devices themselves) and the input at which
    // they are heard, usually the two ends of one virtual cable.
    #[serde(default)]
    pub app_sound_to: String,
    #[serde(default)]
    pub app_sound_from: String,
    // FT-891: the programs' interface is on the mic jack, so MIC is right for them
    #[serde(default)]
    pub app_on_mic: bool,
    pub window_x: f32,
    pub window_y: f32,
    pub window_width: f32,
    pub window_height: f32,
    pub ref_slider: f32,
    pub scale_slider: f32,
    pub band: String,
    pub mode: String,
    // Optional Hamlib-compatible (rigctld) network server for WSJT-X, loggers, etc.
    #[serde(default)]
    pub hamlib_enabled: bool,
    #[serde(default = "default_hamlib_port")]
    pub hamlib_port: u16,
    #[serde(default)]
    pub hamlib_allow_lan: bool,
    // How this app reaches the radio: its COM port, or a Hamlib rigctld server that has it
    #[serde(default)]
    pub cat_link: CatLink,
    #[serde(default = "default_rigctld_host")]
    pub rigctld_host: String,
    #[serde(default = "default_hamlib_port")]
    pub rigctld_port: u16,
    /// Elecraft KPA500 amplifier: its COM port ("" = none). Kept per rig.
    #[serde(default)]
    pub kpa_port: String,
    /// This rig has the KPA500 / the GPA100 (Setup's "Use with this rig"; kept per rig). Without
    /// it the amp is left alone: no AMP button, no drive limit, no connection.
    #[serde(default)]
    pub kpa_used: bool,
    #[serde(default)]
    pub gpa_used: bool,
    #[serde(default = "default_kpa_rate")]
    pub kpa_rate: u32,
    // Xiegu GPA100 amplifier over Bluetooth: follows VFO A's band while amp_enabled (the
    // AMP button), and keys with the radio over Bluetooth if amp_ptt_ble
    #[serde(default)]
    pub amp_enabled: bool,
    #[serde(default)]
    pub amp_address: Option<String>,
    #[serde(default)]
    pub amp_ptt_ble: bool,
    /// ATU-100 tuner over Bluetooth. This rig has it ("Use with this rig", kept per rig); it is
    /// linked while atu_enabled
    #[serde(default)]
    pub atu_used: bool,
    #[serde(default)]
    pub atu_enabled: bool,
    #[serde(default)]
    pub atu_address: Option<String>,
    /// Where the tuner's window was last, in the screen's pixels
    #[serde(default)]
    pub atu_window_px: Option<[f32; 2]>,
    // The antenna analyzer: power (W), range (kHz), whether it bypasses the KAT500 and sends
    // the call at the end, and its window's place
    #[serde(default = "default_ana_watts")]
    pub ana_watts: f32,
    #[serde(default = "default_ana_range")]
    pub ana_range_khz: f64,
    #[serde(default = "default_true")]
    pub ana_bypass: bool,
    #[serde(default = "default_true")]
    pub ana_call: bool,
    #[serde(default)]
    pub ana_window_px: Option<[f32; 2]>,
    #[serde(default)]
    pub atu_on_top: bool,
    /// WR9R antenna switch and Elecraft KAT500, over the network (station.rs; their addresses
    /// and the band table are in station_config.json): this rig has it, kept per rig. The
    /// place and "Stay on top" of their windows.
    #[serde(default)]
    pub switch_used: bool,
    #[serde(default)]
    pub switch_window_px: Option<[f32; 2]>,
    #[serde(default)]
    pub switch_on_top: bool,
    #[serde(default)]
    pub kat_used: bool,
    #[serde(default)]
    pub kat_window_px: Option<[f32; 2]>,
    #[serde(default)]
    pub kat_on_top: bool,
    /// Elecraft KPA1500 (this rig has it, kept per rig), by its USB port or over the network.
    /// It shares the KPA500's window and button: a rig has one or the other.
    #[serde(default)]
    pub kpa15_used: bool,
    #[serde(default)]
    pub kpa15_net: bool,
    /// A pretend one in its place, for trying the program without it
    #[serde(default)]
    pub kpa15_sim: bool,
    #[serde(default)]
    pub kpa15_port: String,
    #[serde(default = "default_kpa15_rate")]
    pub kpa15_rate: u32,
    #[serde(default)]
    pub kpa15_host: String,
    #[serde(default = "default_kpa15_tcp")]
    pub kpa15_tcp: u16,
    /// The most drive it gets in operate, watts
    #[serde(default = "default_kpa15_drive")]
    pub kpa15_drive: f32,
    /// Where the KPA500 window was last, in the screen's pixels
    #[serde(default)]
    pub kpa_window_px: Option<[f32; 2]>,
    #[serde(default)]
    pub kpa_on_top: bool,
    /// By band: the radio's power before it was lowered for the KPA500, still to be put back
    #[serde(default)]
    pub kpa_power_before: Vec<(Option<u8>, f32)>,
    /// The most drive the KPA500 gets in operate, and the GPA100 while in use, watts
    /// (power.rs holds every power command to it)
    #[serde(default = "default_kpa_drive")]
    pub kpa_drive: f32,
    #[serde(default = "default_gpa_drive")]
    pub gpa_drive: f32,
    // Optional link to N3FJP's TCP API (N3FJP is the server; this app connects to it).
    #[serde(default)]
    pub n3fjp_enabled: bool,
    #[serde(default = "default_n3fjp_host")]
    pub n3fjp_host: String,
    #[serde(default = "default_n3fjp_port")]
    pub n3fjp_port: u16,
    // DX spot flags on the panadapter. `spots_show` is the N3FJP feed (its spots come
    // over the N3FJP link); the cluster and POTA feeds have their own switches below.
    #[serde(default = "default_true")]
    pub spots_show: bool,
    #[serde(default = "default_spot_age_min")]
    pub spots_max_age_min: u32,
    // DX cluster node (DXSpider / AR-Cluster / CC Cluster) over telnet.
    #[serde(default)]
    pub cluster_enabled: bool,
    #[serde(default)]
    pub cluster_host: String,
    #[serde(default = "default_cluster_port")]
    pub cluster_port: u16,
    #[serde(default)]
    pub cluster_call: String,
    // Only for nodes that ask for one. Kept in p3_config.json as plain text.
    #[serde(default)]
    pub cluster_password: String,
    // Sent after login, one per line.
    #[serde(default = "default_cluster_cmds")]
    pub cluster_login_cmds: String,
    // POTA activator spots from api.pota.app.
    #[serde(default)]
    pub pota_enabled: bool,
    #[serde(default = "default_pota_poll")]
    pub pota_poll_secs: u32,
    // Spot filters (applied to the flags on the panadapter).
    // Bands to hide (band ids, see comms::band_list).
    #[serde(default)]
    pub spot_hidden_bands: Vec<u8>,
    // Continents of the spotted station to hide ("NA", "EU", ...).
    #[serde(default)]
    pub spot_hidden_continents: Vec<String>,
    // Which feeds the continent filter applies to (N3FJP, cluster, POTA).
    #[serde(default = "default_cont_filter_feeds")]
    pub spot_continent_filter_feeds: [bool; 3],
    #[serde(default)]
    pub spot_hide_skimmers: bool,
    // Which countries are marked as needed, by N3FJP's log (needed::ALERTS; 0: off)
    #[serde(default = "default_needed_alert")]
    pub needed_alert: u8,
    // Clicking a digital-mode spot (FT8, RTTY, ...) puts the K3 in USB, for an external
    // modem / sound card, instead of the K3's DATA mode.
    #[serde(default = "default_true")]
    pub spot_digital_usb: bool,
    // Lightning alert (NOAA GOES GLM flashes near the station).
    #[serde(default)]
    pub lightning_enabled: bool,
    // 4- or 6-character Maidenhead grid square of the station, e.g. "EM69wx".
    #[serde(default)]
    pub lightning_grid: String,
    #[serde(default = "default_lightning_radius")]
    pub lightning_radius_mi: f32,
    // While lightning keeps coming, warn again after this many minutes.
    #[serde(default = "default_lightning_repeat")]
    pub lightning_repeat_min: u32,
    // Sound "QRN" in Morse with the warning.
    #[serde(default = "default_true")]
    pub lightning_sound: bool,
    // CW messages sent with the K3's keyer (KY): F1-F10, and the station call for {MYCALL}.
    #[serde(default)]
    pub cw_my_call: String,
    #[serde(default = "crate::cw::default_macros")]
    pub cw_macros: Vec<crate::cw::CwMacro>,
    // F-keys pressed in N3FJP's window send these messages too.
    #[serde(default = "default_true")]
    pub cw_n3fjp_fkeys: bool,
    // Contest serial number sent for {NR}: the number for the current QSO. Follows N3FJP's
    // own when it reports one, else goes up by one per QSO logged in N3FJP.
    #[serde(default = "default_serial")]
    pub cw_serial: u32,
    // Pad {NR} to this many digits (0 = as is), and send cut numbers (T = 0, N = 9).
    #[serde(default = "default_serial_digits")]
    pub cw_serial_digits: u8,
    #[serde(default)]
    pub cw_serial_cut: bool,
    // Enter (with no text box focused) logs the QSO in N3FJP, in any mode.
    #[serde(default, alias = "cw_enter_logs")]
    pub enter_logs: bool,
    // The log line under the panadapter / meters: N3FJP's entry boxes, while linked.
    #[serde(default = "default_true")]
    pub log_line_shown: bool,
    /// Its POWER box follows the radio's power, or the KPA500's output
    #[serde(default = "default_true")]
    pub log_power_auto: bool,
    // The N3FJP boxes the log line's three EXCH columns fill (they depend on the contest).
    #[serde(default = "default_exch_boxes")]
    pub log_exch_boxes: [String; 3],
    // PstRotatorAz (UDP control port) for the compass: antenna and target headings.
    #[serde(default)]
    pub rotator_enabled: bool,
    #[serde(default = "default_rotator_host")]
    pub rotator_host: String,
    #[serde(default = "default_rotator_port")]
    pub rotator_port: u16,
    // Rotator AUTO (turn to each new bearing N3FJP looks up) or MAN (only on GO).
    #[serde(default)]
    pub rotator_auto: bool,
    // Bands (K3 band codes) with a rotatable antenna: on any other the compass is hidden
    // and nothing turns.
    #[serde(default = "default_rotator_bands")]
    pub rotator_bands: Vec<u8>,
    /// The rotator as a meter that matches the gauge, instead of a compass
    #[serde(default)]
    pub rotator_meter: bool,
    /// The middle of that meter's scale is south, not north
    #[serde(default)]
    pub rotator_mid_south: bool,
    /// A rotator with 450 degrees of travel: the heading where that starts (0 or 180)
    #[serde(default)]
    pub rotator_travel_from: Option<u16>,
    /// Heading and overlap when last heard, for the next start
    #[serde(default)]
    pub rotator_last: Option<(f32, bool)>,
    // Which Elecraft radio is on the COM port: the KX3 takes the same CAT commands as the
    // K3 but has different switch codes, menus and meter readings.
    #[serde(default)]
    pub radio: Radio,
    // The other radios' connections and panadapters, kept while this one is in use
    #[serde(default)]
    pub setups: std::collections::BTreeMap<String, MakeSetup>,
    // The same from earlier test versions, which knew one Yaesu (only read)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_make: Option<MakeSetup>,
    // Saved rigs (Setup's Rig list) and which one is in use. The settings above are always
    // the live ones; a rig's copy is brought up to date when another is picked.
    #[serde(default)]
    pub rigs: Vec<Rig>,
    #[serde(default)]
    pub rig: Option<usize>,
    // Lines in the panadapter at the band edges and where phone begins (US limits)
    #[serde(default = "default_band_edges")]
    pub band_edges: bool,
    // Frames of the FT-710's scope averaged into each waterfall line
    #[serde(default = "default_scope_avg")]
    pub scope_avg: u32,
    // The radio also covers 2 m (a KX3-2M or K144XV module, or a transverter)
    #[serde(default)]
    pub has_2m: bool,
    // I/Q panadapter (no P3): spectrum and waterfall from the radio's I/Q output through a
    // stereo sound-card input. Used only when p3_present is off.
    #[serde(default)]
    pub iq_pan: bool,
    // Sound-card input name ("" = the default input)
    #[serde(default)]
    pub iq_device: String,
    // Sample rate, Hz (0 = the device's own rate)
    #[serde(default)]
    pub iq_rate: u32,
    #[serde(default)]
    pub iq_swap: bool,
    // Automatic image rejection (per frequency)
    #[serde(default = "default_true")]
    pub iq_auto: bool,
    // The learned image correction: (sample rate, curve coefficients); see iq::ImageCoef
    #[serde(default)]
    pub iq_image: Option<(u32, Vec<[f32; 2]>)>,
    // Q gain relative to I, and phase trim in degrees (image balance)
    #[serde(default = "default_one")]
    pub iq_gain: f32,
    #[serde(default)]
    pub iq_phase_deg: f32,
    // Where the I/Q zero sits relative to VFO A, Hz: per mode ("CW", "USB", ...), since the
    // radio may move its oscillator by the CW pitch or the SSB passband. iq_offset_hz is the
    // value for modes not yet set.
    #[serde(default)]
    pub iq_offset_hz: i32,
    #[serde(default)]
    pub iq_offsets: std::collections::BTreeMap<String, i32>,
    // Display: top level (dBFS) and range (dB), and half the span (Hz)
    #[serde(default = "default_iq_ref")]
    pub iq_ref_db: f32,
    #[serde(default = "default_iq_range")]
    pub iq_range_db: f32,
    #[serde(default = "default_iq_span")]
    pub iq_span_hz: i64,
    // Share of the I/Q display's height given to the spectrum (the waterfall gets the
    // rest); set by dragging the line between them
    #[serde(default = "default_iq_spectrum_frac")]
    pub iq_spectrum_frac: f32,
    // Where the I/Q panadapter's samples come from: a sound card, or an RTL-SDR on the
    // K3's IF output (through rtl_tcp)
    #[serde(default)]
    pub iq_source: IqSource,
    // rtl_tcp address (host:port)
    #[serde(default = "default_rtl_addr")]
    pub rtl_addr: String,
    // The radio's IF centre, Hz (K3: 8.215 MHz), with any fine-tune folded in
    #[serde(default = "default_rtl_if")]
    pub rtl_if_hz: u32,
    // Direct sampling: 0 off (the tuner, e.g. an RTL-SDR Blog V4), 1 I branch, 2 Q branch
    // (the V3 on HF)
    #[serde(default = "default_rtl_direct")]
    pub rtl_direct: u8,
    // The RTL2832's own AGC
    #[serde(default = "default_true")]
    pub rtl_agc: bool,
    // Mirror the spectrum (the IF may be inverted)
    #[serde(default)]
    pub rtl_swap: bool,
    // Per-mode centre offsets for the RTL-SDR source (as iq_offsets)
    #[serde(default)]
    pub rtl_offsets: std::collections::BTreeMap<String, i32>,
    /// What the dongle has drifted since it was calibrated, Hz, on top of those in every mode
    /// (drift.rs), and whether that is kept up to date by itself
    #[serde(default)]
    pub rtl_drift: i32,
    #[serde(default)]
    pub rtl_drift_auto: bool,
    /// A radio may put its IF elsewhere for a wide crystal filter (a K3 does): how far signals
    /// jump in CW and CW-R when the filter is set wider than this, Hz, to the right is +
    #[serde(default = "default_wide_above")]
    pub rtl_wide_above: u32,
    #[serde(default)]
    pub rtl_wide_cw: i32,
    #[serde(default)]
    pub rtl_wide_cwr: i32,
    /// The same for the narrowest filter: at this width or less
    #[serde(default = "default_narrow_upto")]
    pub rtl_narrow_upto: u32,
    #[serde(default)]
    pub rtl_narrow_cw: i32,
    #[serde(default)]
    pub rtl_narrow_cwr: i32,
    /// What the display is moved for that now
    #[serde(skip)]
    pub rtl_wide_now: i32,
    // Start rtl_tcp when it is not running (this PC only), and where it is ("" = look in an
    // rtl-sdr folder beside the program, then beside the program)
    #[serde(default = "default_true")]
    pub rtl_autostart: bool,
    #[serde(default)]
    pub rtl_tcp_path: String,
}

/// The I/Q panadapter's input.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum IqSource {
    #[default]
    Sound,
    Rtl,
    /// The FT-710's own scope, over USB
    Scope,
}

/// Starting RTL-SDR offset for a mode, before "Centre on carrier": the K3's IF sits 1.5 kHz
/// off VFO A in the sideband modes (DATA follows USB, DATA-R follows LSB), and on it in CW,
/// AM and FM.
pub fn rtl_default_offset(mode: &str) -> i32 {
    match mode {
        "USB" | "DATA" => 1_500,
        "LSB" | "DATA-R" => -1_500,
        _ => 0,
    }
}

fn default_wide_above() -> u32 {
    400
}

fn default_narrow_upto() -> u32 {
    250
}

fn default_watchdog_ms() -> u32 {
    500
}

fn default_monitor() -> f32 {
    0.3
}

fn default_remote_volume() -> f32 {
    0.7
}

fn default_remote_spectrum() -> u32 {
    100
}

fn default_remote_port() -> u16 {
    crate::remote::DEFAULT_PORT
}

fn default_rtl_addr() -> String {
    "127.0.0.1:1234".into()
}

fn default_rtl_if() -> u32 {
    K3_IF_HZ
}

fn default_rtl_direct() -> u8 {
    2
}

fn default_serial() -> u32 {
    1
}

fn default_serial_digits() -> u8 {
    3
}

fn default_lightning_radius() -> f32 {
    15.0
}

fn default_lightning_repeat() -> u32 {
    10
}

fn default_cluster_port() -> u16 {
    7300
}

fn default_cluster_cmds() -> String {
    "sh/dx 30".to_string()
}

fn default_pota_poll() -> u32 {
    60
}

fn default_cont_filter_feeds() -> [bool; 3] {
    // DX feeds yes; POTA (often in-country activators you want) no
    [true, true, false]
}

fn default_true() -> bool {
    true
}

fn default_kpa_drive() -> f32 {
    24.0
}

fn default_audio_secs() -> f32 {
    3.0
}

fn default_kpa15_rate() -> u32 {
    crate::kpa500::kpa1500::RATES[0]
}

fn default_kpa15_tcp() -> u16 {
    crate::kpa500::kpa1500::TCP_PORT
}

/// (Larry's choice. Elecraft gives 50-60 W for 1500 W out, and less is needed on some bands.)
fn default_kpa15_drive() -> f32 {
    40.0
}

fn default_gpa_drive() -> f32 {
    5.0
}

fn default_kpa_rate() -> u32 {
    38400
}

fn default_rigctld_host() -> String {
    "127.0.0.1".to_string()
}

fn default_hamlib_port() -> u16 {
    4532
}

fn default_rotator_host() -> String {
    "127.0.0.1".to_string()
}

fn default_rotator_port() -> u16 {
    12000
}

fn default_scope_avg() -> u32 {
    4
}

/// 20, 15 and 10 M
fn default_ana_watts() -> f32 {
    5.0
}

fn default_ana_range() -> f64 {
    5.0
}

fn default_rotator_bands() -> Vec<u8> {
    vec![5, 7, 9]
}

fn default_exch_boxes() -> [String; 3] {
    crate::logline::DEFAULT_EXCH_BOXES.map(|b| b.to_string())
}

fn default_n3fjp_host() -> String {
    "127.0.0.1".to_string()
}

fn default_n3fjp_port() -> u16 {
    1100
}

fn default_one() -> f32 {
    1.0
}

fn default_iq_ref() -> f32 {
    -50.0
}

fn default_iq_range() -> f32 {
    70.0
}

fn default_iq_spectrum_frac() -> f32 {
    crate::iq::SPECTRUM_FRAC
}

fn default_iq_span() -> i64 {
    10_000
}

fn default_band_edges() -> bool {
    true
}

fn default_needed_alert() -> u8 {
    1
}

fn default_spot_age_min() -> u32 {
    15
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            video_source: 0,
            comm_port: crate::platform::default_serial_port(),
            comm_rate: 38400,
            stay_on_top: false,
            dark_mode: true,
            show_meters: true,
            p3_present: true,
            p3_deck: None,
            bare_deck: None,
            pan_audio: false,
            bare_audio: false,
            pan_skim: false,
            bare_skim: false,
            audio_secs: default_audio_secs(),
            classic_meter: None,
            mic_line_in: None,
            two_speakers: None,
            cw_decode_enabled: false,
            cw_audio_in: String::new(),
            remote_on: false,
            remote_host: String::new(),
            remote_port: default_remote_port(),
            remote_password: String::new(),
            remote_speaker: String::new(),
            remote_volume: default_remote_volume(),
            remote_mute: false,
            remote_feed: String::new(),
            remote_sidetone: true,
            remote_spectrum: 100,
            remote_sound_rate: 0,
            remote_mic: String::new(),
            remote_mic_gain: 1.0,
            remote_programs: String::new(),
            remote_space_ptt: false,
            remote_monitor: default_monitor(),
            remote_logger: true,
            remote_was: None,
            share_enabled: false,
            share_port: default_remote_port(),
            share_password: String::new(),
            share_tx: false,
            share_watchdog_ms: default_watchdog_ms(),
            radio_sound_out: String::new(),
            pc_speaker: String::new(),
            app_sound_to: String::new(),
            app_sound_from: String::new(),
            app_on_mic: false,
            window_x: 100.0,
            window_y: 100.0,
            window_width: 920.0,
            window_height: 780.0,
            ref_slider: -117.0,
            scale_slider: 60.0,
            band: "20 M".to_string(),
            mode: "USB".to_string(),
            hamlib_enabled: false,
            hamlib_port: default_hamlib_port(),
            hamlib_allow_lan: false,
            cat_link: CatLink::default(),
            rigctld_host: default_rigctld_host(),
            rigctld_port: default_hamlib_port(),
            kpa_port: String::new(),
            kpa_rate: 38400,
            amp_enabled: false,
            kpa_used: false,
            gpa_used: false,
            amp_address: None,
            amp_ptt_ble: false,
            atu_used: false,
            atu_enabled: false,
            atu_address: None,
            atu_window_px: None,
            ana_watts: default_ana_watts(),
            ana_range_khz: default_ana_range(),
            ana_bypass: true,
            ana_call: true,
            ana_window_px: None,
            atu_on_top: false,
            switch_used: false,
            switch_window_px: None,
            switch_on_top: false,
            kat_used: false,
            kat_window_px: None,
            kat_on_top: false,
            kpa15_used: false,
            kpa15_net: false,
            kpa15_sim: false,
            kpa15_port: String::new(),
            kpa15_rate: default_kpa15_rate(),
            kpa15_host: String::new(),
            kpa15_tcp: default_kpa15_tcp(),
            kpa15_drive: default_kpa15_drive(),
            kpa_window_px: None,
            kpa_on_top: false,
            kpa_power_before: Vec::new(),
            kpa_drive: 24.0,
            gpa_drive: 5.0,
            n3fjp_enabled: false,
            n3fjp_host: default_n3fjp_host(),
            n3fjp_port: default_n3fjp_port(),
            spots_show: true,
            spots_max_age_min: default_spot_age_min(),
            cluster_enabled: false,
            cluster_host: String::new(),
            cluster_port: default_cluster_port(),
            cluster_call: String::new(),
            cluster_password: String::new(),
            cluster_login_cmds: default_cluster_cmds(),
            pota_enabled: false,
            pota_poll_secs: default_pota_poll(),
            spot_hidden_bands: Vec::new(),
            spot_hidden_continents: Vec::new(),
            spot_continent_filter_feeds: default_cont_filter_feeds(),
            spot_hide_skimmers: false,
            needed_alert: default_needed_alert(),
            spot_digital_usb: true,
            lightning_enabled: false,
            lightning_grid: String::new(),
            lightning_radius_mi: default_lightning_radius(),
            lightning_repeat_min: default_lightning_repeat(),
            lightning_sound: true,
            cw_my_call: String::new(),
            cw_macros: crate::cw::default_macros(),
            cw_n3fjp_fkeys: true,
            cw_serial: default_serial(),
            cw_serial_digits: default_serial_digits(),
            cw_serial_cut: false,
            enter_logs: false,
            log_line_shown: true,
            log_power_auto: true,
            log_exch_boxes: default_exch_boxes(),
            rotator_enabled: false,
            rotator_host: default_rotator_host(),
            rotator_port: default_rotator_port(),
            rotator_auto: false,
            rotator_bands: default_rotator_bands(),
            rotator_meter: false,
            rotator_mid_south: false,
            rotator_travel_from: None,
            rotator_last: None,
            setups: Default::default(),
            other_make: None,
            rigs: Vec::new(),
            rig: None,
            band_edges: default_band_edges(),
            scope_avg: default_scope_avg(),
            has_2m: false,
            radio: Radio::K3,
            iq_pan: false,
            iq_device: String::new(),
            iq_rate: 0,
            iq_swap: false,
            iq_auto: true,
            iq_image: None,
            iq_gain: 1.0,
            iq_phase_deg: 0.0,
            iq_offset_hz: 0,
            iq_offsets: Default::default(),
            iq_ref_db: default_iq_ref(),
            iq_range_db: default_iq_range(),
            iq_spectrum_frac: default_iq_spectrum_frac(),
            iq_span_hz: default_iq_span(),
            iq_source: IqSource::Sound,
            rtl_addr: default_rtl_addr(),
            rtl_if_hz: default_rtl_if(),
            rtl_direct: default_rtl_direct(),
            rtl_agc: true,
            rtl_swap: false,
            rtl_offsets: Default::default(),
            rtl_drift: 0,
            rtl_drift_auto: false,
            rtl_wide_above: default_wide_above(),
            rtl_wide_cw: 0,
            rtl_wide_cwr: 0,
            rtl_narrow_upto: default_narrow_upto(),
            rtl_narrow_cw: 0,
            rtl_narrow_cwr: 0,
            rtl_wide_now: 0,
            rtl_autostart: true,
            rtl_tcp_path: String::new(),
        }
    }
}

/// The radio on the COM port.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Radio {
    #[default]
    K3,
    KX3,
    FT710,
    FT891,
}

impl Radio {
    pub fn label(self) -> &'static str {
        match self {
            Radio::K3 => "K3 / K3S",
            Radio::KX3 => "KX3",
            Radio::FT710 => "Yaesu FT-710",
            Radio::FT891 => "Yaesu FT-891",
        }
    }

    /// A Yaesu radio: reached through yaesu.rs, and without the Elecraft-only controls
    /// A mode's name as this radio writes it (inside the program it is always the Elecrafts')
    pub fn mode_label(self, name: &str) -> &str {
        match name {
            "CW" if self.is_yaesu() => "CW-U",
            "CW-R" if self.is_yaesu() => "CW-L",
            "DATA" if self.is_yaesu() => "DATA-U",
            "DATA-R" if self.is_yaesu() => "DATA-L",
            _ => name,
        }
    }

    pub fn is_yaesu(self) -> bool {
        self.yaesu().is_some()
    }

    pub fn yaesu(self) -> Option<crate::yaesu::Model> {
        match self {
            Radio::FT710 => Some(crate::yaesu::Model::Ft710),
            Radio::FT891 => Some(crate::yaesu::Model::Ft891),
            Radio::K3 | Radio::KX3 => None,
        }
    }

    /// Whose COM port and panadapter settings it uses (see AppConfig::setups)
    fn setup_key(self) -> &'static str {
        match self {
            Radio::K3 | Radio::KX3 => "Elecraft",
            Radio::FT710 => "FT-710",
            Radio::FT891 => "FT-891",
        }
    }

    /// Switch codes for SWT / SWH (K3 Table 7, KX3 Table 8 of the programmer's reference).
    pub fn switches(self) -> Switches {
        match self {
            // (yaesu.rs turns the K3's codes into the radio's own commands)
            Radio::K3 | Radio::FT710 | Radio::FT891 => Switches {
                swap_ab: 11,
                copy_ab: 13,
                split: 13,
                spot: 42,
                tune: 16,
                nr: "SWT34;",
                ntch: "SWT32;",
            },
            Radio::KX3 => Switches {
                swap_ab: 24,
                copy_ab: 25,
                split: 25,
                spot: 28,
                tune: 16,
                nr: "SWH19;",
                ntch: "SWH20;",
            },
        }
    }
}

/// What this PC had set before it became a remote (the base's settings take their place)
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct RemoteWas {
    radio: Radio,
    has_2m: bool,
    p3_present: bool,
    iq_pan: bool,
    iq_source: IqSource,
}

/// A saved rig: a name, and the settings that belong to that radio and its station.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Rig {
    pub name: String,
    pub settings: serde_json::Map<String, serde_json::Value>,
}

/// The settings a rig keeps, with everything that starts "iq_", "rtl_" or "remote_". The rest (window,
/// logger, spots, CW messages, rotator, amplifier, ...) is the same for every rig.
const RIG_SETTINGS: [&str; 34] = [
    "radio", "comm_port", "comm_rate", "cat_link", "rigctld_host", "rigctld_port", "video_source",
    "p3_present", "p3_deck", "bare_deck", "show_meters", "mic_line_in", "two_speakers", "has_2m",
    "scope_avg", "classic_meter", "cw_audio_in", "radio_sound_out", "kpa_port", "kpa_rate",
    "pc_speaker", "kpa_used", "gpa_used", "atu_used", "app_sound_to", "app_sound_from",
    "app_on_mic", "switch_used", "kat_used", "kpa15_used",
    "pan_audio", "bare_audio", "pan_skim", "bare_skim",
];

/// What goes with a make of radio: its COM port and the way its spectrum is shown.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct MakeSetup {
    pub port: String,
    pub rate: u32,
    pub p3_present: bool,
    pub iq_pan: bool,
    pub iq_source: IqSource,
    // (none in setups saved by earlier test versions)
    #[serde(default)]
    pub rtl: Option<RtlSetup>,
}

/// The RTL-SDR settings that belong to a radio's IF output.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct RtlSetup {
    pub if_hz: u32,
    pub direct: u8,
    pub swap: bool,
    pub offsets: std::collections::BTreeMap<String, i32>,
    #[serde(default)]
    pub drift: i32,
}

/// The K3's IF output, and the FT-891's first IF
pub const K3_IF_HZ: u32 = 8_215_000;
pub const FT891_IF_HZ: u32 = 69_450_000;

/// SWT (tap) / SWH (hold) codes for the buttons this app presses.
#[derive(Clone, Copy, Debug)]
pub struct Switches {
    /// A/B (tap)
    pub swap_ab: u8,
    /// A->B (tap)
    pub copy_ab: u8,
    /// SPLIT (hold)
    pub split: u8,
    /// SPOT (tap)
    pub spot: u8,
    /// TUNE (hold)
    pub tune: u8,
    /// Noise reduction on/off: K3 NR (tap), KX3 PRE (hold)
    pub nr: &'static str,
    /// Notch on/off: K3 NTCH (tap), KX3 APF (hold)
    pub ntch: &'static str,
}

/// What the deck shows: under a panadapter, or filling the window without one.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum DeckView {
    None,
    Meters,
    Lcd,
    /// The LCD with the meters under it (no panadapter only)
    LcdMeters,
    /// The radio's sound close up (scope.rs). Never stored as this: see `bare_audio`.
    Audio,
    /// The CW signals around the VFO (skimmer.rs). Never stored as this either.
    Skimmer,
}

impl DeckView {
    pub fn label(self) -> &'static str {
        match self {
            DeckView::None => "None",
            DeckView::Meters => "3-Meters",
            DeckView::Lcd => "K3 LCD",
            DeckView::LcdMeters => "LCD + 3-Meters",
            DeckView::Audio => "Audio",
            DeckView::Skimmer => "CW Skimmer",
        }
    }

    pub fn has_lcd(self) -> bool {
        matches!(self, DeckView::Lcd | DeckView::LcdMeters)
    }
}

/// The meter in the window's upper left corner: one needle that shows the signal in receive,
/// and the SWR or the power in transmit.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum ClassicMeter {
    Swr,
    Po,
}

impl ClassicMeter {
    pub const ALL: [ClassicMeter; 2] = [ClassicMeter::Swr, ClassicMeter::Po];

    pub fn label(self) -> &'static str {
        match self {
            ClassicMeter::Swr => "Classic-SWR",
            ClassicMeter::Po => "Classic-PO",
        }
    }
}

/// How the app reaches the radio
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum CatLink {
    /// The radio's COM port (this app has the only connection)
    #[default]
    ComPort,
    /// A Hamlib rigctld server that has the radio (model K3 or KX3)
    Hamlib,
}

impl AppConfig {
    /// The most drive for the KPA amplifier this rig has
    pub fn kpa_most(&self) -> f32 {
        if self.kpa15_used { self.kpa15_drive } else { self.kpa_drive }
    }

    fn rig_settings(&self) -> serde_json::Map<String, serde_json::Value> {
        let Ok(serde_json::Value::Object(all)) = serde_json::to_value(self) else {
            return Default::default();
        };
        all.into_iter()
            .filter(|(k, _)| RIG_SETTINGS.contains(&k.as_str()) || ["iq_", "rtl_", "remote_"].iter().any(|p| k.starts_with(p)))
            .collect()
    }

    /// The rig in use was saved for another radio than the one now set: its copy is left
    /// alone until the user says which rig this is.
    pub fn rig_radio_differs(&self) -> bool {
        self.rig.and_then(|i| self.rigs.get(i)).is_some_and(|r| {
            // (a remote rig is whatever the base has)
            let remote = r.settings.get("remote_on").and_then(|v| v.as_bool()).unwrap_or(false);
            if remote || self.remote_on {
                return remote != self.remote_on;
            }
            r.settings.get("radio") != serde_json::to_value(self.radio).ok().as_ref()
        })
    }

    /// What the title bar calls the radio in use: the saved rig's name, or the radio's own
    /// (none saved, or another radio picked since).
    pub fn rig_title(&self) -> String {
        let saved = self.rig.and_then(|i| self.rigs.get(i)).filter(|_| !self.rig_radio_differs());
        let name = saved.map(|r| r.name.trim()).filter(|n| !n.is_empty()).unwrap_or(self.radio.label());
        if self.remote_on && !name.to_lowercase().contains("remote") {
            format!("{} (remote)", name)
        } else {
            name.to_string()
        }
    }

    /// Keep the live settings as a new rig, and make it the one in use.
    pub fn save_rig_as(&mut self, name: &str) {
        self.rigs.push(Rig { name: name.trim().to_string(), settings: self.rig_settings() });
        self.rig = Some(self.rigs.len() - 1);
    }

    /// Bring the rig in use up to date with the live settings.
    pub fn update_rig(&mut self) {
        let settings = self.rig_settings();
        if let Some(r) = self.rig.and_then(|i| self.rigs.get_mut(i)) {
            r.settings = settings;
        }
    }

    /// Change to saved rig `i`, keeping what was changed on the one before.
    pub fn use_rig(&mut self, i: usize) -> bool {
        if i >= self.rigs.len() {
            return false;
        }
        if !self.rig_radio_differs() {
            self.update_rig();
        }
        let Ok(serde_json::Value::Object(mut all)) = serde_json::to_value(&*self) else {
            return false;
        };
        // (a rig saved before there was this setting has no KPA500)
        all.insert("kpa_port".into(), "".into());
        all.insert("pc_speaker".into(), "".into());
        all.insert("app_sound_to".into(), "".into());
        all.insert("app_sound_from".into(), "".into());
        all.insert("app_on_mic".into(), false.into());
        all.insert("kpa_used".into(), false.into());
        all.insert("gpa_used".into(), false.into());
        all.insert("atu_used".into(), false.into());
        all.insert("switch_used".into(), false.into());
        all.insert("pan_audio".into(), false.into());
        all.insert("bare_audio".into(), false.into());
        all.insert("pan_skim".into(), false.into());
        all.insert("bare_skim".into(), false.into());
        all.insert("rtl_drift".into(), 0.into());
        all.insert("rtl_drift_auto".into(), false.into());
        all.insert("rtl_wide_above".into(), default_wide_above().into());
        all.insert("rtl_wide_cw".into(), 0.into());
        all.insert("rtl_wide_cwr".into(), 0.into());
        all.insert("rtl_narrow_upto".into(), default_narrow_upto().into());
        all.insert("rtl_narrow_cw".into(), 0.into());
        all.insert("rtl_narrow_cwr".into(), 0.into());
        all.insert("kpa15_used".into(), false.into());
        all.insert("kat_used".into(), false.into());
        all.insert("remote_spectrum".into(), default_remote_spectrum().into());
        all.insert("remote_sound_rate".into(), 0.into());
        all.extend(self.rigs[i].settings.clone());
        match serde_json::from_value::<AppConfig>(all.into()) {
            Ok(cfg) => {
                *self = AppConfig { rig: Some(i), ..cfg };
                true
            }
            Err(_) => false,
        }
    }

    /// Forget the rig in use. The live settings stay as they are.
    pub fn delete_rig(&mut self) {
        if let Some(i) = self.rig.take().filter(|&i| i < self.rigs.len()) {
            self.rigs.remove(i);
        }
    }

    /// A name to offer for a new rig: "Rig-2 Yaesu FT-891"
    pub fn next_rig_name(&self) -> String {
        let n = (1..).find(|n| !self.rigs.iter().any(|r| {
            r.name.strip_prefix(&format!("Rig-{}", n)).is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_digit()))
        }));
        format!("Rig-{} {}", n.unwrap_or(1), self.radio.label())
    }

    /// Change radio. The K3 and KX3 share a COM port and panadapter; each Yaesu keeps its
    /// own, with its own RTL-SDR settings. Returns whether those changed.
    pub fn set_radio(&mut self, radio: Radio) -> bool {
        let (from, to) = (self.radio.setup_key(), radio.setup_key());
        // Saved before there was more than one Yaesu
        if let Some(mut old) = self.other_make.take() {
            // (they shared the RTL-SDR settings)
            old.rtl.get_or_insert(RtlSetup {
                if_hz: self.rtl_if_hz,
                direct: self.rtl_direct,
                swap: self.rtl_swap,
                offsets: self.rtl_offsets.clone(),
                drift: self.rtl_drift,
            });
            let key = if self.radio.is_yaesu() { Radio::K3 } else { Radio::FT710 }.setup_key();
            self.setups.entry(key.into()).or_insert(old);
        }
        self.radio = radio;
        if from == to {
            return false;
        }
        let now = MakeSetup {
            port: self.comm_port.clone(),
            rate: self.comm_rate,
            p3_present: self.p3_present,
            iq_pan: self.iq_pan,
            iq_source: self.iq_source,
            rtl: Some(RtlSetup {
                if_hz: self.rtl_if_hz,
                direct: self.rtl_direct,
                swap: self.rtl_swap,
                offsets: self.rtl_offsets.clone(),
                drift: self.rtl_drift,
            }),
        };
        // First time on this radio: the same port until another is picked
        let to = self.setups.remove(to).unwrap_or(MakeSetup {
            p3_present: false,
            iq_pan: radio.is_yaesu(),
            iq_source: match radio {
                Radio::FT710 => IqSource::Scope,
                Radio::FT891 => IqSource::Rtl,
                _ => IqSource::Sound,
            },
            rtl: match radio {
                // First LO above the signal, so its IF runs backwards; any dongle's own
                // tuner reaches it
                Radio::FT891 => Some(RtlSetup {
                    if_hz: FT891_IF_HZ,
                    direct: 0,
                    swap: true,
                    offsets: Default::default(),
                    drift: 0,
                }),
                _ => now.rtl.clone(),
            },
            ..now.clone()
        });
        self.comm_port = to.port;
        self.comm_rate = to.rate;
        self.p3_present = to.p3_present;
        self.iq_pan = to.iq_pan;
        self.iq_source = to.iq_source;
        if let Some(r) = to.rtl {
            self.rtl_if_hz = r.if_hz;
            self.rtl_direct = r.direct;
            self.rtl_swap = r.swap;
            self.rtl_offsets = r.offsets;
            self.rtl_drift = r.drift;
        }
        self.setups.insert(from.into(), now);
        true
    }

    /// The radio is at another PC (true), or here: puts back what this PC had then.
    pub fn set_remote(&mut self, on: bool) {
        if on == self.remote_on {
            return;
        }
        self.remote_on = on;
        if on {
            self.remote_was = Some(RemoteWas {
                radio: self.radio,
                has_2m: self.has_2m,
                p3_present: self.p3_present,
                iq_pan: self.iq_pan,
                iq_source: self.iq_source,
            });
            self.p3_present = false;
        } else if let Some(w) = self.remote_was.take() {
            (self.radio, self.has_2m) = (w.radio, w.has_2m);
            (self.p3_present, self.iq_pan, self.iq_source) = (w.p3_present, w.iq_pan, w.iq_source);
        }
    }

    /// Show the base's radio and panadapter. Returns whether anything changed.
    pub fn follow_base(&mut self, b: &crate::remote::BaseInfo) -> bool {
        use crate::remote::Pan;
        // (the base puts its I/Q right itself, so it is drawn like an RTL-SDR's: no trims)
        let want = (b.radio, b.has_2m, b.pan != Pan::None && self.remote_spectrum > 0, if b.pan == Pan::Scope { IqSource::Scope } else { IqSource::Rtl });
        if want == (self.radio, self.has_2m, self.iq_pan, self.iq_source) && !self.p3_present {
            return false;
        }
        (self.radio, self.has_2m, self.iq_pan, self.iq_source) = want;
        self.p3_present = false;
        true
    }

    /// Where the CAT worker connects
    pub fn cat_target(&self) -> crate::comms::CatTarget {
        if self.remote_on {
            return crate::comms::CatTarget::Remote {
                host: self.remote_host.trim().to_string(),
                port: self.remote_port,
                password: self.remote_password.clone(),
            };
        }
        // (The Hamlib link passes K3 commands through, so a Yaesu is always on a COM port)
        let link = if self.radio.is_yaesu() { CatLink::ComPort } else { self.cat_link };
        match link {
            CatLink::ComPort => crate::comms::CatTarget::Serial {
                port: self.comm_port.clone(),
                rate: self.comm_rate,
                yaesu: self.radio.yaesu(),
            },
            CatLink::Hamlib => crate::comms::CatTarget::Hamlib {
                host: self.rigctld_host.trim().to_string(),
                port: self.rigctld_port,
            },
        }
    }

    /// The deck choice for the current panadapter setting (each remembers its own),
    /// falling back to the older meters checkbox.
    pub fn deck_view(&self) -> DeckView {
        if if self.pan_shown() { self.pan_audio } else { self.bare_audio } {
            return DeckView::Audio;
        }
        if if self.pan_shown() { self.pan_skim } else { self.bare_skim } {
            return DeckView::Skimmer;
        }
        if self.pan_shown() {
            match self.p3_deck {
                Some(DeckView::LcdMeters) => DeckView::Lcd,
                Some(v) => v,
                None if self.show_meters => DeckView::Meters,
                None => DeckView::None,
            }
        } else {
            self.bare_deck.unwrap_or(if self.show_meters {
                DeckView::LcdMeters
            } else {
                DeckView::Lcd
            })
        }
    }

    /// Set the deck for the current panadapter setting.
    pub fn set_deck_view(&mut self, v: DeckView) {
        let (deck, audio, skim) = if self.pan_shown() {
            (&mut self.p3_deck, &mut self.pan_audio, &mut self.pan_skim)
        } else {
            (&mut self.bare_deck, &mut self.bare_audio, &mut self.bare_skim)
        };
        *audio = v == DeckView::Audio;
        *skim = v == DeckView::Skimmer;
        if !*audio && !*skim {
            *deck = Some(v);
        }
    }

    /// The deck choices for the current panadapter setting.
    pub fn deck_choices(&self) -> &'static [DeckView] {
        if self.pan_shown() {
            &[DeckView::None, DeckView::Meters, DeckView::Lcd, DeckView::Audio, DeckView::Skimmer]
        } else {
            &[DeckView::None, DeckView::Meters, DeckView::Lcd, DeckView::LcdMeters, DeckView::Audio, DeckView::Skimmer]
        }
    }

    /// The K3 LCD is on screen: in the deck, or filling the window with no panadapter.
    pub fn lcd_shown(&self) -> bool {
        self.deck_view().has_lcd()
    }

    /// The Audio deck is on screen: it needs the radio's sound and its filter
    pub fn audio_shown(&self) -> bool {
        self.deck_view() == DeckView::Audio
    }

    pub fn skimmer_shown(&self) -> bool {
        self.deck_view() == DeckView::Skimmer
    }

    /// The panadapter is drawn from I/Q this PC receives (not a scope's finished picture)
    pub fn has_iq(&self) -> bool {
        self.iq_active() && !self.remote_on && matches!(self.iq_source, IqSource::Sound | IqSource::Rtl)
    }

    /// The I/Q panadapter is in use (no P3).
    pub fn iq_active(&self) -> bool {
        !self.p3_present && self.iq_pan
    }

    /// The I/Q offset for VFO A's mode (each source keeps its own).
    pub fn iq_offset(&self) -> i32 {
        self.iq_offset_in(&self.mode)
    }

    pub fn iq_offset_in(&self, mode: &str) -> i32 {
        if self.iq_source == IqSource::Scope {
            return 0; // it knows its own frequencies
        }
        if self.iq_source == IqSource::Rtl {
            self.rtl_offsets.get(mode).copied().unwrap_or(rtl_default_offset(mode))
                + self.rtl_drift
                + if mode == self.mode { self.rtl_wide_now } else { 0 }
        } else {
            self.iq_offsets.get(mode).copied().unwrap_or(self.iq_offset_hz)
        }
    }

    /// The radio's filter is this wide: move the display when it is the wide or the narrow one
    /// in CW.
    pub fn follow_width(&mut self, bw: Option<u32>) {
        let bw = bw.filter(|_| self.iq_source == IqSource::Rtl).unwrap_or(0);
        let wide = bw > self.rtl_wide_above;
        let narrow = bw > 0 && bw <= self.rtl_narrow_upto && !wide;
        self.rtl_wide_now = match self.mode.as_str() {
            "CW" if wide => -self.rtl_wide_cw,
            "CW-R" if wide => -self.rtl_wide_cwr,
            "CW" if narrow => -self.rtl_narrow_cw,
            "CW-R" if narrow => -self.rtl_narrow_cwr,
            _ => 0,
        };
    }

    /// Set the I/Q offset for `mode` (for the source in use).
    pub fn set_iq_offset(&mut self, mode: &str, hz: i32) {
        if self.iq_source == IqSource::Rtl {
            let wide = if mode == self.mode { self.rtl_wide_now } else { 0 };
            self.rtl_offsets.insert(mode.to_string(), hz - self.rtl_drift - wide);
        } else {
            self.iq_offsets.insert(mode.to_string(), hz);
        }
    }

    /// Swap I/Q (mirror) for the source in use.
    pub fn iq_swap_mut(&mut self) -> &mut bool {
        if self.iq_source == IqSource::Rtl {
            &mut self.rtl_swap
        } else {
            &mut self.iq_swap
        }
    }

    /// A panadapter fills the main area: the P3 picture or the I/Q display.
    pub fn pan_shown(&self) -> bool {
        self.p3_present || self.iq_pan
    }

    /// Rig meter readings (BG; / SW;) are needed: by the meters or by the LCD bargraph.
    /// With Deck: None and no classic meter nothing is, so the radio is polled least.
    pub fn meters_polled(&self) -> bool {
        !matches!(self.deck_view(), DeckView::None | DeckView::Audio | DeckView::Skimmer) || self.classic_meter.is_some()
    }

    /// The panadapter spot filter from these settings.
    pub fn spot_filter(&self) -> crate::spots::SpotFilter {
        crate::spots::SpotFilter {
            show: [self.spots_show, self.cluster_enabled, self.pota_enabled],
            hidden_bands: self.spot_hidden_bands.clone(),
            hidden_continents: self
                .spot_hidden_continents
                .iter()
                .filter_map(|c| crate::dxcc::Continent::from_code(c))
                .collect(),
            continent_filter_on: self.spot_continent_filter_feeds,
            hide_skimmers: self.spot_hide_skimmers,
        }
    }

    pub fn spot_max_age(&self) -> std::time::Duration {
        std::time::Duration::from_secs(u64::from(self.spots_max_age_min.max(1)) * 60)
    }

    /// Settings from before the antenna switch and KAT500 had their checkboxes: every rig had
    /// the Antennas button, so with its settings file there both are ticked for all of them.
    fn split_antennas(&mut self, data: &str, station: Option<&str>) {
        let older = |v: &serde_json::Value| v.get("switch_used").is_none();
        if !serde_json::from_str::<serde_json::Value>(data).map_or(true, |v| older(&v)) {
            return;
        }
        let had = station.is_some();
        (self.switch_used, self.kat_used) = (had, had);
        for r in &mut self.rigs {
            for key in ["switch_used", "kat_used"] {
                r.settings.entry(key).or_insert(had.into());
            }
        }
        let on_top = station
            .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
            .is_some_and(|v| v.get("stay_on_top") == Some(&true.into()));
        (self.switch_on_top, self.kat_on_top) = (on_top, on_top);
    }

    pub fn load() -> Self {
        let path = crate::platform::config_read_path(CONFIG_FILE);
        let station = fs::read_to_string(crate::platform::config_read_path(crate::station::CONFIG_FILE)).ok();
        if path.exists() {
            if let Ok(data) = fs::read_to_string(&path) {
                if let Some(mut cfg) = Self::read(&data) {
                    cfg.split_antennas(&data, station.as_deref());
                    return cfg;
                }
                // (the next save would write over it)
                let _ = fs::copy(&path, path.with_extension("json.bad"));
            }
        }
        let mut cfg = Self::default();
        cfg.split_antennas("", station.as_deref());
        cfg
    }

    /// Settings from a file's text. One that is missing there, as from an older version, gets
    /// its default: it must never cost the user all the others.
    fn read(data: &str) -> Option<Self> {
        if let Ok(cfg) = serde_json::from_str(data) {
            return Some(cfg);
        }
        let serde_json::Value::Object(theirs) = serde_json::from_str(data).ok()? else { return None };
        let serde_json::Value::Object(mut all) = serde_json::to_value(Self::default()).ok()? else { return None };
        all.extend(theirs);
        serde_json::from_value(all.into()).ok()
    }

    pub fn save(&self) {
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = fs::write(crate::platform::config_write_path(CONFIG_FILE), json);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whatever setting an older file lacks, the rest of it counts
    #[test]
    fn modes_are_named_as_the_radio_names_them() {
        let names = |r: Radio| ["CW", "CW-R", "DATA", "DATA-R", "USB"].map(|m| r.mode_label(m));
        for r in [Radio::FT710, Radio::FT891] {
            assert_eq!(names(r), ["CW-U", "CW-L", "DATA-U", "DATA-L", "USB"]);
        }
        for r in [Radio::K3, Radio::KX3] {
            assert_eq!(names(r), ["CW", "CW-R", "DATA", "DATA-R", "USB"]);
        }
    }

    #[test]
    fn an_older_file_keeps_its_settings() {
        let c = AppConfig { comm_port: "COM17".into(), share_password: "73".into(), ..AppConfig::default() };
        let serde_json::Value::Object(all) = serde_json::to_value(&c).unwrap() else { panic!() };
        for key in all.keys() {
            let mut older = all.clone();
            older.remove(key);
            let got = AppConfig::read(&serde_json::Value::from(older).to_string()).unwrap_or_else(|| panic!("without {}", key));
            assert!(got.comm_port == "COM17" || key == "comm_port", "without {}", key);
            assert!(got.share_password == "73" || key == "share_password", "without {}", key);
        }
        // This is what loads it directly, with no help
        for key in ["kpa_port", "kpa_rate"] {
            let mut older = all.clone();
            older.remove(key);
            assert!(serde_json::from_value::<AppConfig>(older.into()).is_ok(), "{}", key);
        }
        assert!(AppConfig::read("nonsense").is_none());
        // A rig saved before the KPA500 was known has none, whatever the rig before it had
        let mut c = AppConfig { kpa_port: "COM9".into(), ..AppConfig::default() };
        let mut settings = c.rig_settings();
        settings.remove("kpa_port");
        c.rigs = vec![Rig { name: "old".into(), settings }];
        assert!(c.use_rig(0) && c.kpa_port.is_empty());
    }

    /// Nobody loses the Antennas button by the update, and nobody without the gear gets two
    #[test]
    fn older_settings_keep_the_antennas() {
        let mut c = AppConfig { kpa_used: true, ..AppConfig::default() };
        c.save_rig_as("K3");
        c.save_rig_as("KX3");
        let mut v = serde_json::to_value(&c).unwrap();
        for key in ["switch_used", "kat_used", "switch_window_px", "switch_on_top", "kat_window_px", "kat_on_top"] {
            v.as_object_mut().unwrap().remove(key);
            for r in v["rigs"].as_array_mut().unwrap() {
                r["settings"].as_object_mut().unwrap().remove(key);
            }
        }
        let old = v.to_string();
        let mut had = AppConfig::read(&old).unwrap();
        had.split_antennas(&old, Some(r#"{"switch_ip":"a","kat500_ip":"b","stay_on_top":true}"#));
        assert!(had.switch_used && had.kat_used && had.switch_on_top && had.kat_on_top && had.kpa_used);
        assert!(had.use_rig(0) && had.switch_used && had.kat_used);
        let mut none = AppConfig::read(&old).unwrap();
        none.split_antennas(&old, None);
        assert!(!none.switch_used && !none.kat_used && none.use_rig(0) && !none.switch_used);
        // From then on they are the user's, one by one and per rig
        had.kat_used = false;
        let new = serde_json::to_string(&had).unwrap();
        let mut again = AppConfig::read(&new).unwrap();
        again.split_antennas(&new, Some("{}"));
        assert!(again.switch_used && !again.kat_used && again.switch_on_top);
        assert!(again.use_rig(1) && again.kat_used && again.use_rig(0) && !again.kat_used);
    }

    /// The tuner goes with the rig it was ticked for; its address is the same for all
    #[test]
    fn the_tuner_belongs_to_a_rig() {
        let mut c = AppConfig { atu_used: true, atu_address: Some("AA:BB".into()), ..AppConfig::default() };
        let with = c.rig_settings();
        let mut older = with.clone();
        older.remove("atu_used");
        c.rigs = vec![Rig { name: "KX3".into(), settings: with }, Rig { name: "old".into(), settings: older }];
        assert!(c.use_rig(1) && !c.atu_used);
        assert!(c.use_rig(0) && c.atu_used);
        assert_eq!(c.atu_address.as_deref(), Some("AA:BB"));
    }

    /// Trying the FT-710 must leave the K3's port and panadapter as they were
    #[test]
    fn each_make_keeps_its_setup() {
        let mut c = AppConfig { comm_port: "COM4".into(), p3_present: true, ..AppConfig::default() };
        assert!(!c.set_radio(Radio::KX3) && c.comm_port == "COM4" && c.p3_present);
        assert!(c.set_radio(Radio::FT710));
        assert!(c.iq_active() && c.iq_source == IqSource::Scope && c.cat_target().is_yaesu());
        c.comm_port = "COM12".into();
        assert!(c.set_radio(Radio::K3));
        assert!(c.comm_port == "COM4" && c.p3_present && !c.iq_active() && !c.cat_target().is_yaesu());
        assert!(c.set_radio(Radio::FT710) && c.comm_port == "COM12" && !c.p3_present);
    }

    #[test]
    fn each_yaesu_keeps_its_setup_too() {
        let mut c = AppConfig { comm_port: "COM4".into(), ..AppConfig::default() };
        c.rtl_if_hz = 8_215_120;
        c.rtl_direct = 2;
        c.rtl_offsets.insert("CW".into(), 40);
        let k3 = (c.rtl_if_hz, c.rtl_direct, c.rtl_swap, c.rtl_offsets.clone());
        assert!(c.set_radio(Radio::FT710));
        c.comm_port = "COM12".into();
        assert!(c.set_radio(Radio::FT891)); // both Yaesu, not the same radio
        assert!(c.iq_active() && c.iq_source == IqSource::Rtl && c.rtl_swap && c.rtl_offsets.is_empty());
        assert_eq!((c.rtl_if_hz, c.rtl_direct), (FT891_IF_HZ, 0));
        assert_eq!(c.cat_target().label(), "COM12");
        c.comm_port = "COM20".into();
        c.rtl_if_hz = 69_451_000;
        assert!(c.set_radio(Radio::FT710) && c.comm_port == "COM12" && c.iq_source == IqSource::Scope);
        assert!(c.set_radio(Radio::K3) && c.comm_port == "COM4");
        assert_eq!((c.rtl_if_hz, c.rtl_direct, c.rtl_swap, c.rtl_offsets.clone()), k3);
        assert!(c.set_radio(Radio::FT891) && c.comm_port == "COM20" && c.rtl_if_hz == 69_451_000);
    }

    /// The drift moves every mode of the RTL-SDR and nothing else, and each radio and rig
    /// keeps its own
    #[test]
    fn rtl_drift_is_on_top() {
        let mut c = AppConfig { iq_source: IqSource::Rtl, iq_pan: true, p3_present: false, ..AppConfig::default() };
        c.rtl_offsets.insert("CW".into(), 40);
        c.rtl_drift = 85;
        assert_eq!((c.iq_offset_in("CW"), c.iq_offset_in("USB")), (125, 1_585));
        c.set_iq_offset("CW", 130);
        assert_eq!((c.rtl_offsets["CW"], c.iq_offset_in("CW")), (45, 130));
        let c2 = AppConfig::read(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(c2.iq_offset_in("CW"), 130);
        assert!(c.set_radio(Radio::FT891) && c.rtl_drift == 0);
        c.set_radio(Radio::K3);
        assert_eq!(c.rtl_drift, 85);
        c.iq_source = IqSource::Sound;
        assert_eq!(c.iq_offset_in("CW"), 0);
    }

    /// Larry's K3 on WWV: 652 Hz to the right in CW from the 400 to the 2100 Hz filter, 452 to
    /// the left in CW-R
    #[test]
    fn the_wide_filter_does_not_move_the_picture() {
        let mut c = AppConfig { iq_source: IqSource::Rtl, mode: "CW".into(), ..AppConfig::default() };
        c.follow_width(Some(2100));
        assert_eq!(c.iq_offset(), 0);
        (c.rtl_wide_cw, c.rtl_wide_cwr) = (652, -452);
        for (mode, bw, want) in [("CW", 400, 0), ("CW", 450, -652), ("CW", 250, 0), ("CW-R", 2100, 452), ("CW-R", 400, 0), ("USB", 2800, 1500)] {
            c.mode = mode.into();
            c.follow_width(Some(bw));
            assert_eq!(c.iq_offset(), want, "{} {}", mode, bw);
        }
        // The 250 Hz filter by itself
        (c.rtl_narrow_cw, c.rtl_narrow_cwr) = (100, 90);
        for (mode, bw, want) in [("CW", 250, -100), ("CW", 150, -100), ("CW", 300, 0), ("CW", 450, -652), ("CW-R", 200, -90), ("USB", 200, 1500)] {
            c.mode = mode.into();
            c.follow_width(Some(bw));
            assert_eq!(c.iq_offset(), want, "{} {}", mode, bw);
        }
        // Another mode's offset is its own, and setting one leaves the jump out of it
        c.mode = "CW".into();
        c.follow_width(Some(2100));
        assert_eq!((c.iq_offset_in("CW-R"), c.iq_offset_in("USB")), (0, 1500));
        c.set_iq_offset("CW", -640);
        assert_eq!((c.rtl_offsets["CW"], c.iq_offset()), (12, -640));
        c.follow_width(None);
        assert_eq!(c.iq_offset(), 12);
        // Kept with the settings, but not what is in use now
        c.follow_width(Some(2100));
        let c = AppConfig::read(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!((c.rtl_wide_above, c.rtl_wide_cw, c.rtl_wide_cwr, c.rtl_wide_now), (400, 652, -452, 0));
    }

    /// The Audio deck is remembered, and a version without it still reads the settings
    #[test]
    fn audio_deck_does_not_break_older_versions() {
        let mut c = AppConfig { p3_present: false, iq_pan: false, ..AppConfig::default() };
        c.set_deck_view(DeckView::LcdMeters);
        c.set_deck_view(DeckView::Audio);
        assert!(c.audio_shown() && !c.meters_polled() && !c.lcd_shown());
        let text = serde_json::to_string(&c).unwrap();
        assert!(!text.contains("\"Audio\"") && text.contains("\"bare_deck\":\"LcdMeters\""));
        let mut c = AppConfig::read(&text).unwrap();
        assert!(c.audio_shown());
        // The skimmer's likewise, one at a time
        c.set_deck_view(DeckView::Skimmer);
        let text = serde_json::to_string(&c).unwrap();
        assert!(!text.contains("\"Skimmer\"") && text.contains("\"bare_deck\":\"LcdMeters\""));
        let mut c = AppConfig::read(&text).unwrap();
        assert!(c.skimmer_shown() && !c.audio_shown() && !c.meters_polled());
        c.set_deck_view(DeckView::Audio);
        assert!(c.audio_shown() && !c.skimmer_shown());
        // With a panadapter it is a choice of its own
        c.iq_pan = true;
        assert!(!c.audio_shown());
        c.set_deck_view(DeckView::Audio);
        c.set_deck_view(DeckView::Meters);
        assert!(!c.audio_shown() && c.deck_view() == DeckView::Meters);
        c.iq_pan = false;
        assert!(c.audio_shown());
    }

    #[test]
    fn classic_meter_goes_with_any_deck() {
        let mut c = AppConfig::default();
        c.set_deck_view(DeckView::None);
        assert!(!c.meters_polled());
        c.classic_meter = Some(ClassicMeter::Po);
        assert!(c.meters_polled() && c.deck_view() == DeckView::None);
        c.set_deck_view(DeckView::Meters);
        assert_eq!(c.classic_meter, Some(ClassicMeter::Po));
        // A settings file from before it, with the deck's stored name
        let mut v = serde_json::to_value(&c).unwrap();
        v.as_object_mut().unwrap().remove("classic_meter");
        let c: AppConfig = serde_json::from_value(v).unwrap();
        assert!(c.classic_meter.is_none() && c.deck_view() == DeckView::Meters);
    }

    #[test]
    fn rigs_switch_and_keep_their_settings() {
        let mut c = AppConfig { comm_port: "COM4".into(), p3_present: true, ..AppConfig::default() };
        c.cw_my_call = "WR9R".into();
        c.rtl_offsets.insert("CW".into(), 40);
        assert_eq!(c.next_rig_name(), "Rig-1 K3 / K3S");
        assert_eq!(c.rig_title(), "K3 / K3S");
        c.save_rig_as("Rig-1 K3 / K3S");
        // Setting up the next radio does not touch the saved K3
        c.set_radio(Radio::FT891);
        c.comm_port = "COM20".into();
        assert!(c.rig_radio_differs());
        assert_eq!(c.rig_title(), "Yaesu FT-891");
        assert_eq!(c.next_rig_name(), "Rig-2 Yaesu FT-891");
        c.save_rig_as("Shack 891");
        assert_eq!(c.rig_title(), "Shack 891");
        assert!(!c.rig_radio_differs());
        assert!(c.use_rig(0));
        assert!(c.radio == Radio::K3 && c.comm_port == "COM4" && c.p3_present && c.rtl_if_hz == K3_IF_HZ);
        assert_eq!(c.rtl_offsets.get("CW"), Some(&40));
        // What was changed on a rig is there on the way back; the rest is shared
        c.iq_span_hz = 12_345;
        c.cw_my_call = "W9XYZ".into();
        assert!(c.use_rig(1));
        assert!(c.radio == Radio::FT891 && c.comm_port == "COM20" && c.iq_active() && c.cw_my_call == "W9XYZ");
        assert!(c.rtl_offsets.is_empty() && c.iq_span_hz != 12_345);
        // Left with another radio set and not saved: the rig keeps its own
        c.set_radio(Radio::FT710);
        assert!(c.use_rig(0) && c.iq_span_hz == 12_345);
        assert!(c.use_rig(1) && c.radio == Radio::FT891 && c.comm_port == "COM20");
        // Survives the file; deleting leaves the live settings
        let mut c: AppConfig = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert!(c.rigs.len() == 2 && c.rig == Some(1));
        c.delete_rig();
        assert!(c.rigs.len() == 1 && c.rig.is_none() && c.radio == Radio::FT891);
        assert!(!c.use_rig(5) && c.use_rig(0) && c.radio == Radio::K3);
    }

    /// A config from the first Radio Head test versions, with one `other_make`
    #[test]
    fn earlier_test_config_keeps_both_ports() {
        let mut c = AppConfig { comm_port: "COM12".into(), radio: Radio::FT710, ..AppConfig::default() };
        c.other_make = Some(MakeSetup {
            port: "COM4".into(),
            rate: 38400,
            p3_present: true,
            iq_pan: false,
            iq_source: IqSource::Sound,
            rtl: None,
        });
        assert!(c.set_radio(Radio::FT891));
        assert!(c.set_radio(Radio::K3) && c.comm_port == "COM4" && c.p3_present);
        // (the saved K3 setup had no RTL-SDR settings: the K3's IF, not the FT-891's)
        assert_eq!(c.rtl_if_hz, K3_IF_HZ);
        assert!(c.set_radio(Radio::FT710) && c.comm_port == "COM12");
    }

    #[test]
    fn rotator_bands_default_in_older_configs() {
        let mut v = serde_json::to_value(AppConfig::default()).unwrap();
        v.as_object_mut().unwrap().remove("rotator_bands");
        let cfg: AppConfig = serde_json::from_value(v).unwrap();
        let names: Vec<_> = cfg
            .rotator_bands
            .iter()
            .filter_map(|&b| crate::comms::band_name_of(Some(b)))
            .collect();
        assert_eq!(names, ["20 M", "15 M", "10 M"]);
    }
}
