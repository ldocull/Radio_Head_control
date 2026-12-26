//! The few things that differ between Windows and Linux (or other Unix-likes).
//!
//! Everything else in the app is plain cross-platform Rust; keep OS differences here so the
//! rest of the code stays the same on every platform.

use std::path::PathBuf;

/// The rtl_tcp program's file name on this OS.
#[cfg(windows)]
pub const RTL_TCP_NAME: &str = "rtl_tcp.exe";
#[cfg(not(windows))]
pub const RTL_TCP_NAME: &str = "rtl_tcp";

/// The serial port a new install starts with.
pub fn default_serial_port() -> String {
    #[cfg(windows)]
    {
        "COM4".to_string()
    }
    #[cfg(not(windows))]
    {
        // The first USB serial adapter found, else the usual FTDI name.
        serialport::available_ports()
            .ok()
            .and_then(|ports| {
                ports
                    .into_iter()
                    .map(|p| p.port_name)
                    .find(|n| n.contains("ttyUSB") || n.contains("ttyACM"))
            })
            .unwrap_or_else(|| "/dev/ttyUSB0".to_string())
    }
}

/// Ctrl is held down. Windows sends the wheel to the window under the pointer but the keys to
/// the one in front (N3FJP, say), so there the key itself is asked.
#[cfg(windows)]
pub fn ctrl_is_down() -> bool {
    #[link(name = "user32")]
    extern "system" {
        fn GetAsyncKeyState(key: i32) -> i16;
    }
    const VK_CONTROL: i32 = 0x11;
    // SAFETY: only reads the state of a key
    unsafe { GetAsyncKeyState(VK_CONTROL) < 0 }
}
#[cfg(not(windows))]
pub fn ctrl_is_down() -> bool {
    false // (egui's own word is all there is)
}

/// Whether a window at (x, y) would have its title bar on a monitor that is there now. The
/// saved place may be from another PC, a monitor since unplugged, or a minimized window.
#[cfg(windows)]
pub fn window_place_visible(x: f32, y: f32) -> bool {
    #[repr(C)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }
    #[link(name = "user32")]
    extern "system" {
        fn MonitorFromRect(rect: *const Rect, flags: u32) -> *mut std::ffi::c_void;
    }
    const MONITOR_DEFAULTTONULL: u32 = 0;
    // A piece of the title bar big enough to drag
    let (x, y) = (x as i32, y as i32);
    let bar = Rect {
        left: x.saturating_add(40),
        top: y.saturating_add(8),
        right: x.saturating_add(200),
        bottom: y.saturating_add(28),
    };
    // SAFETY: reads the rectangle and returns a monitor handle or null; nothing to free
    unsafe { !MonitorFromRect(&bar, MONITOR_DEFAULTTONULL).is_null() }
}
#[cfg(not(windows))]
pub fn window_place_visible(_x: f32, _y: f32) -> bool {
    true // (window managers bring such a window back themselves)
}

/// The folder the settings files live in.
///
/// Windows: the working folder, as always (normally the folder Radio_Head.exe is in).
/// Linux: `$XDG_CONFIG_HOME/k3_p3`, else `~/.config/k3_p3`, so the settings are found
/// whatever folder the app is started from. (The name from before version 2, kept so
/// nobody's settings are lost.)
#[cfg(not(windows))]
fn config_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".config"))
        })?;
    Some(base.join("k3_p3"))
}

/// Where to read a settings file from. On Linux, a file in the working folder is still
/// read if the config folder has none yet (it is then saved to the config folder).
pub fn config_read_path(name: &str) -> PathBuf {
    #[cfg(not(windows))]
    {
        if let Some(dir) = config_dir() {
            let p = dir.join(name);
            if p.exists() || !std::path::Path::new(name).exists() {
                return p;
            }
        }
    }
    PathBuf::from(name)
}

/// Where to save a settings file (its folder is created if needed).
pub fn config_write_path(name: &str) -> PathBuf {
    #[cfg(not(windows))]
    {
        if let Some(dir) = config_dir() {
            if std::fs::create_dir_all(&dir).is_ok() {
                return dir.join(name);
            }
        }
    }
    PathBuf::from(name)
}

/// Extra folders to look for data files such as cty.dat in (after the working folder and
/// the program's folder).
pub fn data_dirs() -> Vec<PathBuf> {
    #[cfg(not(windows))]
    {
        config_dir().into_iter().collect()
    }
    #[cfg(windows)]
    {
        Vec::new()
    }
}

/// Play a 16-bit mono PCM WAV clip held in memory and wait for it to finish.
#[cfg(windows)]
pub fn play_wav(wav: &[u8]) {
    #[link(name = "winmm")]
    extern "system" {
        fn PlaySoundW(sound: *const u8, module: *mut std::ffi::c_void, flags: u32) -> i32;
    }
    const SND_SYNC: u32 = 0x0000;
    const SND_NODEFAULT: u32 = 0x0002;
    const SND_MEMORY: u32 = 0x0004;
    // SAFETY: with SND_MEMORY the first argument points at a complete WAV image, which
    // `wav` holds for the whole (synchronous) call.
    unsafe {
        PlaySoundW(
            wav.as_ptr(),
            std::ptr::null_mut(),
            SND_SYNC | SND_MEMORY | SND_NODEFAULT,
        );
    }
}

