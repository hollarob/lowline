# Guide

- [The sound of the Mac](#the-sound-of-the-mac)
- [The menu](#the-menu)
- [The configuration](#the-configuration)
- [Buffer size](#buffer-size)
- [Plugins and their settings](#plugins-and-their-settings)
- [Command line](#command-line)
- [If something is wrong](#if-something-is-wrong)
- [Update and remove](#update-and-remove)

## The sound of the Mac

Lowline takes sound from the inputs of a device. For the sound of the whole Mac you need a device that gives
back what the Mac plays:

- **An interface with loopback.** Many interfaces can send what the Mac plays to a pair of their inputs, often set
  in the program of the maker. Use these inputs in Lowline, and other outputs than the Mac plays to.
- **A virtual device** such as BlackHole as the output of the Mac, and its inputs in Lowline. That connects two
  devices with a clock each, so it takes the resampled path and has more delay. This has not been tested with BlackHole.

**Mind the loop.** If Lowline plays to the same outputs that are looped back to its inputs, it hears itself. Turn the
volume down before the first start.

If another program already corrects the sound of the Mac, switch it off there, or it is corrected twice.

## The menu

| Entry | Meaning |
| --- | --- |
| **Speakers** | A lane. A click switches it on or off. Below it: its delay, or what it waits for. |
| *Plugin…* | Opens the window of the plugin. |
| **Bypass** *Plugin* | Lets the sound pass unchanged. That can be much louder. |
| **My Interface** | Rate and buffer; the submenu changes the buffer. |
| **No Dropouts** | Or the number since the device started. A click sets it back. |
| **Edit Configuration…** | Opens the file. |
| **Open at Login** | From the next login on. Also starts Lowline again after a crash. |

The icon is a waveform. It is struck through if every lane is off, has a magnifying glass while a lane waits for a
device, and an exclamation mark if something needs you. The menu then says what.

## The configuration

The file is `~/Library/Application Support/Lowline/config.toml`. If it has an error, the running setup goes on and the
menu shows the line. The menu changes only `enabled`, `bypass` and `buffer` and keeps your comments.

```toml
[device.interface]           # "interface" is your own short name for it
name = "My Interface"        # `lowline devices` prints the names
# uid = "..."                # instead of the name, if you have two of the same
buffer = 32                  # frames
# sample_rate = 48000        # only if Lowline should set it

[[lane]]
name = "Speakers"            # the settings of its plugins are saved under this name
# enabled = true
# margin_ms = 1.0            # reserve between two devices; more = safer, but more delay
inputs = ["interface:11", "interface:12"]
outputs = ["interface:3", "interface:4"]
[[lane.plugin]]              # as many as you like, in this order
id = "aufx/abcd/Manu"        # `lowline plugins` prints the ids
# bypass = false
# channels_out = 2           # if the plugin should give out another number of channels

[[lane]]                     # a lane without a plugin just passes the sound on
name = "Headphones"
enabled = false
inputs = ["interface:11", "interface:12"]
outputs = [{ to = "interface:5", gain_db = -6.0 }, { to = "interface:6", gain_db = -6.0 }]
```

- Channels count from 1.
- An output takes the channel of the lane with its own place in the list. `from` takes another one:
  `{ to = "interface:3", from = 2 }`.
- Lanes run side by side. Several lanes may use the same inputs; if they use the same output, they are added.
- After renaming a lane, rename its files in the folder `plugins` next to the configuration as well.

[example-config.toml](example-config.toml) is a complete example.

## Buffer size

The buffer decides about the delay. On a Scarlett 18i8 at 48 kHz its driver reports from input to output:

| Buffer | Delay |
| --- | --- |
| 16 frames | 4.3 ms |
| 32 frames | 5.0 ms |
| 64 frames | 6.3 ms |
| 128 frames | 9.0 ms |

Start with 32. If the menu shows no dropouts after some hours, try 16; if it shows some, take the next larger one. Some
plugins add a delay of their own, which the menu includes.

## Plugins and their settings

Open the window of a plugin from the menu. Its settings are saved when the window closes, every minute while it is
open, and on quitting. To take settings from another program, save them there as a preset (`.aupreset`), quit Lowline and run

    lowline import-state <file> <lane> <slot>        # slot 1 is the first plugin

**SoundID Reference** is only loaded while its window is open. After the window closes, Lowline measures its filter for each
sample rate of the device, checks it against the plugin and plays the filter instead. The change cannot be heard, and it saves
power and memory. The filter mode *Zero Latency* in the plugin adds no delay. If the check fails, the plugin goes on playing,
and the menu says so.

## Command line

With brew the command is `lowline`, else `/Applications/Lowline.app/Contents/MacOS/lowline`.

    lowline devices                            devices, channels, delay by buffer size
    lowline plugins                            installed effects with their ids
    lowline check [config]                     what would run now
    lowline import-state <file> <lane> <slot>  use a saved plugin state (.aupreset)
    lowline run --headless [--seconds n]       run without the menu bar icon

## If something is wrong

**macOS does not open Lowline.** Version 0.1.0 was not notarised by Apple. Install a newer one.

**Silent, and the icon has an exclamation mark.** Most likely Lowline has no access to audio inputs. Allow it in System Settings,
Privacy & Security, Microphone, then open Lowline again.

**Silent, but the menu looks fine.** Is the Mac playing to the outputs that are looped back? Is the loopback on in the
program of your interface? Does the lane use the right inputs? `lowline devices` shows how many there are.

**"Waiting for …"** The device is not connected or has another name. Compare it with `lowline devices`.

**Dropouts.** Take a larger buffer. Dropouts while a plugin window opens or closes are likelier than in normal use.

**All lanes are off after a start.** Lowline has crashed three times within two minutes, most likely because of a
plugin. Switch the lanes on again to try once more.

For everything else please open an [issue](https://github.com/hollarob/lowline/issues) with the output of
`lowline check`.

**It takes more memory after a plugin window was open.** Some plugins do not give back all they used. It is not in use any more,
so macOS compresses it, and it is gone when Lowline starts again.

## Update and remove

    brew upgrade --cask lowline
    brew uninstall --cask lowline          # keeps your settings
    brew uninstall --cask --zap lowline    # removes them too

Releases are signed by the same developer, so macOS should keep the permission through an update. Only after 0.1.0 it asks
once more, because that version was signed differently.
An app that you built yourself has another signature: macOS asks again if you change between both.

Without brew: switch off *Open at Login*, quit Lowline, and delete `/Applications/Lowline.app` and
`~/Library/Application Support/Lowline`.
