# Architecture

```text
 sources ──► frames ──► mixer ──► program ──► window
 (ffmpeg,               (layers,       └─────► encoders (ffmpeg): files, streams
  browser,               effects,
  generators)            transitions)
                          ▲
 buttons, shortcuts, ─► functions ─► desk state
 remote control, scripts
```

Every source runs on its own thread and publishes its latest frame. The mixer thread reads those frames
at the output rate and composes what is needed. The window only reads shared state and sends commands,
so a slow window cannot hold up the show.

## One clock

The picture loop, the sound loop and every encoder read one clock (`clock.rs`). Each tick of a loop
stands for a fixed time on it, and what the tick makes is stamped with that time. An encoder places
pictures and sound by their stamps from the moment it started, not by counting what arrived: a late
tick or a full queue costs a repeated picture, a lost block a moment of silence, and the two never
drift apart. Network inputs (`playout.rs`) are the exception to following the sender's clock: their
pictures and sound are each counted as they arrive (picture n at n / fps, sound frame m at m / 48000)
and played at a position that runs behind the newest of both by a latency just above the longest
hold-up lately, so both come out together whatever the sender's muxing. That position and our clock
are the same `clock::now`; the sound loop steers its drift to it, and the picture shown is the latest
at or before it. The pictures waiting are capped (160 MiB each); past that the oldest are dropped.
Sound from a microphone, an NDI or OMT sender or a video call guest
(heard at the pace of the browser receiving the call) runs on that device's clock, not ours: the sound
loop learns how fast each one runs and plays it at that speed, keeping what waits near 10 ms, so a fast
device does not fall further and further behind the picture, which these sources show as it arrives. The
speed is played through a cubic resampler (`Smooth`) whose read position moves a fraction of a frame per
output frame, not a whole frame more or less in a block, which would add a step to a tone each time; so
a tone keeps its pitch and its shape. The speed moves by a few dozen ppm at a time and is followed up to
a frame a block (about 0.1 %) for a device; a device further off is cut back to the margin now and then,
or given it back as a moment of silence. A network stream read by ffmpeg is played by stream time
instead (`playout.rs`): its pictures and sound are each counted as they arrive and played at the same
stream time, a little behind the newest of both, whatever lumps they arrive in. The sound loop keeps its
sound at that play position, and follows the sender's speed up to 3 frames a block (about 0.3 %), as
senders are further off than devices; sound is cut only where the position skips far ahead. When the
network or the page holds up an NDI or OMT sender or a guest, its pictures stop, then jump to the
latest: the sound that comes late is skipped the same way, as much as the silence played meanwhile, so
the two stay together instead of the sound trailing for a minute; sound lost on the way is not made up
for. A burst of a quarter of a second beyond its usual level is cut back as it lands. A block of sound
is made at the start of the time it stands for and a picture after it is composed, so at any moment the
sound is ahead. A stopped recording therefore keeps being fed, out of sight, until both reach the first
picture boundary after the stop; only what fails to come within a second is padded. Closing the program
waits for that, and for every file still being finished. Streams stop at once.

## Files