/// Play a 16-bit mono PCM WAV clip held in memory and wait for it to finish, through the
/// default output device (cpal: ALSA, which reaches PipeWire / PulseAudio too).
#[cfg(not(windows))]
pub fn play_wav(wav: &[u8]) {
    if let Err(e) = play_pcm16_mono(wav) {
        eprintln!("Sound: {}", e);
    }
}

#[cfg(not(windows))]
fn play_pcm16_mono(wav: &[u8]) -> Result<(), String> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    };

    // The clips come from this app: a plain 44-byte header, then 16-bit mono samples.
    if wav.len() < 44 || &wav[0..4] != b"RIFF" || &wav[36..40] != b"data" {
        return Err("not a plain PCM WAV".into());
    }
    let src_rate = u32::from_le_bytes([wav[24], wav[25], wav[26], wav[27]]) as f64;
    let src: Arc<Vec<f32>> = Arc::new(
        wav[44..]
            .chunks_exact(2)
            .map(|b| f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.0)
            .collect(),
    );

    let host = cpal::default_host();
    let device = host.default_output_device().ok_or("no sound output device")?;
    let supported = device.default_output_config().map_err(|e| e.to_string())?;
    let format = supported.sample_format();
    let config: cpal::StreamConfig = supported.config();
    let channels = usize::from(config.channels.max(1));
    let step = src_rate / f64::from(config.sample_rate.0);
    let frames_needed = (src.len() as f64 / step).ceil() as usize;

    let pos = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicBool::new(false));
    // Output frame n -> the source sample at n * step (linear interpolation).
    let sample_at = {
        let src = Arc::clone(&src);
        move |n: usize| -> f32 {
            let x = n as f64 * step;
            let i = x as usize;
            match (src.get(i), src.get(i + 1)) {
                (Some(&a), Some(&b)) => a + (b - a) * (x - i as f64) as f32,
                (Some(&a), None) => a,
                _ => 0.0,
            }
        }
    };
    let err = |e: cpal::StreamError| eprintln!("Sound stream error: {}", e);

    macro_rules! build {
        ($t:ty, $conv:expr) => {{
            let pos = Arc::clone(&pos);
            let done = Arc::clone(&done);
            let sample_at = sample_at.clone();
            device.build_output_stream(
                &config,
                move |out: &mut [$t], _: &cpal::OutputCallbackInfo| {
                    let mut n = pos.load(Ordering::Relaxed);
                    for frame in out.chunks_mut(channels) {
                        let v: $t = $conv(sample_at(n));
                        frame.iter_mut().for_each(|s| *s = v);
                        n += 1;
                    }
                    pos.store(n, Ordering::Relaxed);
                    if n >= frames_needed {
                        done.store(true, Ordering::Relaxed);
                    }
                },
                err,
                None,
            )
        }};
    }
    use cpal::SampleFormat as F;
    let stream = match format {
        F::F32 => build!(f32, |v: f32| v),
        F::I16 => build!(i16, |v: f32| (v * 32767.0) as i16),
        F::U16 => build!(u16, |v: f32| ((v + 1.0) * 32767.5) as u16),
        F::I32 => build!(i32, |v: f32| (v * 2_147_483_647.0) as i32),
        other => return Err(format!("unsupported output format {:?}", other)),
    }
    .map_err(|e| e.to_string())?;
    stream.play().map_err(|e| e.to_string())?;

    // Wait for the clip to finish (with a margin for the device buffer), but never forever.
    let clip = std::time::Duration::from_secs_f64(src.len() as f64 / src_rate);
    let deadline = std::time::Instant::now() + clip + std::time::Duration::from_secs(2);
    while !done.load(Ordering::Relaxed) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    std::thread::sleep(std::time::Duration::from_millis(250));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn window_far_away_is_not_visible() {
        assert!(!window_place_visible(-32000.0, -32000.0)); // where minimized windows are
        assert!(!window_place_visible(90000.0, 100.0));
        assert!(!window_place_visible(f32::MAX, f32::MIN));
    }

    #[test]
    fn rtl_tcp_name() {
        assert!(RTL_TCP_NAME.starts_with("rtl_tcp"));
    }

    #[cfg(not(windows))]
    #[test]
    fn config_paths_under_xdg() {
        let dir = std::env::temp_dir().join(format!("k3p3_cfg_test_{}", std::process::id()));
        std::env::set_var("XDG_CONFIG_HOME", &dir);
        let w = config_write_path("x_test.json");
        assert_eq!(w, dir.join("k3_p3").join("x_test.json"));
        assert!(dir.join("k3_p3").is_dir());
        assert_eq!(config_read_path("x_test.json"), w);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
