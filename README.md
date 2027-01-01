
# Radio Head Control by WR9R

A Windows and Linux desktop app for the **Elecraft K3 / K3S** and **KX3** and the **Yaesu
FT-710** and **FT-891**, with or without a panadapter. Save each radio as a rig and switch
between them from one list. (Linux: see [Linux](#linux).)

*This is the new name of **K3_P3 Control**, from version 2. See
[Upgrading from K3_P3](#upgrading-from-k3_p3). It has nothing to do with the RadioHead
Arduino library.*

**Radio Head Control is free.** If it has earned a place in your shack, you can
[buy WR9R a coffee by PayPal](https://paypal.me/wr9r). Bug reports and stories of how you
use it are just as welcome: [open an issue](https://github.com/ldocull/Radio_Head_control/issues).
73, Larry

- **K3 with a P3**: it shows the P3's SVGA video on your PC screen, and you tune the K3 by
  clicking, dragging or scrolling right on the panadapter.
- **I/Q panadapter (KX3, or a K3 without a P3)**: it draws its own spectrum and waterfall
  from the radio's I/Q output through a PC sound card, with the same click-to-tune, spot
  flags and markers. On the KX3 this is the RX I/Q jack, or the PX3's RX I/Q PC jack.
- **RTL-SDR panadapter (K3 without a P3)**: the same display from an RTL-SDR dongle on
  the K3's IF output, the jack the P3 uses.
- **FT-710**: the radio's own scope, over its USB cable.
- **RTL-SDR on the FT-891**: an RTL-SDR dongle on a tap of the radio's first IF.
- **No panadapter**: the **Deck** choice fills the window: a K3-style amber LCD, the
  meters, both, or nothing at all (for the least radio traffic in digital modes).

<img width="1922" height="1052" alt="v2_10" src="https://github.com/user-attachments/assets/82cb4173-4c14-4a08-bfb6-5999b050da1c" />

Every way, it also has:

- the main front-panel buttons (each radio's own switch codes)
- analog S / power / SWR meters
- CW decode from the received sound on any radio, or the K3's and KX3's own text decode
- CW messages on F1-F10 and a CW keyboard, sent by the radio's own keyer, with contest serial
  numbers
- DX spot flags on the panadapter from N3FJP, a DX cluster and POTA; click to tune
- a lightning warning from NOAA's GOES lightning data
- a **Xiegu GPA100** amplifier and an **ATU-100** tuner (with the
  [ESP32 module](https://github.com/ldocull/atu100-esp32)) that follow the radio over Bluetooth
- a window each for the **WR9R antenna switch**, the Elecraft **KAT500** tuner and the Elecraft
  **KPA500** amplifier, with the radio's drive held to a limit; tick only the ones you have
- [remote operation](#remote-the-radio-at-another-pc) from a laptop on your home network, with
  sound, voice, CW and digital modes
- an **App Audio Interface**: WSJT-X, VARA and the like keep one sound setting for every radio
- an optional network link so WSJT-X, N3FJP and other programs can share the radio

Written in Rust with [egui](https://github.com/emilk/egui).
Author: Larry O'Cull, WR9R. The full manual is in [docs](docs): *Radio Head Control User
Guide*, as Word and PDF.

[![How sound, CAT, PTT, antenna and amplifier control pass through the program](docs/signal-paths.svg)](docs/signal-paths.svg)

---

![P3 panadapter with the K3 LCD in the bottom deck, tuned to a CW signal on 40 m](docs/p3-deck-lcd.jpg)


*P3 mode with **Deck: K3 LCD**. The green and magenta lines are VFO A and VFO B. The
LCD shows a 150 Hz CW filter centred on the 700 Hz pitch, with VOX, QSK, AGC-S and ANT1
lit.*

---

## Download

From the [Releases](https://github.com/ldocull/Radio_Head_control/releases) page:

- **`Radio_Head-windows-x64.zip`**: unzip it (right-click > **Extract All**) and run `Radio_Head.exe`
  from the extracted `Radio_Head` folder; running it from inside the zip leaves the
  `rtl-sdr` folder behind. It includes
  `rtl_tcp` for the [RTL-SDR panadapter](#rtl-sdr-panadapter-k3-if-out) in the
  `rtl-sdr` folder.
- **`Radio_Head.exe`** on its own, to upgrade an existing install (put it in place of the old
  one).

Using an RTL-SDR dongle for the first time? Install its WinUSB driver once with
[Zadig](https://zadig.akeo.ie) (see `rtl-sdr\README.txt` in the zip).

On Linux, see [Linux](#linux) for the `.deb` and the tarball.

### Upgrading from K3_P3

Version 2 is the same program under a new name, with Yaesu radios and a list of rigs added.

- **Windows:** put `Radio_Head.exe` in the folder `K3_P3.exe` is in, and start that one. It
  reads the same settings files. Change any shortcut to the new name.
- **Linux:** the `.deb` replaces the old `k3-p3` package. Settings stay in `~/.config/k3_p3/`.
- **Going back:** the last version for Elecraft radios only is v1.22.2. Copy
  `p3_config.json` somewhere safe before upgrading: the old program cannot read a settings
  file in which a Yaesu is the radio in use, and starts with its defaults.

## Linux

The same program runs on Linux (x86_64; built and tested on Ubuntu 22.04 / 24.04, and
expected to work on Debian 12+, Mint 21+ and other current distros with X11 or Wayland).

### Install

From the [Releases](https://github.com/ldocull/Radio_Head_control/releases) page:

- **`radio-head-control_<version>_amd64.deb`** (Debian, Ubuntu, Mint, Raspberry Pi OS on x86):
  `sudo apt install ./radio-head-control_<version>_amd64.deb`. It puts `Radio_Head` in `/usr/bin` and adds
  **Radio Head Control** to the menu. It recommends the `rtl-sdr` package.
- **`Radio_Head-linux-x86_64.tar.gz`** (any distro): unpack it and run `./Radio_Head`, or run
  `./install.sh` to put it in `~/.local/bin` with a menu entry (no root needed).

It needs ALSA (`libasound2`), `libudev1` and OpenSSL 3, which every desktop distro has.

### One-time setup

- **Serial port**: the radio's USB serial cable shows up as `/dev/ttyUSB0` (FTDI) or
  `/dev/ttyACM0`. Pick it in **Setup**. Your user must be in the `dialout` group:
  `sudo usermod -aG dialout $USER`, then log out and back in. For stable names that
  don't move when you plug things in, use the `/dev/serial/by-id/...` path instead.
  If click-to-tune feels slower than on Windows, lower the FTDI latency timer:
  `echo 1 | sudo tee /sys/bus/usb-serial/devices/ttyUSB0/latency_timer`.
- **P3 video**: the USB capture device is a V4L2 camera (`/dev/videoN`). Many capture
  dongles make two nodes (video and metadata); if **video source** 0 shows nothing, try
  the next one. `v4l2-ctl --list-devices` (package `v4l-utils`) shows which is which.
  Your user must be in the `video` group (most distros do this for desktop users).
- **I/Q panadapter**: the sound card list shows ALSA devices. For I/Q, pick the card's
  **`hw:`** device (or `plughw:`) rather than `default` or `pipewire`, so the sound server
  doesn't resample or mix the I/Q, which spoils the image rejection and the calibration.
  Close other programs using that card first. Set the input level with `alsamixer`.
- **RTL-SDR panadapter**: install the `rtl-sdr` package (`sudo apt install rtl-sdr`). It
  brings `rtl_tcp` (found on the PATH automatically) and the udev rules, and blacklists the
  DVB-T TV driver; unplug and replug the dongle after installing it. Zadig is a Windows
  step and is not needed.
- **Stay on top**: works on X11. Most Wayland desktops ignore "always on top" requests
  from apps; if you need it, log in to an X11 session, or start the app with
  `WINIT_UNIX_BACKEND=x11 Radio_Head` to run it through XWayland.
- **Lightning alert sound**: plays through the default output device.

Settings are kept in `~/.config/k3_p3/` (see [Settings files](#settings-files)), so it
doesn't matter which folder the app is started from. A `cty.dat` can go there too.

### Loggers on Linux

N3FJP's programs are Windows programs, but the [N3FJP link](#sharing-the-radio-with-other-programs)
is plain TCP, so there are three ways to log:

1. **N3FJP on a Windows PC on the network.** In N3FJP, turn on its API (**Settings >
   Application Program Interface**, TCP port 1100) and set its rig interface to **None**.
   In this app's **Setup**, set the N3FJP host to that PC's address. Everything works as
   on Windows: spots, the Call field, F-keys, serial numbers.
2. **N3FJP under Wine on the same Linux PC.** N3FJP has its own guides for this:
   [Getting N3FJP Loggers working on Linux](https://n3fjp.com/N3FJPLinuxWA7NCL.pdf) and
   [Mounting N3FJP programs on Linux Mint](https://n3fjp.com/LinuxN3FJP.pdf). Wine
   programs share the Linux network, so once N3FJP runs, turn on its API as above and
   set this app's N3FJP host to `127.0.0.1`, port 1100. Leave N3FJP's rig interface at
   **None**: this app owns the serial port, and Wine's COM port mapping isn't needed.
   This is not supported by N3FJP, and it hasn't been tested with this app yet.
3. **A Linux logger** (CQRLOG, KLog, TLF and others) through this app's
   [Hamlib network server](#sharing-the-radio-with-other-programs): in the logger, choose
   Hamlib rig model **2 (NET rigctl)** at `127.0.0.1:4532`. The logger then follows and
   sets the frequency and mode. The N3FJP-only features (spot relay, Call field, F-keys,
   serial numbers) aren't available this way; use this app's own DX cluster and POTA spot
   feeds instead. WSJT-X uses the same Hamlib server, and logs to your logger directly.

Normally this app opens the radio's COM port itself, because the P3, LCD, filter and
keyer commands it uses aren't in Hamlib. Don't let flrig or another program open that
port at the same time. If a Hamlib `rigctld` must own the port, this app can connect
through it instead (see [Connecting through rigctld](#connecting-through-rigctld)).

### Connecting through rigctld

In **Setup**, set **Radio connection** to **Hamlib** and give the **rigctld host** and
**port** (on the same PC: `127.0.0.1`). Start rigctld with the Elecraft model for your
radio, for example:

```
rigctld -m 2029 -r COM4 -s 38400 -t 4532     (K3;  K3S: -m 2043;  KX3: -m 2045)
```

This app sends its usual Elecraft commands through rigctld's raw command (`w`), so every
feature keeps working, and keys the transmitter with Hamlib's own PTT command. Commands
that the radio doesn't answer (button presses, settings) make rigctld wait for its
timeout, so they can feel slower than over the COM port. If this app's own Hamlib
server is also on, give the two different ports (Setup warns when they match).

## What you need

- **Elecraft K3** connected to the PC by a serial (CAT) port. The default is COM4 at
  38400 baud. You can change this in **Setup**. An **Elecraft KX3** works too: choose
  **Radio: KX3** in Setup (see [KX3](#kx3)).
- *(Optional)* a panadapter source, one of:
  - **Elecraft P3 with the SVGA option** (K3). Its video output goes into a **USB video
    capture device**, which Windows sees as a camera.
  - the radio's **I/Q output** into a **stereo line input** on the PC (**Panadapter:
    I/Q**). On the KX3: the RX I/Q jack, or the PX3's RX I/Q PC jack. On a K3 without a
    P3, an I/Q converter on the K3's IF output should work the same way (not yet tested).
  - an **RTL-SDR dongle** on the K3's **IF OUT** (8.215 MHz, part of the KXV3 option), read
    through the free **rtl_tcp** server (**Panadapter: RTL-SDR**).
  - none: choose **Panadapter: None**, and pick what fills the window with **Deck**.
- *(Optional)* a **WR9R remote antenna switch** (V2, firmware 2.1 or later, TCP port 3628)
  and/or an **Elecraft KAT500** tuner on the network (TCP port 4627).

## First run

1. Click **Setup...** at the bottom left.
2. Pick the **Radio** (K3 / K3S or KX3), then under **Radio connection** either
   **Comm Port** with its **COM port** and **baud rate**, or **Hamlib** (see
   [Connecting through rigctld](#connecting-through-rigctld)).
3. Under **Panadapter**, pick **P3 (video)**, **I/Q (sound card)** (see
   [I/Q panadapter](#iq-panadapter-sound-card)), **RTL-SDR (K3 IF out)** (see
   [RTL-SDR panadapter](#rtl-sdr-panadapter-k3-if-out)) or **None**.
4. With a P3, pick the **video source** the P3 is connected to. With I/Q, pick the
   **I/Q input** and **sample rate**, then calibrate it as described under
   [I/Q panadapter](#iq-panadapter-sound-card).
5. Click **Apply & Save**.

Settings are saved as you change them and restored the next time the app starts.

## Operating

### VFO A and VFO B (top of the window)

The two VFO cards show the frequency to 1 Hz, with the band and mode underneath. VFO A is
green, and VFO B is magenta to match the P3's colour scheme.

- **Mouse wheel over a digit** tunes by that digit: the 1 MHz digit steps 1 MHz, the
  100 Hz digit steps 100 Hz, and so on down to 1 Hz. The digit under the mouse is
  underlined so you can see which one you are tuning. Spin as fast as you like: every
  click of the wheel counts, even before the radio reports back.
- **Mouse wheel elsewhere on the card** steps one K3 tuning step.
- **Click** a card to choose which VFO the mouse tunes on the panadapter.
- **Double-click** a card to type a frequency in kHz and/or pick a band and mode.
  Double-click a band or mode in the list to apply it at once.
- In split, the cards are marked **RX** (A) and **TX** (B).
- **Padlock** (right edge of each card): click to lock or unlock that VFO at the K3
  (`LK` / `LK$`). It is amber when locked, and it also follows the radio's own LOCK
  button. A locked VFO ignores the app: wheel tuning, frequency entry and panadapter
  click / drag / scroll do nothing to it. A and B lock separately.

Between the cards are the front-panel buttons:

| Button | What it does |
|---|---|
| A/B | Swap VFO A and VFO B |
| A>B | Copy VFO A to VFO B. On the K3 its filter (width and shift) is copied too |
| SPLIT | Split on / off (receive on A, transmit on B) |
| SPOT | Spot tone |
| TUNE | Click on, click off. Transmits a carrier at the PWR setting, and is always turned off when you exit the app |
| SUB | Sub receiver on / off (needs the KRX3 sub receiver) |
| PRE | K3 / KX3: preamp on / off, lit from the radio (a Yaesu has its preamp in SUB's place) |
| ATT | K3 / KX3: attenuator on / off, lit from the radio (a Yaesu has its ATT under VFO B) |

Under the centre buttons:

| Button | What it does |
|---|---|
| NR | Noise reduction on / off (K3: taps NR; KX3: holds PRE) |
| NB | Noise blanker on / off (`NB0` / `NB1`) |
| NTCH | Notch on / off (K3: taps NTCH; KX3: holds APF). Lit for the auto or the manual notch |
| XFIL | K3 in CW / CW-R, in NTCH's place: DUAL PB on / off (holds XFIL on the K3). Lit from the K3's own reading (`IC` byte c bit 5). Fine-tune the width with the slider under VFO A |
| APF | KX3, FT-710 and FT-891 in CW / CW-R, in NTCH's place: the radio's audio peaking filter on / off. Lit from the radio's own reading |

All three light from the radio's own state, so a change made at the radio shows too. They
are read when the radio connects, on every band or mode change, and after each click.

**RF power** (the small `50.0 W` readout under ATT on the K3 / KX3; on a Yaesu right of its ATT):
what the radio reports, read every second or two and after a band change. The K3 keeps one
power per band, so the readout follows the band; the KX3 and the Yaesus have one for all
bands. Scroll over it to step it like a VFO (1 W; on the KX3 0.1 W below 5 W, then 0.5 W),
or click it, type a value and press Enter (Esc cancels). Ranges: K3 0-110 W, KX3 0.1-15 W
(3 W on 2 m), FT-710 / FT-891 5-100 W.

With an amplifier in use the readout turns amber and shows **KPA** or **GPA**, and no power
above its limit reaches the radio, whoever asks: this program, Hamlib or the laptop.

- KPA500 (in OPER, or asked for it): **Most drive in OPER**, in Setup, default 24 W. OPER
  waits until a higher power has been lowered to it. Turned above it at the radio's own
  knob, the amplifier goes to STBY; a band change that brings a higher power for that band
  lowers it instead. Out of OPER, the power from before comes back (a K3 with the AUX cable
  and PWR SET = PER-BAND changes between its two powers by itself, and those are kept).
- KPA1500: the same, default 40 W (10 to 100 W). Full output takes 50 to 60 W on some bands.
- GPA100 (AMP button on): **Most drive while on**, default 5 W. Above it, the power is
  lowered to half of it (2.5 W).

At the laptop the readout works the same; the shack holds the limit.

### Filter controls (under the VFO cards)

When the K3 LCD is not on screen, a bar under VFO A shows the receive filter, like the
passband on the radio's own display: audio frequency, higher to the right, over 2 kHz in
CW and 4 kHz in other modes. The tick marks the unshifted centre (the CW pitch, 1.5 kHz
in SSB, 2.2 kHz in DATA), and the width is written in the bar.

- **Drag the middle** to shift the passband.
- **Drag an edge** to move that edge (in AM / FM, where there is no shift, it sets the
  width).
- **Mouse wheel**: up for wider, down for narrower, 50 Hz a click, around the same centre.
- **Double-click** to re-centre it.

The filter is read again on every band or mode change, because the radio keeps one for
each.

**VFO B's filter (K3 / K3S).** The K3 keeps a separate filter for VFO B, so a second bar,
in VFO B's magenta, sits under VFO B and works the same way. The width is set directly
(`BW$`). The K3 has no VFO B form of the shift command, so a shift (dragging the middle or
an edge, or a double-click) goes through **BSET**: the app holds A/B to enter BSET, sends
the shift once the radio reports BSET on, and taps A/B to leave it about a second after
the last change. The bar shows **BSET** while that is happening. If BSET is already on
at the radio, the app uses it and leaves it on. VFO B's filter is read when the radio
connects and when VFO B's band or mode changes (the shift through a brief BSET).

Either side of the VFO cards:

| Button | What it does |
|---|---|
| MIC / LINE (left) | Mic input: the mic or LINE IN, set through the radio's menu (KX3: LINE turns MIC BIAS and the mic's PTT off, MIC turns them on) |
| LVL / GAIN (under it) | Transmit sound level: scroll to step it, click to type a value, both ways as with the power. On the K3 and KX3 it is the radio's MIC knob (0 to 60): **LVL** on LINE, **GAIN** on MIC. FT-891: **LVL** on REAR (menus 16-11 to 16-14, one for each kind of mode), **GAIN** on MIC (16-07 to 16-10, the same way). The FT-710 has both boxes: **GAIN** for the mic and **LVL** for USB (USB MOD GAIN of the mode in use; REAR MOD GAIN when its MOD SOURCE is REAR) |
| CMP | Speech compression, the same way; OFF at 0 (K3 and KX3 0 to 40, Yaesus 0 to 100). On the FT-710 it is PROC LEVEL, which works in LSB and USB only. On a Yaesu scrolling up from OFF goes back to the level it had |
| SPKRS (right) | One or two speakers (CONFIG:SPKRS), set through the K3 menu |

The levels are read from the radio, so a change made at its own knobs shows after a second or
two (not while it transmits). MIC / LINE and SPKRS it cannot report over CAT: those buttons show
what the app last sent ("MIC ?" until the first click). A change made at the radio is not seen. The
radio's display flicks into its menu for a moment when you click one.

### P3 panadapter (P3 mode)

- **Click** anywhere on the display to tune there.
- **Click and drag** to sweep the VFO with the mouse. Updates are throttled to about
  25 per second, and the exact final frequency is sent when you let go.
- **Scroll wheel** steps the VFO up or down.
- A **cursor line and readout** show the frequency under the mouse: yellow for VFO A and
  the markers, magenta for VFO B. The readout includes the sideband offset (±1.5 kHz for
  USB/LSB/DATA).
- **SPAN**: 2K, 10K, 50K, 100K, 200K. On an I/Q or RTL-SDR panadapter, **Ctrl + mouse wheel**
  zooms in and out in finer steps, about the VFO in the middle; on the FT-710's scope it steps
  through the radio's spans. (Not with the P3's picture.)
- **MKR**: Marker A, Marker B, QSY, Markers off. While a marker is on, the mouse moves the
  marker instead of the VFO.
- **SCALE** (left slider, 10–80 dB) and **REF** level (right slider, −170 to +10 dBm).

### Band edges

Lines in the panadapter, whichever source it has: a **red** line at each end of the band, and a
**dashed orange** one where phone begins (**SSB**). On 60 m the red lines mark the segment and
the four channels, and everything outside them is shaded pale yellow. Large red letters say how
much power is allowed where you would transmit: **9W ERP MAX** in the segment (9.15 W ERP),
**100W ERP MAX** in a channel, **OUT OF BAND** elsewhere; in SSB they go by the whole signal, not
the dial. ERP includes the antenna's gain, which the program cannot know. These are the US limits
for an Extra class license; other classes and countries have others. The lines only show the
limits: they stop nothing from transmitting. A signal has width, too: on USB it lies above the
dial. **Setup > Band edges** turns them off.

### The deck

The **Deck** dropdown, in the menu row above the spectrum, chooses what sits under the panadapter:

- **3-Meters**: analog S-meter, power (with peak hold) and SWR meters.
- **K3 LCD**: a compact version of the K3 display described below.
- **None**: nothing, so the panadapter gets the most room.

With **Panadapter: None**, the deck fills the window instead, and has one more choice:

- **K3 LCD**, or **LCD + 3-Meters** with the meters under it. Both grow to fill the window.
- **3-Meters** alone, as large as the window's width allows.
- **None**: nothing but the controls, and the window can shrink to just those. With
  **Gauge: None** too, no meter or LCD readings are polled, so the app asks the radio the least: best for digital
  modes, where WSJT-X and others share the radio through this app.

Each panadapter setting remembers its own deck choice.

**Deck: Audio** is a close-up of the radio's sound, with or without a panadapter:

- On the left the passband: its spectrum, the radio's filter shaded behind it, and a waterfall. In
  CW it closes in on the filter and marks your pitch, so you see how close a station is to zero beat
  and what else is in there.
- On the right the sound itself over the last seconds: the keying in CW, the modulation otherwise.
  The mouse wheel goes from 20 seconds down to a tenth, where single cycles show.
- It is what you hear, after the radio's filter, noise reduction and AGC. It holds while you
  transmit. It needs **Sound from the radio** in Setup; at a laptop it uses the sound of the link.

**Deck: CW Skimmer** reads up to five CW signals at once, the nearest to your VFO:

- Each has a line with its frequency, speed and text, and keeps that line while it lasts. It goes
  dim after a few seconds of silence, and away after 25.
- Click a **call** in a line (they stand out in yellow): the radio tunes to that signal and the call
  goes into the log line, which starts N3FJP's lookup. Click anywhere else in the line to tune only.
- A call in the **CW decode** line can be clicked as well; that fills in the log line and leaves the
  VFO alone. A line stands still while the mouse moves over it, so a word is easy to hit.
- With an RTL-SDR or I/Q it hears 10 kHz each side of the VFO, whatever the filter is set to. With
  the P3's picture or the FT-710's own scope it listens to **Sound from the radio**, so it reads what
  is within the filter: open that up to read more stations.
- Beside the text is who it is. **Blue** is from a spot (N3FJP, DX cluster or POTA, 20 minutes old
  at most, within 200 Hz); it turns **yellow** once the call has been copied, and goes when somebody
  else turns out to be there. Click it like any call. Spots never change the text itself.
- A signal on a CW spot has its line at once. Others get one when they are sure to be CW: a usual
  word (CQ, DE, DX, TU, 5NN, POTA...), or the same call twice. It holds while you transmit. At a laptop the shack PC does the work, and both need v2.8.0.

### The gauge

**Gauge**, next to **Deck**, puts a classic one-needle meter in the upper left corner of the
window, with any deck. In receive it shows the signal. In transmit it shows:

- **Classic-SWR**: the SWR.
- **Classic-PO**: the power, with peak hold (to 150 W; to 15 W on the KX3 and on a K3's 2 m).

It stays in place when the rotator compass comes and goes. In a window too narrow for it there,
it lies over the upper left of the panadapter, and clicks go through it. Each saved rig
remembers its own.

![P3 panadapter with the analog K3 meters in the bottom deck](docs/p3-deck-meters.jpg)

*P3 mode with **Deck: 3-Meters**, reading S8 on the signal at VFO A.*

### K3 LCD

The LCD is shown in the bottom deck when you pick **Deck: K3 LCD**, or fills the window
with **Panadapter: None** and **Deck: K3 LCD** or **LCD + 3-Meters**. It looks like the
K3's own display:

![The K3 LCD filling the window with no P3, during TUNE](docs/no-p3-lcd.jpg)

*No panadapter (**Panadapter: None**, **Deck: K3 LCD**), transmitting with TUNE. The bargraph shows SWR on the
left and RF power on the right, and the filter is 1.05 kHz wide.*

- **VFO A** in large digits to 1 Hz, and **VFO B** below it to 10 Hz.
- **Mode**, and boxed **A** / **B** with the **TX** arrow pointing at the transmit VFO.
- **Padlocks** above the A box and below the B box. Solid when that VFO is locked, faint
  when not. Click one to lock or unlock its VFO.
- **Bargraph**: the S-meter in receive. In transmit it shows SWR on the left and RF power
  on the right.
- **Annunciators**, shown when they are on: **ANT1/ANT2**, **AGC-S/AGC-F**, **PRE**,
  **ATT**, **NB**, **VOX**, **QSK** (full break-in, CW only) and **SUB**.
- **Filter passband**: drawn from the filter's real low and high edges. An unshifted
  filter sits in the middle of the graphic. The middle is the CW pitch in CW, 1.5 kHz in
  SSB and AM, and 2.2 kHz in DATA. **BW** and **SH** show the width and centre in kHz.

The LCD is also a control:

- **Mouse wheel over a digit** tunes VFO A or VFO B by that digit, as on the VFO cards.
- **Double-click a frequency** to type one.
- **Mouse wheel over the passband** changes the filter **width**, or the **shift**
  (centre), by 50 Hz a click. The ▸ marker shows which one the wheel will change.
- **Click the passband** to switch between width and shift, like pushing the K3's knob.
- **Double-click the passband** to re-centre it.

![Mouse over the passband: it is framed, and the marker points at BW](docs/passband-control.jpg)

*With the mouse over the passband it is framed, and ▸ marks BW as the value the wheel
will change.*

### Meters

With the meters or the LCD on screen, the app keeps the K3's meter in **SWR/RF** mode
(`TM0;`), so the power reading is real RF output rather than ALC. It sends this when the
meters are turned on, when the radio connects, and at the start of each transmission.
With the meters off, the radio's METER button works as normal. With **Deck: None** and
**Gauge: None** no meter readings are asked for at all.

### KX3

With **Radio: KX3** in Setup, the app talks to a KX3 instead:

- The A/B, A>B, SPLIT and SPOT buttons send the KX3's own switch codes (TUNE is the same).
- **SUB** becomes **DUAL** (dual watch).
- **MIC/LINE** sets MIC BIAS (menu 135) and the mic's PTT (MIC BTN, menu 082): both off
  for LINE, both on for MIC. The **SPKRS** button is hidden: the KX3 has no such menu
  entry.
- **NR** and **NTCH** hold PRE and APF, the KX3's own NR and notch switches.
- **Meters:** the S-meter comes from `BG`, transmit state from `TQ`, power from `PO`
  (tenths of a watt) on a 0-15 W scale, and SWR from `SW` (KX3 firmware 2.93 or later).
  `TM0` is not sent.
- The **PX3** has no video output. Use the **I/Q panadapter** below, or set
  **Panadapter: None** with **Deck: K3 LCD** for the LCD display.

### Yaesu FT-710

In **Setup**, set **Radio** to **Yaesu FT-710** and pick its COM port (the *Enhanced* one).
The Elecraft's port and panadapter choice are kept for when you switch back.

- **Panadapter: FT-710 scope (USB)** shows the radio's own scope. On the radio, set
  OPERATION SETTING > GENERAL > **SCU-LAN10** to ON, switch the radio off and on and replug
  the USB cable. Windows needs Yaesu's FT-710 USB driver and FTDI's **`LibFT4222-64.dll`**
  beside the program (or in the folder it is started from); Linux needs `libft4222.so`.
  Only one program at a time can read the scope.
- CW and CW-R are called **CW-U** and **CW-L** here, and DATA and DATA-R **DATA-U** and
  **DATA-L**, as the radio calls them (FT-891 too).
- **SPAN** sets the radio's span. The levels are not calibrated in dB.
- For clicks to land, the radio's scope should be on **CENTER**, **SCOPE CTR** (DISPLAY
  SETTING > SCOPE) on **CAR POINT** and **CW FREQ DISPLAY** on **DIRECT FREQ**.
- **AVG** averages the scope: 4 (the default) draws a waterfall line for every fourth frame.
- **TUNE** sends a carrier at 10 W (or less, if the radio is set lower) until it is clicked
  again. It switches the radio to CW and lowers the power, keys only once the radio
  confirms both, and puts the mode and power back afterwards. If CW gives no carrier it
  uses RTTY instead. NTCH is the auto notch.
- **ZIN** is in SPOT's place: it tunes to the CW signal you are hearing (CW only).
- **IPO / AMP1 / AMP2** (the preamp, in SUB's place) and **ATT18 / ATT12 / ATT6 / ATT OFF** (the
  attenuator, beside NTCH) show what the radio has, also when it is changed on the radio. Each
  click goes one further, and neither changes the other. The FT-891 has IPO / AMP and
  ATT12 / ATT OFF.
- **CW messages and keyboard sending** (F1-F10, F12) work in CW. The radio has no command for
  sending text directly, so the app writes it to the radio's **keyer memory 5** and plays
  it, 50 characters at a time, turning break-in (BK-IN) on if it is off. Your own message
  and break-in setting go back 20 seconds after the last CW. If you quit before then,
  memory 5 keeps the last text sent. `*`, `%` and `!` are sent as the letters SK, AS and VE.
- **CW decode** works from the radio's sound: pick its sound input in Setup (see *CW decode*).
- Not there for a Yaesu: SUB, MIC/LINE, SPKRS and the Hamlib
  connection to the radio. (The Hamlib *server*, for WSJT-X and loggers, works as usual.)
- `src/yaesu.rs` translates between the app's K3 commands and the radio. To log both sides,
  start the program with `K3P3_CAT_LOG=1` and look in `cat_log.txt`.

### Yaesu FT-891

In **Setup**, set **Radio** to **Yaesu FT-891** and pick its *Enhanced* COM port. On the
radio: menu **05-06 CAT RATE** the same as the baud rate in Setup (38400 is best), and
**05-08 CAT RTS** to **DISABLE** (with it enabled the radio does not answer). Everything
under FT-710 applies except its scope, and:

- **USB / LSB, CW-U / CW-L, DATA-U / DATA-L:** the FT-891 keeps the sideband in its menus (11-07, 07-07,
  08-12), one setting for all bands, so choosing a mode here changes the menu. For SSB it goes to AUTO
  where that gives the sideband you chose; the other sideband lasts until you change bands, then AUTO
  comes back.
- **Panadapter: RTL-SDR (IF tap)** shows the first IF, 69.450 MHz, from a tap inside the
  radio, 200 kHz wide. It starts with the spectrum swapped, since this IF runs backwards.
  Tune to a steady carrier and click **Calibrate on carrier**. The tap must be buffered or
  lightly coupled, and protect the dongle while transmitting. WR9R's has the **IFace** buffer
  board from TSP, installed as its maker describes:
  [tspelettronica.com](https://www.tspelettronica.com/en/2020/04/12/panadapter-sdr-per-ft-891/)
  (opening the radio is at your own risk). The dongle setting is
  **Tuner (V4)** for every model of dongle.
- **CW messages** need **04-11 CW MEMORY 5** set to TEXT and **04-01 KEYER TYPE** not OFF
  (both as they come). KEYER is switched on if it is off, and put back with break-in. This radio has no
  command to stop a memory: Esc drops what is still waiting, but up to 49 characters
  being sent carry on. Touch the paddle to stop them at once.
- VFO B's mode cannot be set over CAT, and receive is always on VFO A.

### Rigs

The **Rig** list at the top of **Setup** switches between saved rigs. Set up a radio, click
**Save as...** and name it; then set up the next one and save that too. Picking a rig changes
the radio, its connection, panadapter, deck and RTL-SDR or sound card settings together, and
reconnects. The title bar and the taskbar start with the rig in use, with **(remote)** after
it on a laptop. Each rig keeps what you change while it is in use. The window, logger, spots, CW
messages and rotator settings are shared; the sound devices and amplifiers belong to each rig.

### Remote: the radio at another PC

Use the radio in the shack from a laptop elsewhere in the house. Both PCs run this program, in
the same version: the one at the radio is the **base**, the laptop the **remote**. So far:
**control, meters, spectrum, sound both ways, CW (decoded and sent), TUNE, voice, and WSJT-X,
VARA and the like running on the laptop.**

1. At the base, in **Setup** under **Remote**, type a password and tick **Share this radio**.
   The line below shows this PC's address. Windows may ask whether to let the program through
   its firewall: allow private networks. If the laptop later says the base "does not
   answer", see whether that PC's address has changed (reserve it in your router), and that
   its firewall lets TCP and UDP port 4540 in on the kind of network Windows says you have.
2. On the laptop, in **Setup**, set **The radio is** to **at another PC**, and type that address
   and the password. **Apply & Save**, then **Save as...** to keep it as a rig.

- The remote takes over the base's radio type and panadapter. A P3's picture is not sent.
- Span, deck, levels and markers are the laptop's own, except an FT-710's span, which is the
  radio's. Both PCs can tune at any time.
- CW is decoded at the base, and shown at both.
- **Sound:** pick **Sound from the radio** under **Radio and video** in Setup at the base (CW decode listens to it too; each saved rig has its own). The
  laptop plays it on its default output or another **Speaker**; **Mute** and the volume are at the
  bottom of its window. **Sound to WSJT-X** sends a second copy, at full level and also while
  muted, into a virtual audio cable for a program on the laptop. It is a little
  behind, more on a poor Wi-Fi, and goes uncompressed (16-bit mono, under 2 Mbit/s) over UDP, on
  the same port number. The base sends silence while the remote has voice, data or TUNE keyed, so
  that the radio's own transmission does not come back.
- **Transmitting** is off until **The remote may transmit** is ticked in Setup at the base. Then
  TUNE, the F-key messages and keyboard sending work at the remote; Esc and Stop end them.
- **Sidetone:** the laptop makes its own for CW and TUNE sent from it, once the radio transmits, at
  the radio's pitch and keyer speed (**Sidetone** in Setup there turns it off).
- **Watchdog:** while the remote transmits it says so ten times a second. When the base hears
  nothing for half a second (300 to 1000 ms, in Setup there), it puts the radio back to receive,
  and nothing is keyed until the remote has let go and starts again. It does the same when the
  connection ends, when the remote's window hangs, when voice or data comes without its sound,
  after 60 seconds of TUNE and after 5 minutes of anything else. The base itself must be running for this: as a last resort, also set the radio's own
  time-out timer (TOT) if it has one. An FT-891 cannot be stopped in the middle of a CW memory
  (see above), so up to 49 characters may still go out.
- **N3FJP** stays at the base, and answers on the laptop's localhost as if it ran there (**N3FJP: The
  one at the shack PC** in Setup; turn it off to use one on the laptop). Radio Head's N3FJP link
  there keeps host `127.0.0.1`, port 1100. WSJT-X on the laptop keeps its usual reporting setting,
  UDP server `127.0.0.1`, port 2237 (the secondary server's 2333 is carried too): N3FJP at the base needs **Listen for WSJT-X** (Settings >
  Application Program Interface) to log its contacts and colour its calls; when nobody listens
  there, Radio Head logs them through N3FJP's API instead. A call picked in WSJT-X on the laptop
  goes in the log line either way, so that the earlier contacts with it show. If N3FJP, JTAlert or GridTracker on the laptop has one of these
  ports, Setup says so. F-keys pressed in N3FJP's own window send CW from the base only.
- **Sound** (laptop's Setup): full, 16 kHz (about a third: everything up to 7 kHz) or 8 kHz
  (about a sixth: up to 3.6 kHz, enough for SSB and digital modes), both ways. Filtered before
  it is sent and after it arrives, so nothing folds back into the band. At full rate the sound
  takes about 1.6 Mbit/s each way, its copy against Wi-Fi losses included.
- **Late and lost sound**: each 5 ms packet also carries a copy of the one sent 25 ms before.
  A missing packet is waited for as long as the player's buffer can cover it (Wi-Fi often
  delivers late rather than never), then filled from its copy, and only then with silence.
- **Minimized**, the laptop asks the base for no spectrum, meters or LCD, so the sound has
  the network to itself; they come back with the window. Sound, CAT, decoded CW and PTT go
  on as before.
- **Link, last 30 s** (a line on the laptop's window): for the sound received and the sound
  transmitted, the share of 5 ms pieces lost (played as silence), late (came after that),
  saved by their copy, how often the player ran dry, and the buffer it keeps.
- **Spectrum** (laptop's Setup): all the pictures the base makes, 8 or 2 a second, or Off, to
  spare a slow network (each picture is up to 4 kB). With Off the deck shows instead; the sound
  is the same in every case.
- **Antennas** and **KAT500:** the laptop has the buttons the base's rig has. The windows show the
  base's antenna switch and KAT500, and need no addresses. A click there is a request: the base carries it out while the radio is receiving,
  after a band change has settled (2 seconds), and the button lights when the switch or KAT500
  reports it. It holds until the next band change; then the K3 (direct connect) or the base's
  band table has its say again. The KAT500 itself remembers its port and mode for each band.
  A request held back for 30 seconds, or still waiting when the band changes, is dropped.
  The KAT500's **TUNE** needs **The remote may transmit**, and the watchdog stops it, and the
  radio, when the base hears nothing from the laptop.
- **KPA500:** the laptop's **AMP** button opens the base's amplifier: OPER and STBY, power, SWR,
  temperature and faults. The base puts it in standby when the watchdog had to unkey the radio, and
  when the laptop goes while it is using the amplifier (it put it in OPER, or transmitted with it).
- **Voice:** at the base, under **Radio and video** in Setup, pick **Sound to the radio** (the output WSJT-X
  uses there; on an FT-710 *USB Audio CODEC*). In LSB, USB, AM and FM the laptop then has a **PTT**
  button: click to talk, click again to stop. With **SPACE talks** ticked, hold the space bar
  instead; it does nothing while a box is being typed in or another window is in front. Set
  **Mic** by the bar beside it and the radio's ALC. The microphone is open in these modes, so
  that the first word is not lost, but sends only while PTT is on. The laptop's speaker is
  silent meanwhile. On an FT-710 leave **MOD SOURCE** on AUTO (as it comes): keyed by CAT, it
  takes the sound from USB. A K3 or KX3 must be set to its line input.
- **WSJT-X, JS8Call, VARA on the laptop** need one virtual audio cable, such as the free
  [VB-CABLE](https://vb-audio.com/Cable/) (Windows only lets programs choose sound devices that have a driver, so it cannot be
  part of this program). It serves both directions: no received sound goes into it while the
  program transmits.

  | | In Radio Head's Setup on the laptop | In the program |
  |---|---|---|
  | Receive | **Sound to WSJT-X** = *CABLE Input* | sound input = *CABLE Output* |
  | Transmit | **Sound from WSJT-X** = *CABLE Output* | sound output = *CABLE Input* |
  | Rig and PTT | **Enable Hamlib server** | rig *Hamlib NET rigctl*, `127.0.0.1:4532`, PTT by CAT |

  A line near the bottom of the laptop's window shows each part live: programs on Hamlib, the
  received sound going into the cable, what is heard at its other end (in receive the same sound
  coming round: the cable works), and PTT. **monitor** plays what the program sends on the
  laptop's speaker, with its own level; all the way left is off.

  Little sound is kept waiting (45 ms to begin with, more only as the network needs it), as VARA
  and ARDOP need quick turns between sending and receiving. On Windows, set the cable and the
  sound interface to 48000 Hz on both PCs.
- **Disconnect remote** at the bottom of the base's window sends the remote away and keeps it out
  until **Allow remote** is clicked. After a dropped connection the remote tries again by itself.
- One remote at a time, from private (home network) addresses only. The password is never sent,
  but what follows it is not encrypted. Do not forward the port (4540) to the internet.

### 2 m

For a KX3 with the KX3-2M module, a K3 / K3S with the K144XV, or a transverter set up in the
radio: in **Setup**, under **Radio**, tick **2 m**.

- **2 M** then appears with the band buttons. The radio has no band code for it, so the app
  goes there by frequency: to where VFO A last was on 2 m since the app started, else 144.200.
- WSJT-X (Hamlib), N3FJP and typed frequencies may go to 144-148 MHz.
  While the box is not ticked they are refused, as a radio without the band would go to
  another one instead.
- Above 100 MHz the readouts drop the last digit, as the KX3 does: 144.200.00.
- The power meter scale is 0-12 W on a K3. A KX3 keeps its 0-15 W scale (the KX3-2M gives
  about 3 W).
- The HF antenna switch, KAT500, GPA100 and ATU-100 are left as they were on the last HF band: the
  2 m signal does not go through them. The GPA100 is never keyed over Bluetooth above 6 m. If
  its KEY jack is wired to the radio, put the amp in standby on 2 m: the radio keys it then.

### I/Q panadapter (sound card)

With no P3, the app can draw its own spectrum and waterfall from the radio's **I/Q
output**. On the KX3 that is the RX I/Q jack, or the PX3's **RX I/Q PC** jack (the same
signals, passed through, so the PX3 keeps working). It works the same with Radio set to
K3 or KX3; only the I/Q source differs. The steps below are for the KX3; with a K3, skip
step 1 and connect the I/Q converter's output instead.

1. Set the KX3's **MENU: RX I/Q** to **ON**.
2. Connect the I/Q jack (2.5 mm stereo) to a **stereo line input** on the PC. Most mic
   inputs are mono and will not work. Left = I, right = Q.
3. In Setup, choose **Panadapter: I/Q (sound card)**, then the **I/Q input** and the
   **sample rate**. The display is about as wide as the sample rate: 48 kHz shows about
   48 kHz, 96 kHz about 96 kHz, 192 kHz about 192 kHz. **Device default** uses the
   rate set for that input in Windows. To use another rate, set the input's format to
   match first (Sound settings > Recording > Properties > Advanced).
4. Use **AUTO** above the REF slider to bring the noise floor near the bottom. **REF**
   sets the level at the top, in dBFS. **RANGE** sets the dB from top to bottom.

The display is centred on the VFO the mouse is tuning (click a VFO card to choose): VFO A
as on the P3, or VFO B. Spot flags, click and drag tuning, and the wheel work as on the
P3, and the **SPAN** buttons change the view. The kHz scale runs along the top of the
spectrum.

**Passband bars**, like the P3's, show where each receiver is listening: green for VFO A,
violet for VFO B. They are placed by mode (above the dial in USB and DATA, below it in LSB,
centred in CW, AM and FM) and sized from the radio's filter, so they follow the filter
control and the radio's own WIDTH and SHIFT. The VFO being tuned always has one; the other
VFO's bar shows too in split, or with the K3 sub receiver on.

Drag the line where the spectrum meets the waterfall up or down to share the height between
them (from 10% to 90% spectrum); the app remembers it. Double-click the line to go back to
the default, 40% spectrum.

![The I/Q panadapter on a KX3: spectrum and waterfall across 50 kHz of 20 m CW, with spot flags and the KX3 meters](docs/iq-panadapter.jpg)

*A KX3 with the PX3's RX I/Q output into a sound card at 192 kHz: a 50 kHz span of 20 m
CW, with spot flags on their signals and the KX3 meters (0-15 W) in the deck.*

Getting it right, in this order:

1. **Swap I/Q** (on the SPAN row): tune VFO A up. Signals should slide **left**, and
   in-band activity should show on the correct side of VFO A. If not, tick Swap I/Q.
   While the display is mirrored, everything else looks wrong too: offsets seem to double
   and spot flags miss their signals.
2. **Offset, per mode** (Setup): the radio may move its oscillator by the CW pitch or the
   SSB passband, so the centre is set separately for each mode. Tune VFO A exactly to a
   steady carrier (WWV, a beacon) and click **Centre on carrier**. Do this once in each
   mode you use.
3. **Learn** (on the SPAN row) learns how much image each frequency leaks, and
   **Image fix** applies the correction. Press Learn on a busy band, ideally with strong
   signals on both sides of VFO A. It stops by itself once the correction settles: a few
   seconds with plenty of signals, up to a minute with few. The result is saved and used
   on every band from then on, because it belongs to the sound card and the radio, not
   the band. It also fixes what a single gain and phase trim cannot, such as a sound card
   that samples left and right a fraction of a sample apart (an error that grows towards
   the edges). Changing Swap, Gain or Phase clears it: press Learn again.
4. **Gain / Phase** (on the SPAN row and in Setup) are manual trims, applied before the
   image fix. With a learned image fix they can usually stay at 1 and 0 (the **0**
   button resets them).

**Markers.** **MKR A** and **MKR B** work as on the P3, but the app keeps them. Each
button turns its marker on (where it was left; the first time, on its VFO) and makes it
the active one; clicking the active one again turns it off. Both can be on screen, and
clicks and drags on the display move the active one. **QSY** tunes VFO A to marker A when
MKR A is active, or VFO B to marker B when MKR B is active. **MKR OFF** hides both
(they come back where they were left) and QSY then does nothing.

**Input check** in Setup shows the left and right levels and their correlation. Real I/Q
has both channels at about the same level and a correlation near 0. Near +1 or -1 means
both channels carry the same signal (a mono input or cable), and nothing can remove the
mirror images then.

A good sound card matters: a cheap input shows a higher noise floor and stronger images.
Expect a small dip and spike right at the centre; this happens with any I/Q panadapter.

### RTL-SDR panadapter (K3 IF out)

A K3 or K3S without a P3 can feed the same display from an inexpensive **RTL-SDR**
dongle on its **IF OUT** jack: the 8.215 MHz first IF that the P3 itself uses (part of
the KXV3 option). The IF stays at 8.215 MHz on every band, so the dongle never retunes;
the display follows VFO A as before. The dongle makes its own I/Q, so there are no mirror
images to learn and no gain or phase to trim.

The app talks to the dongle through **rtl_tcp**, the free server that comes with the
RTL-SDR tools:

1. Install the dongle's **WinUSB** driver once with **Zadig** (the standard step for any
   RTL-SDR software).
2. Connect the dongle to the K3's IF OUT.
3. Get rtl_tcp. The release zip **`Radio_Head-windows-x64.zip`** already has it: unzip it
   and `rtl_tcp.exe` is in the `rtl-sdr` folder beside `Radio_Head.exe`. Otherwise, from the
   **RTL-SDR Blog** driver release for Windows x64 (`rtlsdrblog/rtl-sdr-blog` on GitHub,
   V1.4.1), copy `rtl_tcp.exe` **and `rtlsdr.dll`** from its `x64` folder into a folder
   named **`rtl-sdr`** beside `Radio_Head.exe`. The app starts it by itself (no window) when the
   panadapter starts, and closes it again when it stops. (`rtl-sdr\` is ignored by git.)
4. In Setup, choose **Panadapter: RTL-SDR (K3 IF out)** and set:
   - **rtl_tcp**: host:port, default `127.0.0.1:1234`. rtl_tcp can also run on another
     PC: give that PC's address and start it there yourself.
   - **Start rtl_tcp automatically** (on by default; this PC only). Leave the path empty
     to use the `rtl-sdr` folder, or give the full path to `rtl_tcp.exe`. Setup shows
     whether it was found. An rtl_tcp you started yourself is used and left running.
   - **IF frequency**: 8,215,000 Hz for the K3 (the **K3** button sets it).
   - **Dongle**: **Direct Q (V3)** for an RTL-SDR Blog V3, which reaches HF through
     direct sampling on the Q branch; **Tuner (V4)** for a V4, which tunes HF itself.
   - **RTL AGC**: the RTL2832's own AGC, on by default.
5. Click **Apply & Save**.

If the connection drops (rtl_tcp closed, dongle unplugged), the app keeps retrying every
few seconds and carries on when it can; the status bar says what it is waiting for.

Then calibrate:

1. **Swap I/Q** if signals move the wrong way as you tune (the IF may be inverted).
2. **Calibrate on carrier** (beside the IF frequency in Setup), once: select a
   narrow CW filter (400 Hz; not 250, which a K3 may treat differently on WWV), tune VFO A exactly to a steady carrier such as WWV, in CW, and click it. The IF frequency is
   corrected so the carrier sits on the centre line. This takes up the K3's and the
   dongle's small frequency errors (often around 100 Hz) for every mode at once.
   A cheap dongle drifts as it warms up. The SPAN row shows by how much, measured all the time
   against the radio's own sound on whatever is in your filter, in CW and SSB (it needs **Sound
   from the radio** in Setup, and about 20 seconds on one frequency). **ZERO** puts the display
   and the CW skimmer right at once: press it after a cold start, on the 400 Hz filter. **Compensate** keeps them right by itself, from what it
   measures in CW. A click on the correction beside it takes it out.
   The radio is never touched.
   A radio may move its IF for a wide crystal filter, and the whole picture jumps when the width
   passes that point. A K3 does: with the 400 Hz and 2.1 kHz filters some 650 Hz one way in CW and
   450 the other in CW-R. Setup > I/Q trims has **CW filter wider than ... moves signals: CW, CW-R** for it
   (per rig, 0 unless you fill it in). To set it, calibrate as above, stay on the carrier, open the
   filter past that width and click **Measure the jump**, in CW and again in CW-R.
   The narrowest filter has its own pair of numbers under it, for when it sits elsewhere too: the
   text over them says how to find them. Use a station on a ham band for these, not WWV: a K3's 250 Hz
   filter was seen to sit elsewhere at 10.000 MHz only. With this filter in use **Compensate** waits
   and **ZERO** is greyed out.
3. **Centre on carrier** (per mode) is only for any small difference left in one mode.

The per-mode offsets start at **+1500 Hz** for
USB and DATA, **-1500 Hz** for LSB and DATA-R, and **0** for CW, AM and FM, and are kept
separately from the sound card's.

How it works: the dongle samples at 1.024 MS/s, tuned 200 kHz above the IF so its own DC
spike is off to one side. The app shifts the samples back, filters them, and keeps every
fourth: 256 kHz of clean I/Q centred on the IF, enough for the 200K span with about 8 Hz
resolution. The spike is filtered out with everything else outside the band.

⚠ **Keep the dongle's bias tee off.** The V3 can put 4.5 V DC on its antenna jack, which
would go into the K3's IF output. The app always sends "bias tee off" when it connects.

With a V3 in direct sampling, the 8-bit samples and no tuner gain make it less sensitive
than in its normal mode. If weak signals barely show, a small broadband preamp (about
20 dB) between the K3 and the dongle helps. A low-pass filter (10–15 MHz) keeps signals
near 20.6 MHz from folding onto the display.

### Other

- **Amplifiers, per rig**: each amplifier's Setup section starts with **Use with this rig**
  (kept per saved rig). Unticked, the program leaves that amp alone: no AMP button, no drive
  limit, no connection (the GPA100's Bluetooth is let go when you switch to a rig without it).
  Tick the GPA100 on a QRP rig (the KX3) and the KPA500 on the rig it is cabled to (the K3).
- **KPA500 window**: its own window, like Antennas (the AMP button opens it). It can go to
  another screen and opens where it was last, unless that screen is gone, and has its own
  **Stay on top**. The power bar is green to 500 W, yellow to 600 and red above; a line and
  the figures hold the peak and fall slowly. In OPER the 3-Meters and Classic-PO power
  scales go to 700 W and show the amplifier's output, and the SWR scales its SWR. **OFF** puts the
  amplifier in standby and switches it off once nothing is transmitted; **ON** switches it on
  again (its rear switch has to be on).
- **Gather windows** (Setup, beside Apply & Save): brings this window and those of the antenna
  switch, KAT500, KPA500 and ATU-100 to the top left of the main screen, for one lost on a screen no longer there.
- **App Audio Interface** (shack PC's Setup, under Radio and video, per rig): WSJT-X, VARA,
  fldigi and the like stay on one virtual audio cable whatever radio is in use, and Radio
  Head carries the sound to and from that radio.
  - **Sound to apps**: the output the apps hear (VB-CABLE: *CABLE Input*). Its other end is
    then filled in at **Sound from apps** (*CABLE Output*). One cable does for both ways: no
    received sound goes into it while an app transmits. None: the apps use the radio's sound
    devices themselves.
  - It needs **Sound from the radio** and **Sound to the radio** set for the rig.
  - In every app, once: input *CABLE Output*, output *CABLE Input*, radio and PTT by Hamlib
    NET rigctl at 127.0.0.1:4532. An app's sound goes to the radio only while it has PTT on
    through Hamlib; PTT by a COM port or VOX does not count.
  - PTT goes with the radio's input: on **MIC** an app's PTT is refused, so that no open mic
    goes out in place of its tones. Programs need **LINE** on a K3 / KX3, **REAR** on an
    FT-891 (the button left of VFO A, read from the radio; menu 11-05 in SSB, 08-09 in DATA)
    and MOD SOURCE AUTO (or USB) on an FT-710. With an FT-891 whose interface is on the mic
    jack, tick *apps may transmit on MIC too* in Setup (shown while the radio is on MIC).
  - With **SPLIT** on and the two VFOs on different bands, TUNE (the KAT500's too) and every
    app's PTT are refused, on every rig, and a red line says so: the radio would transmit into an
    antenna set for the other band. The mic's PTT, CW and the radio's own buttons are not stopped.
  - A line in the window shows the apps on Hamlib, both sound levels, PTT, and why an app
    cannot transmit.
  - **SignaLink users: disconnect its PTT line**, with any radio. A SignaLink keys the radio by
    itself when it hears sound. Here CAT keys the radio, and with both the transmit power can
    click or drop out each time the SignaLink lets go. Disconnect the PTT line inside the
    SignaLink (at its jumper block or plug-in module), so that it carries sound only. A DigiRig,
    or a radio with its own USB sound, does not need this.
  - FT-891: for digital modes the radio must be on USB: DATA BFO (08-12) comes set to LSB, and
    SSB BFO (11-07) AUTO is LSB on 40 m and below.
- **Sound to this PC** (Setup, under Radio and video, per rig): plays **Sound from the
  radio** on this PC's speaker or headphones, in transmit too: the radio's sidetone and MON come
  through as the radio puts them out (set them there), so QSK works as on the radio. Volume and
  **Mute** sit in the bottom bar. The output that feeds the radio is never offered.
- **crash.log**: if the program fails, what went wrong and where is added to `crash.log`
  beside the settings file (on Windows the folder the program runs from, next to
  `p3_config.json`; on Linux `~/.config/k3_p3/`), with the time (UTC) and version. Send it
  along with a report. It starts again once it reaches 1 MB.
- **ptt.log**, beside `crash.log`: when a program keyed the radio, whether the radio took it,
  and when it transmitted without being keyed from here. New with every start. On a Yaesu
  the app looks 0.1 s after keying by CAT whether CAT holds the radio, and keys again if not:
  an interface that keys by sound (SignaLink) lets go in every dip of the sound.
- **CW decode**: a ticker of decoded CW, shown in CW and CW-REV only, over a little more than half
  the window's width so that the newest text stays in sight.
  Turn it on with the **CW Decode** button. In other modes the line goes, the decoder is
  turned off (no `TB;` polling) and the text is cleared; back in CW the line returns, and
  the decoder comes back on if it was on before.
  - The app decodes CW itself, from the radio's received audio, on any radio. In **Setup**,
    under **Radio and video**, **Sound from the radio**, pick the sound
    input that carries the radio's audio: on an FT-710 the one its USB cable brings (usually
    *USB Audio CODEC*), on an FT-891, K3 or KX3 the one its interface or cable is on. The
    level shows below it while CW Decode is on in CW. With no input picked, a K3 or KX3 shows
    the text of its own decoder (`TB;`); a Yaesu has none.
  - It follows the strongest tone within 300 Hz of the radio's CW pitch and the sender's
    speed (8 to 50 WPM, shown beside the button), prints nothing on plain noise, and does not
    listen while the radio transmits. Text comes about two characters behind the sound.
    WSJT-X can use the same input at the same time.
- **Antennas** and **KAT500**: the WR9R antenna selector (5 antennas) and the KAT500 tuner remote,
  each in its own window. Tick **Use with this rig** in Setup, under **Antenna switch: WR9R** and
  **Tuner: Elecraft KAT500**, for each one you have (kept per saved rig). Unticked, there is no
  button for it and no connection to it. Coming from version 2.4.1 or earlier, both are ticked
  for every rig if there is a `station_config.json`.
  - Each window opens where it was last, unless that screen is gone, and has its own
    **Stay on top**.
  - **Switch IP**, then **Save**: the switch's address or host name (e.g.
    `wr9r-switch-bbcc.local`). The app holds a TCP link to the switch's control channel
    (port 3628, switch firmware 2.1 or later). The switch reports every change at once,
    whoever made it (front panel, web page, K3 band input), so the buttons, names and
    the status line follow it with no polling. Button names come from the switch.
  - **Direct connect to the K3** (ticked by default): the switch and KAT500 are wired to
    the K3 and follow its band on their own. It is one setting for both, shown in each window.
  - Unticked (IP connected only), a band table appears in the Antennas window (with no
    antenna switch, in the KAT500's, each row a group of bands): one row per antenna, named like
    the switch buttons. Click cells to pick each antenna's bands (160–6 m, one antenna
    per band) and the KAT500 antenna (1–3) and mode (AUTO / MAN / BYPASS) to use with
    it. When the K3's band (VFO A) changes, the app selects that antenna and sets the
    KAT500. The current band and its antenna are highlighted, and a status line shows
    the last change.
  - IP connected, the app also sends the KAT500 the band (`tuner::meter::Band::40m`) and
    VFO A in kHz (`tuner::meter::Frequency::7074`). The band and frequency go first on a
    band change, and the frequency again once VFO A has been still for 0.4 s.
    Elecraft's KAT500 remote server ignores these two lines. With
    [KAT500 Server](https://github.com/ldocull/KAT500_Server) instead, the KAT500 switches
    band and recalls its tuning memory for the frequency at once, with no RF.
  - **KAT500** IP and **Port**, then **Save**: port 4627 (the default) for Elecraft's
    KAT500 remote server, 4628 for KAT500 Server. The title above its buttons shows which
    one is connected. With KAT500 Server, a KAT500 fault shows in red, and the status
    line says if the tuner is not answering.
  - **Log KAT500 traffic** writes every line sent and received to `kat500_log.txt`, next
    to `station_config.json`.
- **AMP**: a **Xiegu GPA100** amplifier over its built-in Bluetooth follows VFO A's band
  (the same link as [GPA100 Server](https://github.com/ldocull/gpa100_server), built in).
  Link it once in **Setup**, under **Amplifier**:
  1. On the amp, turn Bluetooth on (short-press **BT**) and set its channel to
     **BLUETOOTH** (in **[A]** automatic mode, long-press **AUTO**, pick BLUETOOTH, **OK**,
     **EXIT**). Disconnect GPA100 Server, an IC-705 or any phone app from it: the amp
     takes one Bluetooth connection at a time.
  2. Click **Scan**. The amp shows in **bold** as `XG_GPA100`. Click **Connect**.

  The **AMP** button then turns the link on and off: green once the amp has been
  heard from, amber before that (hover over it to see what it is doing). The app sends VFO A's frequency at once on a band change, and at most
  twice a second while tuning. **PTT over Bluetooth** also sends TX on and off; it
  arrives a little after the radio keys, so for digital modes and anything timing
  critical wire the amp's **KEY** jack to the radio's PTT output and leave it off.
  With an **Elecraft KPA500** the same button opens its window instead. Connect a USB serial cable
  from this PC to the amplifier's **RS232 PC** jack (straight through, not the XCVR jack), and pick
  its COM port in **Setup**, under **Amplifier: Elecraft KPA500** (each saved rig has its own). The
  radio keys the amplifier and sets its band as before. **OPER** is carried out only while the radio
  is receiving and the amplifier has no fault; **STBY** at once.
- **KPA1500** (new, written from Elecraft's documents and **not yet tried on a real one**: reports
  are welcome). Tick it in **Setup**, under **Amplifier and tuner: Elecraft KPA1500**, in the
  KPA500's place, and choose:
  - **USB**: a cable from this PC to its Host PC port; pick its COM port. Speed 230400 unless it
    was changed.
  - **Network**: its address and port (1500). It takes one program at a time this way, so end
    KPA1500 Utility's network connection first.

  Tick **Simulation** there to see and try it all without the amplifier: a pretend one in the
  program, marked as such, that gives watts while the radio transmits. Your radio is real, so have
  any real amplifier off. Leave it unticked with a real KPA1500.

  The **AMP** button opens the KPA500's window with the tuner added: **ANT 1** / **ANT 2**, **ATU**
  (in line), **BYP** (bypassed) and **TUNE**, a full search. These wait until the radio receives.
  **TUNE** only starts the search: key the radio yourself, with 20 to 50 W, until it ends. Faults
  are shown in words. Power scales go to 2 kW. The laptop has it all too.
- **Tuner**: an **ATU-100** antenna tuner with the
  [ESP32 module](https://github.com/ldocull/atu100-esp32) and its Bluetooth firmware, on its own
  Bluetooth link beside the GPA100's. Link it once in **Setup**, under **Tuner: ATU-100**: tick
  **Use with this rig**, click **Scan**, then **Connect** next to `ATU-100`. The app
  reconnects to it at the next start.
  - It is sent the frequency the radio transmits on (VFO A, or VFO B in split), at once on a
    band change and at most twice a second while tuning, and sets the L and C it saved there.
  - The **Tuner** button (green when linked, amber while connecting) opens its window: SWR, power,
    L and C, and **TUNE**, **BYPASS** and **AUTO**. **TUNE** only starts the tune: you key the
    radio for it, at low power and with the amplifier not amplifying.
  - It takes one Bluetooth connection, and the newest wins. Two programs (this one and GPA100
    Server, say) would keep taking it from each other, so **Disconnect** it in one of them.
  - From a laptop (**at another PC**) the tuner follows at the base, but has no window there.
- **Stay on Top**, and a **Light / Dark** theme.
- The status bar shows TX/RX, the CAT connection, and the P3 video or I/Q input
  connection.

### Antenna analyzer

**Antennas > Antenna Analyzer** plots the SWR over part of a band, with the radio's own TUNE carrier.
The Antennas menu also opens the **Antenna Selector** and the **KAT500**.

- Set the middle and the range, or the start and the end, or click **Whole band**. The middle follows
  VFO A until you type one. Power (5 W at first, 20 W at most, 5 to 10 W on a Yaesu) and range are remembered.
- **Listen first: SWEEP transmits.** The radio goes to CW at that power, TUNE comes on, and VFO A steps
  through the range with about 40 readings, about 10 to 20 seconds. **CANCEL** or Esc stops it.
- Afterwards the frequency, mode and power are put back. Your call can be sent in CW at the end.
- It stays within the US band edges, 500 Hz inside them; a sweep reaching past is cut. 60 m and 2 m
  are left out. **The edges are those of the whole band: your license may allow less.**
- The frequency is read back with every reading. If the VFO is turned, the radio stops answering or
  anything else is wrong, it goes to receive.
- It does not start in SPLIT, with RIT, XIT or the clarifier on, or with an amplifier in operate.
- FT-710 and FT-891: a radio that stays on its frequency while it transmits is keyed anew for each
  reading, with half as many readings; that takes longer. The FT-710's own tuner is switched off for
  the sweep and on again.
- The KAT500 or the ATU-100 is put in bypass for the sweep, to show the antenna itself, and back
  afterwards. Bypass a tuner inside a K3 or KX3 by hand.
- The GPA100's Bluetooth link is turned off for the sweep and on again afterwards. **Bypass the amplifier
  at its front as well:** a cable from the radio can key it without that link. The window reminds you.
- With the K3's CONFIG:TUN PWR at a fixed power, TUNE gives that power and not the one set here. The
  program says so and asks first; it does not change that setting.
- The radio has to be on a COM port of this PC.
- On an FT-710 the low end is coarse: below about 1.6 : 1 its meter drops nearly to the bottom, so read
  the 2 : 1 edges and the middle of the dip, not the exact lowest figure.
- Each sweep's talk with the radio is kept in `analyzer.log` beside the settings file (the one before
  in `analyzer-before.log`). If a sweep ever hangs or stops for no clear reason, send that file.

### Rotator compass (PstRotatorAz)

A compass at the window's right edge, above the spectrum, shows where the antenna points,
with buttons to turn it. It talks to **PstRotatorAz** over UDP:

- **Orange**: the antenna's actual heading. **Green**: the bearing N3FJP looked up for the
  call in the log line (or, with none, the heading PstRotatorAz is turning to). Both show
  as numbers beside the compass. N is at the top, with degrees marked every 30.
- **Setup > Rotator > Shown as: Meter** shows it as a needle over a straight scale, after the old
  CDR control boxes, with north in the middle (or south, by its checkbox). The gauge at the left
  then becomes its twin, and **Stay on Top** and the theme move into a **View** menu. The green mark is
  the bearing to turn to. In a narrow window the gauge keeps its smaller, older form.
- **OVERLAP** lights while a rotator with 450 degrees of travel is in its last 90. Set where it stops
  counter-clockwise, South or North, in Setup > Rotator. The heading alone does not tell, so the
  program goes by the way the antenna turned: started in that quarter, it knows once the antenna
  has left it, or if it is still where it was last time.
- **Only on the rotator's bands**: in **Setup**, under **Rotator**, tick the bands your
  rotatable antenna covers (40 M to 6 M, and 2 M; 20, 15 and 10 M to start with). On a band not
  ticked (VFO A's) the compass is greyed out and nothing turns, even in AUTO. If the
  antenna is still turning when you change band, the compass stays lit, with **STOP**,
  until it stops.
- **AUTO / MAN**: in AUTO the rotator turns to each new bearing N3FJP looks up. In MAN it
  turns only on **GO**. **STOP** always stops it: it sends STOP and also tells PstRotatorAz
  to turn to the heading the antenna is at now, so it stops even through a PstRotatorAz
  running as a **TCP client** of the one that drives the rotor (a client does not pass
  STOP on, but it does pass on a new heading).
- **Click the compass** to set a bearing by hand: the green needle moves there, then **GO**
  turns to it (in AUTO it turns at once). It holds until N3FJP looks up a new call;
  right-click the compass to go back to N3FJP's bearing. Hover to see the bearing under
  the mouse, and the last command sent to PstRotatorAz.
- So that only these buttons turn it, the app puts PstRotatorAz in its manual mode
  (`TRACK 0`) when the compass starts: PstRotatorAz no longer tracks the logger itself.
- In PstRotatorAz, turn on **UDP Control** (Setup). In **Communication > UDP Control
  Port**, keep the port (default 12000), and set **IP** to the computer running this app:
  `127.0.0.1` when it is the same one. PstRotatorAz sends its position reports to that IP,
  on port + 1 (12001), which must be free here. Keep **Automatically positions reporting
  when the rotor is moving** ticked so the needle follows the antenna as it turns.
- **From other computers on the network** (remote operation): no PstRotatorAz TCP client is
  needed, and it does not pass STOP on to the rotor. Instead, in the PstRotatorAz that
  drives the rotor, set the UDP Control **IP** to the network's broadcast address, e.g.
  `192.168.1.255` for a 192.168.1.x network. Every computer on the network then gets the
  position reports, so this app works on the rotator's computer and on any other at the
  same time. On the other computers, set the host here to the rotator computer's own
  address (e.g. `192.168.1.67`), not the broadcast address. If a remote compass shows "no data", allow UDP 12000 in to
  PstRotatorAz on the rotator computer and UDP 12001 in to this app on the remote one, in
  Windows Firewall.
- In this app's **Setup**, under **Rotator** (below the amplifier): tick **Enable rotator
  compass** and set the host (`127.0.0.1` when PstRotatorAz runs on this computer, else
  that computer's address) and the UDP port. The status line says whether PstRotatorAz is answering; "no data" by the
  compass means it is not.
- Commands: `<PST>AZ?</PST>` and `<PST>TGA?</PST>` twice a second, `<PST><AZIMUTH>nnn</AZIMUTH></PST>`
  to turn, `<PST><STOP>1</STOP></PST>`, `<PST><TRACK>0</TRACK></PST>`.

## Sharing the radio with other programs

The app keeps the only serial connection to the K3. Other programs reach the radio through
it, so nothing fights over the COM port. Both options are in **Setup**.

**Hamlib network server** (rigctld-compatible), for WSJT-X, N3FJP and anything else that
supports "Hamlib NET rigctl":

- Default port 4532, on this computer only.
- Tick **Allow other computers on the network** to open it up to your LAN.
- In WSJT-X: Settings > Radio > Rig = **Hamlib NET rigctl**, Network Server =
  `127.0.0.1:4532`.

**N3FJP logger link**: the app connects to N3FJP's TCP API (default port 1100) and acts
as N3FJP's rig interface.

- N3FJP follows VFO A's frequency and mode.
- Clicking a spot in N3FJP tunes the K3.
- Set N3FJP's own rig interface to **None**, and turn off N3FJP's own CW keying: this app
  sends the CW (see **CW messages and keyboard** below).
- N3FJP relays its DX spots, F-keys pressed in N3FJP send this app's CW messages, and the
  contest serial number follows N3FJP's.
- **LOG QSO** (at the end of the log line): a click logs the contact in N3FJP, once its lookup of
  the call is done. **Enter logs** need not be ticked.
- **Enter logs / Esc clears** (top bar, needs the link): Enter in this window logs the
  contact in N3FJP, as if Enter were pressed there, in any mode, and Esc clears N3FJP's
  entry without logging it. Both are ignored while a text box is being typed in.
  `✔ Logged`, `Not logged` or `Entry cleared` shows briefly beside the checkbox. If CW
  was sent in the last 30 seconds, the first Esc stops the CW and the next one clears.
- **Log line** (needs the link; **Show log line** in Setup turns it off): N3FJP's entry
  boxes, centred under the panadapter / meters: **CALL, SENT, REC, three EXCH columns,
  NAME, STATE, COUNTY, COUNTRY, MODE, POWER**. N3FJP fills in band, frequency, date and time itself.
  POWER follows the radio's power setting, or with a KPA500 or KPA1500 in OPER the most it gave in the
  last transmission (to 10 W). One you type stays for that contact. Setup > N3FJP turns this
  off, for contests in which the power is part of the exchange.
  - The line and N3FJP stay in step both ways: what N3FJP fills in (or you type there)
    shows here, and what you type here goes to N3FJP. A double-clicked spot fills it as
    before.
  - Type a call and leave the box (Tab, Enter or a click): N3FJP looks it up, filling in
    name, state, county and country from your callbook and history. The call's
    **bearing** (and long path), **distance** in miles, **continent** and CQ zone show at
    the right end of the line.
  - **Worked before**: once the call in the CALL box stops changing for a moment, the app
    searches N3FJP's log for it. Earlier QSOs with that call, sorted by date with the
    newest at the top and up to the latest 20, show in a frame centred at the top of the
    spectrum: call, date, UTC time, band and mode. A call not in the log shows nothing. The frame goes when the CALL
    box empties (Esc, or after logging). The **X** in its corner closes it and leaves the log line as
    it is; it comes back with the next call. Clicks elsewhere pass through it to the spectrum.
  - **COMMENTS** has a second row of its own, as long as the line above it. It is N3FJP's
    Comments box: what you type goes there and is logged with the contact, and what N3FJP puts
    there shows here (several lines as one). Tab reaches it after POWER.
  - A spot double-clicked, or a decoded call clicked, first **clears the whole entry** as Esc does,
    so that nothing of the last station stays when N3FJP's lookup finds less for the new one. The
    call that is in the CALL box already clears nothing.
  - **Tab** moves to the next box and **Shift+Tab** to the previous one, wrapping round
    at either end (Windows keeps Alt+Tab for switching programs). COUNTRY is filled by
    N3FJP and is skipped.
  - **Enter** logs the QSO in N3FJP (after the lookup, for a call just typed) and **Esc**
    clears every box, here and in N3FJP. Both go back to CALL.
  - The boxes, the CW message buttons and the CW decode line are drawn 30% larger than
    the rest of the window, to read from across the shack, and centred like the VFO row.
  - Each EXCH column's title is a drop-down that picks the N3FJP box it fills, which
    depends on the contest: Name, Serial Rcvd, Serial Sent, Section, Class, Check, SPC #,
    Grid or Other 1–3. Name is the same N3FJP box as NAME, so an exchange such as
    MST's (name and serial) can be typed in order: Name, Serial Rcvd, Serial Sent. They start as Serial Rcvd, Check and Section (e.g. for
    Sweepstakes). With a Serial Sent column, each CW message that sends `{NR}` puts the
    number it sent in that box (N3FJP's Serial No Sent).

**DX spot flags**: spots appear as flags across the panadapter. They can come from three
feeds, each switched on and off with its checkbox in the **Spots** drop-down at the top
right (next to **Deck**). The drop-down's title shows which feeds are on, e.g.
**Spots: N3FJP+DXC**.

| Feed | Flag colour | Where the spots come from |
|---|---|---|
| N3FJP | amber | Relayed by N3FJP over the N3FJP link, after N3FJP's own filters (DX Spotting > More Filtering) |
| DX cluster | blue | A DXSpider, AR-Cluster or CC Cluster node over telnet, logged in with your call |
| POTA | green | Activator spots from api.pota.app, polled every 60 s. No login |

![Spot flags from N3FJP, a DX cluster and POTA across 50 kHz of 20 m](docs/spot-flags.jpg)

- Click a flag to tune to the spot: frequency and mode. A spot that names no mode gets
  the usual one for its frequency (FT8 / FT4 on their calling frequencies, CW in the CW
  segment, otherwise SSB). Digital spots (FT8, RTTY, ...) go to USB, for an external modem,
  or to the K3's DATA mode: choose in the spot settings window. With DATA, VFO A also gets
  the DATA sub-mode (DATA A for FT8 and friends, FSK D for RTTY, PSK D for PSK31). A marker
  only moves.
- Double-click a flag to also put the call in N3FJP's Call field and tab out of it, so
  N3FJP looks it up (country, bearing, previous QSOs), and to put the spot's mode (e.g.
  FT8) in N3FJP's Mode field. Any rotor turn is up to N3FJP's own settings.
- Hover over a flag for the details: frequency, time, mode, continent, the feed, the
  spotter and the comment (park reference and name for POTA).
- Spots younger than 2 minutes are solid; older ones are dark with coloured text. Spots
  older than the age limit (default 15 min) disappear.
- **New countries**: a spot of a country that is not in your N3FJP log gets a **bright red** flag,
  whichever feed it came from, and hovering over it says so. In the log line, **COUNTRY** turns
  into a red **COUNTRY: NEW** for such a call. N3FJP's own log is asked, a question at a time, so
  after a band change the flags may take a few seconds to turn red. It needs the N3FJP link, and
  AC Log.
- When two feeds spot the same call on the same band, only the newest flag is drawn.
- The newest 100 spots are saved to `dx_spots.json` and restored on the next start,
  minus any that have aged out.

**Spots > Filters, logins & settings…** (also **DX spot feeds & filters…** in Setup) opens
the settings window:

- **DX cluster**: node host and port, your login callsign, a password (only if the node
  asks for one; saved as plain text in `p3_config.json`), and commands to send after
  login. The default, `sh/dx 30`, fetches the last 30 spots so the panadapter does not
  start empty. **Connect** / **Apply** (re)connects; the activity log shows the node's
  greeting if the login goes wrong. The link reconnects by itself if the node drops it.
- **POTA**: how often to poll (30–600 s).
- **Bands**: untick a band to hide its spots.
- **Continents**: untick a continent to hide spots of stations there (for example, untick
  **NA** if North America is not DX to you). **Apply the continent filter to** chooses
  which feeds it affects: by default N3FJP and the cluster but not POTA.
- **Hide skimmer / RBN spots**: hides spots whose spotter ends in `-#`.
- **Mark as needed**: Off, New country (the default), or a new country and also, in yellow, one
  that is new on the band and mode, not confirmed, or not confirmed on the band and mode.
- **Digital spots tune to**: USB (external modem, the default) or DATA (the K3's own data
  modes).
- **Keep spots for**: the age limit.

Filters apply at once, including to spots already received.

The continent of a call comes from a built-in prefix table, which is right for nearly
all calls. For full accuracy (every DXCC entity and the odd exceptions), download
`cty.dat` from [country-files.com](https://www.country-files.com) and put it beside the
program; the settings window shows which one is in use.

**CW messages and keyboard**: in CW (and DATA) mode a row of buttons sits above the CW
decode bar: **F1** to **F10**, **Type… F12**, **Stop Esc**, the keyer speed with **−** /
**+**, and **CW messages…** to edit them. The text goes to the K3 with its `KY` command, so
the K3's own keyer sends it at its keyer speed, and touching the paddle stops it.

- **F1** to **F10**, or the buttons, send the stored messages. They work while this
  window has focus and, with **F-keys pressed in N3FJP send these messages too** ticked,
  while N3FJP has focus (over the N3FJP link). Turn off N3FJP's own CW keying.
- Messages can use `{MYCALL}` (your call, set in **CW messages…**) and `{CALL}` (read
  from N3FJP's Call field as the key is pressed, or the last spot double-clicked).
- `{NR}` sends the contest serial number, shown as **NR** in the CW row. Sending it uses
  the number up: NR moves on to the next one straight away. Sending `{NR}` again to the
  same call (a repeat) sends the same number, a QSO cleared without logging gives its
  number back, and logging the QSO doesn't count it twice. A QSO logged without `{NR}`
  sent moves it on by one. It also follows N3FJP's own serial in its contest programs
  (and setting it here sets N3FJP's); **+** steps it by hand. Drag or type to set it; **CW messages…** has **Reset to 1**, the digits to send (`7`, `007` or
  `0007`) and cut numbers (`T` for 0, `N` for 9).
- `{NAME}` (or `{OP}`) sends the first word of N3FJP's Name box, read as the key is
  pressed (so the name N3FJP looked up on QRZ.com for a double-clicked spot), or nothing
  if the box is empty.
- Prosigns: `=` BT, `+` AR, `(` KN, `*` SK, `%` AS, `!` VE.
- **F12** opens the CW keyboard: type, and each word goes out as you finish it with a
  space; **Enter** sends the rest. Sent text shows grey, text still to go green.
- **Esc** or **Stop** stops sending and drops anything not yet sent.
- In DATA mode the K3 sends the text as RTTY or PSK31.

**Lightning warning**: the **Lightning** drop-down in the top bar turns on a warning for
lightning near the station, and opens its settings window:

- **Grid square**: your 6-character (or 4-character) Maidenhead locator, e.g. `EM69wx`.
  Distances are measured from the centre of the square.
- **Radius**: warn of any flash this close (default 15 miles).
- **Warn again after**: while lightning keeps coming, the warning repeats this often
  (default 10 minutes).
- **Sound**: the PC sounds `QRN` in Morse at 12 WPM with the warning.

The warning shows the distance and direction of the nearest flash and how many flashes
fell inside the radius. Click **OK**, or it closes itself after 10 seconds. **Test the
warning** shows a sample one, sound included.

The flashes come from NOAA's GOES Geostationary Lightning Mapper (GOES-19 for most of the
Americas, GOES-18 for the far west), public-domain data that NOAA posts every 20 seconds
on AWS. No account or key is needed; the app downloads about 45 MB an hour while the
warning is on. Flashes arrive 30 to 60 seconds after they happen, positions are good to
about 5 miles, and GLM misses some lightning. Treat it as a convenience, not a safety
device.

## Building

Install Rust from [rustup.rs](https://rustup.rs), then from the project folder:

```
cargo build --release
```

The program ends up in `target\release\`. You can also run `make.bat`.

On Linux, first install the build packages (Debian / Ubuntu names):

```
sudo apt install build-essential pkg-config libasound2-dev libudev-dev libssl-dev libdbus-1-dev
cargo build --release
```

The program is `target/release/Radio_Head`. To make the `.deb` as the release does:
`cargo install cargo-deb`, then `cargo deb`; it ends up in `target/debian/`. The `.deb`
settings are under `[package.metadata.deb]` in `Cargo.toml`, and the menu entry, icon and
`install.sh` for the tarball are in `packaging/linux/`.

### Version number

The version in the title bar comes from the git release tags (see `build.rs`):

- A release built by GitHub from a tag such as `v1.9.1` shows `v1.9.1`.
- A local build shows the nearest tag plus the commits since, such as
  `v1.9.1-3-gabc1234`.
- While `Cargo.toml` has a version that is not tagged yet, it shows that version and the
  commit: `v2.0.0-test-gabc1234`.
- Without git, it falls back to the version in `Cargo.toml`.

Versions are `vMAJOR.MINOR.PATCH`, always with the `v` and no other suffix: a new
feature raises MINOR (`v1.11.0` to `v1.12.0`), a fix alone raises PATCH (`v1.12.0` to
`v1.12.1`). A suffix such as `-8` would make git and GitHub sort the release *before*
`v1.11.0`, and the build workflow only runs for tags that start with `v`.

To make a release:

1. Set `version` in `Cargo.toml` to the new number (without the `v`), run `cargo build`
   so `Cargo.lock` follows, and commit that with the release's changes.
2. Once it is merged, tag the merge on master and push the tag:
   `git checkout master`, `git pull`, `git tag v1.12.0`, `git push origin v1.12.0`.
3. The build workflow builds the `.exe` and creates the GitHub Release with it attached,
   with notes listing the pull requests since the last tag. It also attaches
   **`Radio_Head-windows-x64.zip`**: `Radio_Head.exe` plus an `rtl-sdr` folder with `rtl_tcp.exe`
   and `rtlsdr.dll` from a fixed RTL-SDR Blog release (V1.4.1, checked against its
   SHA-256 in `.github/workflows/build.yml`), their licences, and
   `packaging/rtl-sdr/README.txt`. To move to a newer RTL-SDR Blog release, change
   `RTL_URL` and `RTL_SHA256` there.
   A second job builds on Ubuntu 22.04 and attaches the Linux `.deb` and
   **`Radio_Head-linux-x86_64.tar.gz`** to the same release.

`build.rs` embeds `wr9r.ico` and the version information into the Windows `.exe`.

## Settings files

The app creates these files in the folder it runs from on Windows, and in
`~/.config/k3_p3/` on Linux (`$XDG_CONFIG_HOME/k3_p3/` if that is set; a file left in
the folder it was started from is still read the first time, then saved to the new place):

| File | What it stores |
|---|---|
| `p3_config.json` | The saved rigs, radio, COM port, baud rate, panadapter choice, video source, I/Q input, sound input for CW decode, rate and calibration (swap, offset per mode, gain / phase, learned image correction), FT-710 scope averaging, RTL-SDR (rtl_tcp address, auto-start and path, IF frequency, direct sampling, AGC, swap, offset per mode), I/Q span and levels, deck choice, last mic / speaker setting sent, window size and position, theme, sliders, Hamlib and N3FJP settings, spot feeds and filters (including the DX cluster password, in plain text), CW messages and serial number, lightning grid square and radius, which amplifiers, tuners and antenna switch each rig has, and where their windows were |
| `dx_spots.json` | The newest 100 DX spots, restored at the next start |
| `station_config.json` | IP addresses of the antenna switch and the KAT500, direct connect, the band table |

They are personal to your station, so they are left out of the repo by `.gitignore`.

Default addresses: antenna switch `192.168.1.201`, KAT500 `192.168.1.67`.

## Project layout

```
build.rs        Windows icon / version embedding
Cargo.toml      Dependencies
make.bat        Build script
packaging/      Files added to the release zip (rtl-sdr notice and licences), and
                linux/ (menu entry, icon, install.sh for the Linux tarball)
wr9r.ico        App icon
src/
  main.rs       Main window, Setup window, VFO dialog, panadapter tuning
  comms.rs      Serial CAT thread, rig state, band/mode tables
  bandedges.rs  The lines at the band edges in the panadapter
  yaesu.rs      Yaesu radios: K3 CAT to Yaesu CAT and back
  remote.rs     The link between two PCs: sharing the radio, and using a shared one
  audio.rs      The radio's received audio, from a sound-card input
  cwdecode.rs   CW decoder working on that audio; cwlisten.rs runs it for the decode line
  ft710.rs      The FT-710's scope over USB (LibFT4222)
  rotator.rs    PstRotatorAz link and compass
  logline.rs    The log line (N3FJP's entry boxes)
  video.rs      P3 video capture thread
  lcd.rs        K3-style LCD display
  meters.rs     Analog S / power / SWR meters and peak hold
  widgets.rs    VFO cards and buttons
  scope.rs      The Audio deck: passband and keying or modulation
  skimmer.rs    The CW Skimmer deck: finds the CW signals near the VFO and reads them
  drift.rs      An RTL-SDR's drift, measured against the radio's sound
  station.rs    Antenna switch and KAT500, each with its window
  amp.rs        Xiegu GPA100 amplifier over Bluetooth LE (from gpa100_server)
  kpa500.rs     KPA500, and what the KPA amplifiers share
  kpa1500.rs    KPA1500 amplifier and tuner (kpa1500_sim.rs: the pretend one)
  atu.rs        ATU-100 tuner over Bluetooth LE (the link gpa100_server has)
  civ.rs        CI-V framing for the GPA100 and ATU-100 (IC-705 emulation, from gpa100_server)
  rigctl.rs     Hamlib-compatible network server
  n3fjp.rs      N3FJP logger link
  spots.rs      DX spot list, filters and the flags on the panadapter
  feeds.rs      DX cluster (telnet) and POTA spot feeds
  spotparse.rs  Spot text parsing, band-plan mode guess
  dxcc.rs       Callsign -> continent (cty.dat or built-in table)
  cw.rs         CW messages and keyboard sending (KY)
  lightning.rs  Lightning warning (NOAA GOES GLM), QRN in Morse
  iq.rs         I/Q panadapter: sound-card or RTL-SDR (rtl_tcp) input, FFT, spectrum and waterfall
  config.rs     Saved settings (p3_config.json)
  platform.rs   Windows / Linux differences (settings folder, sound, rtl_tcp name)
```

## K3 / P3 commands used

| Function | Commands |
|---|---|
| Frequency | `FA` / `FB` (11 digits) |
| Band | `BN` (VFO A only; VFO B's band follows its frequency), `BN$` |
| Mode | `MD` / `MD$` (1 LSB, 2 USB, 3 CW, 4 FM, 5 AM, 6 DATA, 7 CW-R, 9 DATA-R) |
| Split | `FT` / `FR` |
| Buttons | `SWT11` A/B, `SWT13` A>B, `SWH13` SPLIT, `SWT42` SPOT, `SWH16` TUNE, `RX` end TUNE, `SWT34` NR, `SWT32` NTCH |
| Buttons (KX3) | `SWT24` A/B, `SWT25` A>B, `SWH25` SPLIT, `SWT28` SPOT, `SWH16` TUNE, `SWH19` NR, `SWH20` NTCH |
| Sub receiver | `SB0` / `SB1` (dual watch on the KX3) |
| Noise controls | `NB0` / `NB1` / `NB;` noise blanker; NR and NTCH read back with `K31;DS;K30;` (DS extra icon byte) |
| XFIL (K3, CW) | `SWH29` holds XFIL (DUAL PB on / off); `IC;` reads it back, on a band / mode change and after each click |
| APF (KX3, CW) | `SWT20` taps APF; `IC;` reads it back the same way |
| VFO lock | `LK` / `LK$` (0 unlocked, 1 locked) |
| Mic input | LINE: `MN015;MP000;MN053;UP;UP;UP;MN255;MG;` MIC: `MN015;MP000;MN053;DN;DN;DN;MN255;MG;` |
| Mic input (KX3) | LINE: `MN135;MP000;MN082;MP000;MN255;MG;` MIC: `MN135;MP016;MN082;MP001;MN255;MG;` |
| Transmit sound | `MG` (000-060; Yaesu 000-100), `CP` (000-040). Yaesu: `PL` and `PR0` (FT-710: `PR00` is off, `PL` on; `PR01` would set 50), FT-891 `EX1607`-`EX1614`, FT-710 `EX010115`, `EX010215`, `EX010314`, `EX010415` (REAR: the next one) |
| Speakers | 2: `MN069;UP;MN255;` 1: `MN069;DN;MN255;` |
| Tuning steps | `UP` / `DN`, `UPB` / `DNB` |
| Meters | `BG` (bargraph), `SW` (SWR), `TQ` (TX state), `TM0` (SWR/RF meter mode); KX3: `PO` (power), no `TM0` |
| LCD annunciators | `AN` antenna, `GT` AGC, `PA` preamp, `RA` attenuator, `NB` noise blanker, `VX` VOX, `IC` (full QSK flag) |
| Filter | `BW` width (10 Hz units), `IS` shift / centre (`IS 9999;` re-centres), `CW` pitch; VFO B (K3): `BW$` width, `IS` in BSET (`SWH11` in, `SWT11` out, `IC` byte a bit 6 = BSET) |
| Text decode | `TB`, `TT0` |
| CW sending | `KY` text (`KY;` buffer state), `KS` keyer speed, `DT` DATA sub-mode for digital spots |
| P3 | `#SPN`, `#SCL`, `#REF`, `#MKA` / `#MKB`, `#MFA` / `#MFB`, `#QSY` |

After a band change, the app waits 500 ms so the K3 can settle before it sends the next
command. Polling speeds up while something is changing (or while transmitting) and drops
to one status burst a second when the radio is idle. Without a P3, no P3 commands are
sent: on the I/Q panadapter the app keeps the span and markers itself, and QSY sends
`FA` / `FB`.

**PTT** from WSJT-X and other programs (Hamlib `T`) goes to the radio ahead of anything
queued. For a quarter of a second after it, no polls are sent, so the radio switches
without a backlog of queries to answer first, and the app reports the new state at once
(then confirms it with `TQ;`). While transmitting, only the meters (or `TQ;`) are polled.
In DATA modes the meters are polled less often (every 150 ms transmitting, 250 ms
receiving), leaving the line clear for the digital-mode program.

---

73, WR9R

## License

Copyright (C) 2026 Larry O'Cull, WR9R.

This program is free software: you can redistribute it and/or modify it under the terms
of the GNU General Public License as published by the Free Software Foundation, either
version 3 of the License, or (at your option) any later version. It is distributed in
the hope that it will be useful, but WITHOUT ANY WARRANTY; without even the implied
warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See [LICENSE](LICENSE)
for the full text.

The Windows release zip also carries `rtl_tcp` and its libraries from the RTL-SDR Blog
drivers, which keep their own licences (GPL-2.0 and LGPL-2.1, in the `rtl-sdr` folder).