| File | Holds |
| --- | --- |
| `model.rs` | Everything that is saved: inputs, settings, the project |
| `desk.rs` | What the buttons mean: preview, program, transitions, overlays. No threads |
| `engine.rs` | Starts the threads, owns sources and outputs |
| `mixer.rs` | The video loop: what to compose, and reusing what has not changed |
| `canvas.rs` | The steps of composing, which the processor and the graphics card both follow |
| `frame.rs`, `fx.rs`, `transitions.rs` | Pixels on the processor: blending, scaling, colour, keys, effects |
| `gpu.rs`, `gpu.wgsl` | Pixels on the graphics card, with the same arithmetic |
| `nv12.rs` | Pictures as encoders take them: NV12 planes in BT.709, made on the card or the processor |
| `sets.rs` | Virtual sets: built-in decors and camera moves; the mixer composes them |
| `sources.rs`, `playback.rs`, `browser.rs`, `dvd.rs` | Where pictures and sound come from |
| `capture_mode.rs` | The video modes a DirectShow camera lists (Windows only): which one to open at the show's size and rate, the picker's list, and the retry with no options |
| `decode.rs` | Which files and streams the graphics card decodes |
| `deinterlace.rs` | Deinterlacing cameras, streams and files: off, on, or only the pictures found or said to be interlaced |
| `call.rs` | Video calls: the guest's link and page, and the call received in the windowless browser |
| `slides.rs` | Presentations, turned into one picture per slide by PowerPoint or LibreOffice |
| `clock.rs` | The shared clock: pacing the loops, placing pictures and sound in encoders |
| `playout.rs` | Network inputs played by stream time: the play position, its latency, and the picture queue (capped in bytes) |
| `audio.rs`, `dsp.rs` | The sound loop, buses and per-input processing |
| `plugins.rs`, `clap.rs` | CLAP plug-ins: finding, running and saving them. Their own thread starts, saves and shows them; the sound thread only runs blocks, without waiting on a lock. Tests build `fixtures/clap-test-gain` |
| `output.rs`, `outputs.rs` | One encoder, starting and stopping them, and restarting a dropped stream (2 s, 5 s, then every 10 s, with the settings it started with; it gives up on an error that cannot heal, as a refused key or a bad address) |
| `hwenc.rs` | The graphics card's H.264 encoders: which one works here, found by a test encode, and falling back to libx264 |
| `outsize.rs` | Each output's own size and frame rate: whole divisions of the rate, and the processor's scaling when the card does not |
| `netvideo.rs`, `ndi.rs`, `omt.rs` | NDI and OMT in and out; runtimes loaded on first use, never shipped |
| `replay.rs`, `extras.rs` | Instant replay, scripts, data sources, PTZ |
| `scripting.rs` | Rhai scripts: the desk's functions in a Rhai engine with limits (sizes, and the work allowed between two sleeps), stopped at any step, and the editor's check, kept by the code's hash |
| `delay.rs` | Video Delay: the pictures and sound kept to show an input again later; the mixer and the sound loop feed it |
| `functions.rs`, `api.rs` | Named functions, and HTTP and TCP remote control, also https for guests |
| `vmix_import.rs` | Reading `.vmix` projects |
| `secret.rs` | Sealing secrets in the session file |
| `update.rs` | Whether a newer version is out: one request to GitHub's releases, at most once a day |
| `platform.rs`, `platform/` | What differs between Windows, Linux and macOS: capture devices, ending child processes, screens, browser, folders, the key that seals secrets, the private channel between starts |
| `instance.rs` | One window per person: a later start, such as a double-clicked project, hands its project to the window already open and ends |
| `ui.rs`, `ui/`, `widgets.rs` | The window |
| `i18n.rs`, `locales/` | Interface text: `t!("key")` reads it from one catalog per language |
| `selftest.rs`, `playtest.rs`, `calltest.rs`, `delaytest.rs` | `--selftest`: real end-to-end checks |
| `soak.rs` | `--soak`: a whole show left running, with memory, timing and outputs watched |
| `livecheck.rs` | `--livecheck`: a virtual camera and microphone streamed to a local server and read back |

## Processor or graphics card

The mixer composes through `canvas.rs`, written once for both. With a suitable graphics card (DirectX 12,
Vulkan or Metal, not a software emulation) the card does the work; otherwise, or if the card reports an
error, the processor does, and Settings, Format says which. Each new source frame is uploaded once.
Only pictures needed in memory come back: the output, for the encoders and the window, is sent back
while the preview is composed, and is collected before the outputs need it. Recordings and streams that
take NV12 get it made on the card: a third of the bytes come back, and ffmpeg has nothing to convert.
An encoder started while the processor composes is fed RGBA instead, so the conversion stays in ffmpeg.
Blurs and sharpening stay on the processor. Both sides do the same arithmetic, and `mixer_gpu_tests.rs`
checks that they agree.

On the card, a decoder's ffmpeg pipes NV12 (1.5 bytes a pixel, no conversion in ffmpeg) and the card makes
the RGBA where it draws; on the processor, or before the mixer has said it composes on the card, inputs pipe
RGBA as before. A live capture started on the processor restarts once when the card turns out to be in use.
Pictures with alpha stay RGBA.

## Doing less

- A picture is only redone when something in it changed, tracked by a fingerprint per input.
- Cards are composed at card size and never touch full-size compositing.
- Sources know whether anyone is watching. A web page off air sends about two pictures a second.
- Big buffers are reused, because fresh memory costs more than the work done on it.
- A LUT is reduced to fit the processor's fast memory and applied without branches.
- On the graphics card, pictures and the buffers bringing them back are reused the same way.
- Decoded pictures reach the card as NV12, a third of RGBA's bytes, and ffmpeg skips its conversion to RGBA.
- Files heavier than 1080p60 and network streams are decoded by the graphics card (D3D11). Smaller
  files stay in software, where they start and seek half a second sooner. A card that fails to open,
  ends a file early or goes quiet on a stream hands over to software, which carries on from the same
  place.

## Rules worth keeping

- Pixels are RGBA with premultiplied alpha. Only the pipes to encoders carry NV12.
- Sizes in saved data are fractions of the frame, so projects survive a change of format.
- Replay marks are moments of the show, not positions in a file. Every encoder logs when each picture it
  wrote was taken, so a file that lost pictures still finds the right one.
- The desk can be tested without a window, and the window with real clicks in `ui/tests.rs`.
