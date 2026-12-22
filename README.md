<div align="center">

<img src="assets/icon.svg" width="160" alt="Lowline: bars of sound that end in a low line">

# Lowline

**Audio plugins for the sound of your whole Mac, with as little delay as the hardware allows.**

[![CI](https://github.com/hollarob/lowline/actions/workflows/ci.yml/badge.svg)](https://github.com/hollarob/lowline/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/hollarob/lowline)](https://github.com/hollarob/lowline/releases/latest)
![macOS 14.2+, Apple Silicon](https://img.shields.io/badge/macOS_14.2+-Apple_Silicon-black)

<img src="docs/pictures/menu.png" width="328" alt="The menu: the lane Speakers with 4.4 ms, its plugin, the audio interface, no dropouts">

</div>

Lowline lives in the menu bar and keeps Audio Unit plugins running between audio devices. The classic
use is a room correction between the loopback of an audio interface and its speaker outputs:

    Mac ──▶ interface, loopback ──▶ Lowline: your plugins ──▶ interface, speakers

- **Fast.** On one device Lowline adds nothing to the delay of the device itself: 4.3 ms from input to
  output at 16 frames, as reported by the driver of a Scarlett 18i8.
- **Silent.** Devices may come and go. Lowline waits and goes on by itself, without notifications or
  dialogs. The state is in the menu.
- **Small.** One lane with a room correction takes about 1 % of one core and 10 to 25 MB of memory (M3 Pro,
  16 frames, plugin window not opened). It writes nothing to the disk while it plays.
- **Exact.** An empty chain is bit-exact. Devices with different clocks and sample rates can be mixed;
  that path is resampled.
- **As many lanes as you like,** each with n inputs, a chain of plugins and m outputs.
- **Made for SoundID Reference.** Lowline measures its filter and plays that itself, so the plugin is only
  loaded while its window is open. The difference is below -130 dB. Other plugins run as they are.

## Install

    brew install --cask hollarob/tap/lowline

or download `Lowline-….zip` from the [latest release](https://github.com/hollarob/lowline/releases/latest) and
move `Lowline.app` to `/Applications`.

**The first start.** Lowline is not notarised by Apple, so macOS blocks it once. Open it, close the message,
then choose *Open Anyway* in System Settings, Privacy & Security.
Everything is built from this repository by GitHub Actions, and you can check that before you open it:

    gh attestation verify Lowline-*.zip --repo hollarob/lowline

**The microphone question.** macOS asks once, as soon as a lane is on. The permission covers every audio
input, also the loopback of an interface. Nothing is recorded, and Lowline does not use the network.

## Set up

Choose *Edit Configuration…* in the menu. The file is read again whenever it is saved:

```toml
[device.interface]
name = "My Interface"        # `lowline devices` prints the names
buffer = 32                  # frames; fewer = less delay, more = safer

[[lane]]
name = "Speakers"
inputs = ["interface:11", "interface:12"]
outputs = ["interface:3", "interface:4"]
[[lane.plugin]]
id = "aufx/abcd/Manu"        # `lowline plugins` prints the ids
```

Then open the plugin from the menu and adjust it. **[The guide](docs/GUIDE.md)** explains every setting, how to
get the sound of the Mac into Lowline, and what to do if something is silent or drops out.

## Limits

- Effects only (Audio Units `aufx` and `aumf`): no instruments, no MIDI, no VST3.
- The wiring is changed in the file, not in the menu.
- Plugins run inside Lowline. If one crashes, Lowline ends. *Open at Login* also starts it again after a crash.
- If a plugin is missing or fails, its lane is silent rather than unprocessed, because the unprocessed signal
  can be much louder.
- Version 0.1 was tested on one Mac with one interface. Not tested yet: plugins in the newer AUv3 format,
  macOS 14 and 15, sleep and wake, and two interfaces with clocks of their own.

## Build it yourself

Needs [Rust](https://rustup.rs) and the Xcode command line tools.

    scripts/bundle.sh        # builds Lowline.app and prints where it is
    cargo test               # simulated devices and Apple's effects, no hardware needed

[docs/DESIGN.md](docs/DESIGN.md) tells how it works and what was measured,
[docs/DEVELOPING.md](docs/DEVELOPING.md) how to test with real hardware and how to make a release.

## Licence

Lowline is source-available, not open source. It is under the
[MITNC-1.0 licence](https://github.com/the-shop/mitnc), see [LICENSE](LICENSE): free to use, change and
share, except for the parties it excludes. The software it contains keeps its own licences, which are in the app
under `Contents/Resources/THIRD-PARTY.txt`.

Lowline is not connected with the makers of the products named here. Their names belong to them.
