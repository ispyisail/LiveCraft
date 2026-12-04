<h1 align="center">LiveCraft</h1>

<p align="center"><strong>Free, open-source live video production for Windows: a video mixer and switcher for live streaming and recording, written from scratch in pure Rust.</strong></p>

<p align="center">
  <a href="https://github.com/Wiibleyde/LiveCraft/releases/latest"><img alt="Download" src="https://img.shields.io/badge/download-latest%20release-blue?logo=github"></a>
  <img alt="100% Rust" src="https://img.shields.io/badge/100%25-Rust-orange">
  <img alt="Platforms: Windows, Linux, macOS" src="https://img.shields.io/badge/platforms-Windows%20%7C%20Linux%20%7C%20macOS-blue">
  <img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-green">
  <img alt="Status: early alpha" src="https://img.shields.io/badge/status-early%20alpha-red">
  <img alt="Contributions welcome" src="https://img.shields.io/badge/contributions-welcome-brightgreen">
</p>

> [!NOTE]
> **LiveCraft needs you.** It works on one desk today, and it needs people with cameras, capture
> cards, PTZ heads, streaming accounts and real shows to break it. See
> [how to help](#come-build-it-with-us).

<p align="center">
  <a href="#download">Download</a> ·
  <a href="#features">Features</a> ·
  <a href="#get-started">Get started</a> ·
  <a href="#come-build-it-with-us">Contribute</a> ·
  <a href="ROADMAP.md">Roadmap</a> ·
  <a href="SECURITY.md">Security</a>
</p>

![LiveCraft, an open-source live video production desk: preview, program, input cards and audio mixer](docs/images/desk.png)

LiveCraft is a live video mixer and switcher in the family of software such as vMix and OBS-based
setups: cut and fade between cameras, files, screens, web pages and network streams, add titles and
overlays, mix sound, then record and stream the result. It is free, has no account and no
subscription, and its source is open under MIT or Apache-2.0.

## Download

Get the installer or the portable zip from the
**[latest release](https://github.com/Wiibleyde/LiveCraft/releases/latest)**. The installer needs no
administrator rights.

1. Install [FFmpeg](https://ffmpeg.org), which is not included: `winget install Gyan.FFmpeg`. LiveCraft looks for it in the file named by the `LIVECRAFT_FFMPEG`
   variable, then next to `livecraft.exe`, then on `PATH`; Settings → About shows which one it found.
2. Run the `…-setup.exe` installer, or unzip the `…-portable.zip` and start `livecraft.exe`.
3. Alpha builds are not signed yet, so Windows SmartScreen may warn: click **More info**, then
   **Run anyway**. Checksums are in `SHA256SUMS.txt` next to the files.

Released builds are for Windows. Linux and macOS run from source for now (experimental, see
[Platforms](#platforms)); packaged builds for them will follow.

### 🎛️ Familiar by design

Preview on the left, output on the right, transitions between them, input cards and an audio mixer
below. If you have run a live show on a software mixer, you already know where everything is.

### 📂 Opens your existing shows

LiveCraft reads `.vmix` project files: inputs, scenes and layers, overlays, tabs, colour settings, LUTs,
audio routing and the state you left them in. Your file is never changed; you save a new `.livecraft`.

### ⚡ Light on purpose

What nobody is watching costs next to nothing. Cards are drawn at card size, pages off air slow down
on their own, and all web inputs share a single browser. The picture is composed on the graphics card
(DirectX 12 or Vulkan) with the CPU as a fallback, and files heavier than 1080p60 and network streams
are decoded by the graphics card, with software taking over by itself if the card fails.

### 🔌 Scriptable from the start

One list of named functions sits behind the buttons, shortcuts, triggers, scripts and remote control.
The HTTP and TCP interfaces use the published function names, so existing control surfaces can connect.
Scripts are written as lines of function calls or in [Rhai](https://rhai.rs), chosen per script in the
settings.

## Features

**Inputs.** Video files, image sequences, photo folders, lists, images, audio files, PowerPoint
presentations, DVDs (a drive, a `VIDEO_TS` folder or an `.iso`, with titles and chapters), cameras and
microphones, screen capture, system audio, network streams (SRT, RTMP, RTSP, TS), NDI and OMT sources, web
pages, video calls from a guest's browser with the program sent back, solid colours, test cards, clocks,
and titles with presets, tickers, countdowns and a simple designer. Interlaced cameras, streams and files
are deinterlaced, by themselves or on demand.

**Virtual sets.** Keyed presenters stand in a decor, behind a desk, and a virtual camera glides
between presets from a card button, a named function or remote control. Two decors are drawn by
LiveCraft itself; any image or video can replace them.

**Switching.** Cut, fade, zoom, wipes, slides, the cube family, merge and stingers, with four
transition slots, a T-bar, fade to black and Quick Play.

**Layers and overlays.** Scenes with layers, eight overlay channels that remember what they showed,
picture-in-picture with borders, and a second mixer as an input.

**Picture.** Colour correction, chroma, luma and colour keys, LUTs (`.cube` and PNG), blur, sharpen
and alpha masks, plus scopes and safe areas.

**Audio.** Master and buses A to G, per-input gate, compressor, ten-band EQ, delay, solo and
headphones, with several output devices. [CLAP](https://cleveraudio.org) plug-ins on any input, bus
or Master, with their own windows and their settings saved in the project. LiveCraft looks for them
in the standard CLAP folders and in `CLAP_PATH`.

**Outputs.** Two recorders, up to five stream destinations sharing one encode, with sound and picture
kept on one shared clock over long recordings, separate recordings per
input, SRT output, the program with sound as an NDI or OMT source, fullscreen and external windows,
multiview. New recordings and streams use the graphics card's H.264 encoder by default (NVENC, Quick Sync or
AMF, the first that passes a test encode), and libx264 when none does. A saved project keeps the codec it had. A recording can be set by quality (0 to 100) instead of a bitrate, which gives a steady picture
quality at a size that follows the picture; streams and replay buffers keep their bitrate.
Each recorder and stream destination can be smaller than the project (down to 360p, at its shape) and take a
division of its frame rate (every second or third picture); streams of the same size, rate and bitrate share one
encode. The smaller size is made on the graphics card; when the processor composes, outputs are made at the
project's size, and only the frame rate division applies.

**Show tools.** Instant replay with events and tags and marks that stay exact when frames are dropped, playlists, triggers, data sources from CSV,
scripts, VISCA PTZ control, a telestrator, video delays that show an input again with its sound up to
ten seconds later, and a web controller for phones and tablets.

## Why LiveCraft

- **Free and open source**, MIT or Apache-2.0, with no account, no licence key and no tier.
- **One native program in Rust**, not a plug-in framework or a web wrapper: one window with the desk,
  the mixer, the recorders and the streams.
- **A familiar layout** for anyone who has run a show on a software mixer, and it opens `.vmix`
  projects, so it can serve as an open-source alternative to vMix or to an OBS-based setup.
- **Scriptable and remote-controllable** over HTTP and TCP, in French or English.

## Get started

On Windows, take the installer or the portable zip from the [releases](../../releases/latest). It installs for
your account without administrator rights. FFmpeg is not included: install it with
`winget install Gyan.FFmpeg`, or see the `FFmpeg.txt` next to the program. Web inputs also need Chrome,
Chromium or Edge, and presentations need Microsoft PowerPoint or
[LibreOffice](https://www.libreoffice.org). How releases are made, signed and built is in [docs/releasing.md](docs/releasing.md).

To build it yourself, you need [Rust](https://rustup.rs) (edition 2024), and [FFmpeg](https://ffmpeg.org)
on your `PATH`. Builds from source target CPUs with AVX2, see `.cargo/config.toml`; releases run on any
x86-64 processor.

NDI and OMT are optional and loaded only when used. NDI needs the NDI runtime, installed with
[NDI Tools](https://ndi.video/tools/). OMT needs `libomt.dll` and `libvmx.dll` from the
[Open Media Transport release](https://github.com/openmediatransport/libomtnet/releases), placed beside
`livecraft.exe` or on the `PATH`. Without them, everything else works and LiveCraft says what is missing.

```sh
cargo run --release
```

Other ways to start it:

```sh
livecraft --project show.vmix             # open a project, .vmix or .livecraft, in the window already open if any
livecraft --import-report show.vmix       # say what a project keeps, without opening it
livecraft --selftest some-folder          # real end-to-end run: plays, records, streams, replays
livecraft --soak some-folder 45m          # a whole show for 45 minutes, memory and timing watched
livecraft --livecheck some-folder         # virtual camera and microphone, streamed and read back
livecraft --screenshot out.png            # start, save a picture of the window, quit
livecraft --lang en                       # start in English (or fr), and keep that choice
```

### Platforms

LiveCraft runs on Windows, Linux and macOS. Capture goes through FFmpeg's own devices on each:

| | Windows | Linux | macOS |
| --- | --- | --- | --- |
| Cameras | DirectShow | Video4Linux | AVFoundation |
| Camera mode picker (size and rate) | DirectShow only | not offered | not offered |
| Audio inputs | DirectShow | PulseAudio or PipeWire, else ALSA | AVFoundation |
| Screen capture | every screen | the X display (`x11grab`) | the main screen |
| System audio | output loopback | monitor of the default output | output loopback, macOS 14.6 and later |
| Secrets | your Windows account | Secret Service keyring | Keychain |

- **Linux** builds need the ALSA headers and `pkg-config` (`libasound2-dev` on Debian and Ubuntu,
  `alsa-lib-devel` on Fedora). Your FFmpeg must include `v4l2`, `pulse` and `x11grab`, as distribution
  builds do. Under Wayland, screen capture goes through XWayland and only sees windows of X programs.
- **macOS** asks once for the camera, the microphone and screen recording; allow them for the terminal
  or the app that starts LiveCraft. FFmpeg from Homebrew has everything needed.

> [!IMPORTANT]
> LiveCraft is **early alpha and not ready for a show that matters.** It has run on one Windows machine
> and on Linux under WSL; on macOS it is only built and tested by CI so far.
> Tests cover the desk, the interface and real encoding to local files and a local stream, but it has
> **not** been tried with physical cameras, capture cards, PTZ heads or a live streaming platform.
> The interface speaks French and English: it follows the system language, and Settings › Options
> changes it.

LiveCraft says on its status line when a newer version is out. To know, it sends one request to GitHub's
public API a few seconds after it starts, at most once a day, carrying only its name and version. GitHub
sees your IP address, as with any web page, and Windows may also check GitHub's certificate with its
issuer. Settings › About turns it off.

### What is missing today

- **Without a graphics card, the picture is composed on the CPU.** It holds 1080p on a desktop processor;
  4K needs a DirectX 12 or Vulkan card, which LiveCraft uses by itself when there is one.
- **DVDs need FFmpeg's `dvdvideo` demuxer**, as in the gyan.dev full builds. Copy-protected discs only
  open if that FFmpeg can load libdvdcss.
- **Animated title templates are not imported.** Their text comes across on a simple remade title.

The full list is in the [roadmap](ROADMAP.md).

### Live check

`--livecheck` runs the path of a real show through devices Windows sees as real. A
[Softcam](https://github.com/tshino/softcam) virtual camera shows a counting pattern and
[VB-CABLE](https://vb-audio.com/Cable/) carries a 1 kHz tone; LiveCraft opens them as a camera and a
microphone, streams program over RTMP and SRT to its own [MediaMTX](https://github.com/bluenviron/mediamtx)
on free local ports, then reads both streams back and checks that the count keeps moving and the tone
is there. CI runs it on every pull request, along with three deliberately broken runs
(`--break freeze`, `--break silence`, `--break drop`) that must fail.

To run it yourself, install VB-CABLE once (it needs an administrator and plays the tone into
`CABLE Input` while the check runs), then fetch the other tools with Visual Studio or its Build Tools
installed:

```powershell
./scripts/livecheck-tools.ps1     # prints LIVECRAFT_MEDIAMTX=... and LIVECRAFT_SOFTCAM=...
$env:LIVECRAFT_MEDIAMTX = '<printed path>'; $env:LIVECRAFT_SOFTCAM = '<printed path>'
cargo run -- --livecheck target/livecheck
```

Softcam is registered for the current user only while the check runs, so no administrator is needed
for it. Close other programs using a Softcam camera first: only one can exist at a time.

## Come build it with us

Contributions of every size are welcome, in English or in French. You do not need to write code:

- 🎥 **Try it with real gear** and tell us what happens. This is the most useful thing right now.
- 🐛 **Open an issue** with your system and its version, your hardware and what you expected.
- 🌍 **Translate the interface**: a language is one text file in [`locales/`](locales).
- 🦀 **Take something from the [roadmap](ROADMAP.md).**

Start with [CONTRIBUTING.md](CONTRIBUTING.md). AI coding agents should read [AGENTS.md](AGENTS.md) too.

## Under the hood

Rust with [egui](https://github.com/emilk/egui) for the window, [wgpu](https://github.com/gfx-rs/wgpu) for
compositing on the graphics card, [rayon](https://github.com/rayon-rs/rayon) for compositing on the CPU and
[cpal](https://github.com/RustAudio/cpal) for sound. FFmpeg runs as a separate process for each source and
output. See [docs/architecture.md](docs/architecture.md).

## Security

The remote control only listens on this computer unless you turn network access on. A video call
guest's link opens that guest's page and call only, never the controls. To report a
vulnerability, see [SECURITY.md](SECURITY.md).

## License and credits

Licensed under either the [MIT License](LICENSE-MIT) or the [Apache License 2.0](LICENSE-APACHE), at
your option. Third-party work is credited in [ATTRIBUTION.md](ATTRIBUTION.md).

LiveCraft is an independent project, built from public documentation. It is not affiliated with or endorsed
by the makers of vMix or any other product named here; those names are trademarks of their owners and
appear only to describe compatibility.
