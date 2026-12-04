# Notes for AI coding agents

Read [CONTRIBUTING.md](CONTRIBUTING.md) first. Its clean room rule applies to you without exception:
never open, run, decompile or query vMix or its files, and never copy GPL code.

## Commands

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test                                 # includes interface tests with real clicks
cargo run -- --selftest target/selftest    # real media end to end, needs FFmpeg
cargo run -- --livecheck target/livecheck  # virtual camera and mic streamed and read back, see README
cargo run -- --screenshot target/shot.png  # look at what you changed
```

## Where things live

See [docs/architecture.md](docs/architecture.md). In short: desk logic in `src/desk.rs` holds no threads
and is easy to test, `src/mixer.rs` makes pictures, `src/sources.rs` and `src/playback.rs` feed them,
`src/outputs.rs` starts and stops outputs, and `src/ui/` only reads state and sends commands.

## Traps already fallen into

- ffmpeg opens its inputs in order and reads each before the next. Sound goes first in `output.rs`,
  or pictures and sound wait for each other forever.
- A page in a background tab draws nothing: each web input gets its own browser window.
- A new page must answer its first commands before it is sent to its address. Otherwise Edge moves it
  to a new renderer without them, never draws it and crashes it, and the window stays on about:blank.
- Saved data must keep loading: every saved struct has `#[serde(default)]`.
- An encoder's file starts on its first picture once the encoder is ready, not when the button was
  pressed, and its sound waits for that picture.
- A file ends where it was stopped only if fed after the stop: sound is made ahead of its time and
  pictures after composing, so cut off at once a file repeats its last pictures for sound it had.
- Stopping a child process must end its whole tree, as ffmpeg may be started through a launcher.
- A network input's sound ring (`Ring::clear`) and its `Playout` (`reset`) are one position: reset them
  together at each decoder start, or the sound position is stale and the sound plays early or late.
- Do not measure speed by feel. Find what costs time on a real project before changing anything.
