# Lowline

A small macOS menu bar program that keeps Audio Unit plugins running between audio devices, with as
little delay as the hardware allows. For example, a room correction between the loopback inputs of
an audio interface and its speaker outputs, for the sound of the whole Mac.

- Any number of lanes, each with n inputs, a chain of plugins and m outputs.
- On one device nothing is added to the delay of the device itself. An empty chain is bit-exact.
- Devices with different clocks and sample rates can be mixed; that path is resampled.
- Devices may come and go. Lowline waits and goes on silently, without notifications or dialogs.
  The state is in the menu.

It needs an Apple Silicon Mac with macOS 14.2 or later.

## Install

**From source** (needs [Rust](https://rustup.rs) and the Xcode command line tools):

    scripts/bundle.sh

It prints where `Lowline.app` is. Move it to `/Applications` and open it.

**From a CI build:** open the latest successful run under Actions, download the artifact `Lowline`
and unpack it. The app is not notarised, so macOS blocks it at first: allow it in System Settings,
Privacy & Security.

> **CI builds are signed ad hoc and lose the microphone permission with every update.** macOS ties the
> permission to the signature, and an ad-hoc signature is different for each build. If the lanes stay
> silent after an update, remove Lowline from System Settings, Privacy & Security, Microphone, and
> allow it again. A build from source with an Apple Development certificate in the keychain keeps
> the permission; `scripts/bundle.sh` uses one if there is one, and says so.

macOS asks for the microphone permission once, as soon as a lane is switched on. It covers every
audio input, also the loopback of an interface.

## Configure

Choose "Edit Configuration…" in the menu. The file is
`~/Library/Application Support/Lowline/config.toml`, and it is read again whenever it is saved. If it
has an error, the running setup goes on and the menu shows the line.

    [device.interface]
    name = "My Interface"        # or uid = "..."
    buffer = 32                  # frames; fewer = less delay, more = safer

    [[lane]]
    name = "Speakers"
    inputs = ["interface:11", "interface:12"]
    outputs = ["interface:3", "interface:4"]
    [[lane.plugin]]
    id = "aufx/abcd/Manu"

[docs/example-config.toml](docs/example-config.toml) is a complete example, and
[docs/DESIGN.md](docs/DESIGN.md) lists all settings. These commands help
(`/Applications/Lowline.app/Contents/MacOS/lowline`):

    lowline devices                            devices, channels, delay by buffer size
    lowline plugins                            installed effects with their ids
    lowline check [config]                     what would run now
    lowline import-state <file> <lane> <slot>  use a saved plugin state (.aupreset)
    lowline run --headless [--seconds n]       run without the menu bar icon

Plugin windows open from the menu. Their settings are saved when the window closes, every minute while
it is open, and on quitting. They belong to the name of the lane: after renaming a lane, rename its
files in the folder `plugins` as well.

## Limits

- Effects only (`aufx`, `aumf`): no instruments, no MIDI, no VST3.
- The wiring is changed in the file, not in the menu.
- Plugins run inside Lowline. If one crashes, Lowline ends; "Open at Login" also starts it again
  after a crash, from the next login on. After three crashes within two minutes the lanes stay off.
- If a plugin is missing or fails, its lane is silent rather than unprocessed, because the
  unprocessed signal can be much louder.
- Plugins in the newer AUv3 format are supported in the code but have not been tested.

## Development

    cargo test                                             # simulated devices, Apple's effects, no hardware needed
    cargo test --release --test plugin -- --ignored        # needs SoundID Reference and a saved state
    LOWLINE_LOOP="My Interface,1,11" cargo test --release --test device -- --ignored
    LOWLINE_DEVICE="My Interface" cargo test --release --test tray -- --ignored

The last two use real hardware. For `device`, the interface must loop its outputs 1 and 2 back to two inputs, here 11
and 12; it plays quiet test sounds and changes the sample rate for a moment. `tray` runs the real program and clicks
through its menu. The heads of the files in `tests` tell more.

## Licence

Lowline is source-available, not open source. It is under the
[MITNC-1.0 licence](https://github.com/the-shop/mitnc), see [LICENSE](LICENSE): free to use, change and
share, except for the parties it excludes. The software it contains keeps its own licences, which
are in the app under `Contents/Resources/THIRD-PARTY.txt`.
