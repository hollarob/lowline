# Lowline: design

Lowline is a macOS tray program that keeps audio plugin chains running between
audio devices, with the lowest latency the hardware allows. It was made for one job
(loopback of an audio interface, room correction, speakers) but is general: any number of **lanes**, each with n inputs, a chain of x plugins and
m outputs, across devices and sample rates. It is silent: no notifications, no
dialogs, ever. State is visible in the menu only.

Target: macOS 14.2 or later, Apple Silicon, Rust stable. Not for the App Store.

## Measured facts (December 2026, one Mac with an M3 Pro and a Scarlett 18i8)

- Scarlett 18i8 USB, 48 kHz: 20 inputs, 8 outputs, buffer 15 to 4096 frames. Fixed driver delay
  in + out = 176 frames (3.7 ms). In-to-out = (176 + 2 x buffer) / rate: 16 frames 4.3 ms, 32 frames 5.0 ms.
  This is what the driver reports. Measured from output 1 to input 11 with Lowline between them (`tests/device.rs`),
  the digital way takes 139 to 146 frames = 2.9 to 3.0 ms at 16 frames. The rest are the converters, which the loopback
  leaves out. It differs by up to 12 frames from one start of the device to the next.
- The Scarlett sometimes moves its inputs against its outputs by one sample in the first 1.3 s after a start (6 of 10
  starts), also with a plain C program. Lowline neither causes nor hides it.
- A stopped device keeps its ring buffer (250 ms at the Scarlett) and plays an old block from it if it is stopped right
  after a fade. So a stream goes on with silence until the ring is full of it, and only then stops.
- `F_FULLFSYNC` on a busy disk takes up to seconds. Nothing that audio waits for may use it.
- SoundID Reference AU (`aufx`/`PSTj`/`SoWp`, AUv2, JUCE, v5.13.2, arm64), hosted in process: 13 to 23 us per
  block of 16 frames on average, 200 us at most (deadline 333 us) on a real-time thread, no deadline missed.
  It loads in 0.2 to 1.8 s. Its state (`ClassInfo`) is 2 to 3 MB and works at once, also when it is set before
  the plugin is initialised. See `tests/plugin.rs`.
- After loading, SoundID goes on with its work in the main event loop and holds up its own processing meanwhile. When a
  lane started at once, every start of the menu bar program had a gap of 1.4 to 1.8 ms. A pause of 300 ms with a
  running event loop removes it (0 of 24 starts). Processing silence beforehand does not help, and neither does a pause
  without the event loop.
- SoundID at 44.1 and 96 kHz: a new instance starts with a rough filter (38 to 48 dB below the signal off) and has the
  exact one 0.02 s after the first sound. It delays by 0 to 1 frames and reports 0 to 2. Each load leaves about 45 KB in
  500 blocks behind, of 48 MB; Apple's effects leave nothing, so this is the plugin.
- Rendering with Apple's effects allocates no memory, neither in our code nor in theirs (`tests/effects.rs`).
- Loading a state makes SoundID write to its own shared files (settings, target presets), in every host.
  Sometimes it then reads a half-written file ("parse error" in its log), and in a few of these cases the new instance
  sounds wrong for good (18 dB below the signal off). Neither the plugin nor Lowline reports that. Seen in 2 of 18
  loads while other programs used SoundID as well, and in 0 of 50 with Lowline alone. Open.

## Signal model

    lane:  inputs[0..n] -> plugin 1 -> ... -> plugin x -> outputs[0..m]

- An input is one channel of one device; its place in the list is the lane channel.
- An output takes one lane channel (`from`, default: its own place in the list) to one channel of one device,
  with a gain in dB. The same lane channel may feed several outputs, on several devices.
- Lanes that write to the same device channel are summed. No limiter; output is clipped to +-1.0 only at the end.
- A plugin may change the channel count (`channels_out`) if the AU supports it.

## Clocks and sample rates

- Each device in use has exactly one `AudioDeviceIOProc`, with only the needed streams enabled if the device allows it.
  Needed are the streams of all configured lanes, also of those that are off: switching a lane on must not restart
  the device and interrupt the others.
- A lane runs in the callback of its **clock device**: the device of its first output.
- Inputs on the clock device are read in the same callback: no ring buffer, no resampling, no added latency.
  This is the fast path and must stay bit-exact when the chain is empty and the gain is 0 dB.
- Everything that crosses devices goes through a single-producer single-consumer ring and an asynchronous resampler
  that also corrects clock drift (a slow control loop, ratio change at most +-0.1 %, inaudible). Different nominal
  rates are the same path with another ratio.
- The loop does not use the ring's fill level: that jumps by a whole block with every callback, and once more
  whenever the two callbacks overtake each other. Each device's callback times are smoothed (delay-locked loop) and
  the writer sends them along with the audio. So the reader knows what the writer's clock has produced at any
  moment, and controls the true delay.
- Target delay = one block of the writer + one block of the reader + half the filter + a margin for late callbacks
  (`margin_ms` of the lane, default 1 ms). After an underrun the margin grows by half, to 0.25 ms at least and 8 ms
  at most.
- When a device stops, or the ring was full, frames are missing between two blocks. The reader sees it in the times that
  the writer sends along, and after an interruption plays nothing from before the gap. If the writer was only late,
  nothing is missing, and the frames that wait in the ring are played. It begins again only with what the writer has
  really written, so that one stop counts as one underrun. A pause of the reader is one underrun as well, however many
  blocks were dropped; if it leaves the delay 50 ms too long (less with small blocks), the reader starts over.
- Resampler: rubato, asynchronous sinc (Blackman-Harris, 48 to 96 taps, delay 0.3 to 0.7 ms). It does not allocate
  while running, ramps its ratio and adds no more delay than half its filter. The filter is centred on the lower
  Nyquist frequency: up to 20 kHz everything passes and nothing folds back (19 kHz at 44.1 kHz, to keep it short).
- Device sample rates are left as they are unless the config sets one. If a rate, buffer size or stream layout changes
  from outside, the lanes on that device are rebuilt silently.

## Real-time rules

In a callback: no allocation, no locks, no system calls, no Objective-C or Rust code that can block or panic, no
logging (the callback reads the clock, which is no system call on macOS). Buffers are allocated beforehand for the largest block. Debug and test builds check this with an
allocation guard. Denormals are flushed. `catch_unwind` is not a substitute for panic-free code.

Changes reach the callback as prepared nodes (a lane, or one end of a link between devices) through a lock-free ring;
nodes that have faded out go back through another one and are dropped on the control thread. Unlike a swap of the
whole graph, this leaves all other lanes untouched, including their plugins and resamplers. A changed lane first fades
out and comes back, then the new one starts, because both use the same plugin. Fades take 5 ms.

Counters written by the callback (atomics): blocks, overloads (from `kAudioDeviceProcessorOverload`), late callbacks (own
timing; the menu counts what both report once),
ring underruns, blocks too large for the ring's writer (overruns), longest and average load.

## Devices that come and go

Devices are known by UID, with the name as a fallback if exactly one device has it. The control thread is the main
thread, because plugins want to be loaded and changed there; audio does not depend on it. It listens to the
device list, `DeviceIsAlive`, nominal rate, buffer size, stream configuration, exclusive use, and system sleep and
wake, waits 300 ms (at most 2 s) for the events to settle, and then reconciles: desired state (config) against actual state (devices). A lane with a
missing clock device or a missing input device is "waiting" and produces nothing; outputs on a missing device are
skipped while the others go on. When the device is back, the lane starts again by itself. Nothing is shown except the
state in the menu.

A device that does not start is tried again after 1, 2, 4 ... 32 s, with one try pending at most. A lane counts as running
only when the callbacks of its devices have really run: CoreAudio can start a device and then never call back. Every 5 s
a watchdog looks whether they are still called, and starts a device again if not. When the system's audio service has
started again (`kAudioHardwarePropertyServiceRestarted`), it knows nothing of this program any more, so all devices,
listeners and settings begin anew. That is tested with simulated devices only. Lowline runs all the time, so it tells CoreAudio that the Mac may sleep although a device is running
(`kAudioHardwarePropertySleepingIsAllowed`).

## Plugins

- AUv2 through `AudioComponentInstanceNew` on the main thread, AUv3 through `AudioComponentInstantiate`, in process
  where possible. AUv3 is untested. Effects first (`aufx`, `aumf`).
- State is read from and written to `~/Library/Application Support/Lowline/plugins/<lane>-<slot>.plist`
  (property list of `kAudioUnitProperty_ClassInfo`): on closing the window, on quit, and at most once a minute if it
  changed, always only while the window is open. Nothing else changes the settings, and reading 3 MB of state every
  minute would be waste. What could not be written is tried again every minute. A state that the plugin does not accept makes the lane fail and is never overwritten. Write to a temporary file, then rename. The previous version is kept once.
- The window comes from `kAudioUnitProperty_CocoaUI` or `kAudioUnitProperty_RequestViewController`; without one, the generic Apple view. It opens on request only.
- A plugin only gets a state that names it as its owner, and only channels that it lists, if it has a list: not
  every plugin refuses others by itself.
- Whenever a lane starts, its plugins are reset, so that no echo from the last time is heard. Starting a plugin does
  not do that (AUDynamicsProcessor keeps its gain).
- A bypassed plugin goes on working and its output is thrown away. If it rested, it would continue with old sound when it
  is switched on again, and Apple advises against a reset in a callback. So a bypass saves no computing time.
- If a plugin is missing or fails, the lane is **silent**, not bypassed: the unprocessed signal can be much louder.
  "Bypass" is a deliberate action in the menu.
- Lanes that are off have no plugins loaded.
- A view keeps its plugin alive, so a plugin is never freed before its view, also when a lane is switched off while the
  window is on its way.
- Output of a plugin that is not finite (NaN, infinity) counts as a plugin error, and the block is silent.
- SoundID Reference is nothing but a filter (measured: the difference to the copy below is -140 dB in the mode without
  delay, -132 dB with linear or mixed phase, also for sound far above full level). So Lowline measures its filter
  and plays that instead (`measure.rs`, `filter.rs`, `freeze.rs`):
  - The filter is measured with clicks by a helper: Lowline starts itself again as `lowline measure`, twice, one after the other.
    Both results must agree within -80 dB, and each must match the plugin with quiet and with loud noise, because SoundID
    may read its settings wrongly. After three failures the plugin runs itself, and the menu says so.
  - It is a process of its own because SoundID does not work well with several instances in one process: tasks of its own fail
    ("CoreWorkerThread: task execution failed"), and once in six runs its constructor waited forever and with it the menu.
    A helper that hangs for a minute is ended. Its memory (about 100 MB) goes with it.
  - No two processes load SoundID at the same time: one filter is measured at a time, and none while a window is open or
    opens. A helper that is not needed any more is not killed, because SoundID writes settings that all its hosts share while it
    loads. A pipe closes, also if Lowline crashes, and the helper ends itself as soon as it has loaded.
  - There is one file for each sample rate of the device, next to the settings (`<lane>-<slot>.<sample rate>.filter`).
    It counts only for the same settings and version of the plugin, as the helper has read them, and has a checksum. Each helper measures all rates, first the
    one that plays. So a lane starts, and a device changes its sample rate or buffer, without loading the plugin.
    If the plugin is not installed, the lane is silent all the same.
  - That also saves the disk: SoundID writes 11 MB whenever it is loaded with its settings (it rewrites its `cfg.json` five
    times), but nothing for another sample rate. A changed setting costs about 32 MB with the window and both helpers.
  - For its window the plugin is loaded and plays itself, so that changes are heard at once. After it closes, the
    filter is measured again if anything has changed.
  - The change between both happens inside the running lane (`swap.rs`): the new one listens until it has filled up, then
    5 ms of crossfade. Largest difference in a simulation: -116 dBFS.
  - The first 512 samples of the filter are computed directly, the rest in parts of 512 with the FFT, so nothing is delayed.
    At 16 frames and 48 kHz this takes 0.35 % of a performance core (measured alone), its longest block 6 of 333 us;
    at 192 kHz 11 of 83 us.
  - On a Scarlett 18i8 at 16 frames: a start with a known filter takes 0.2 s, 0.93 % CPU in all, 10 MB, and writes nothing.
    After its window was open, 90 to 250 MB stay with the program. That is memory which SoundID does not give back: 105 MB
    without any window, however often it is loaded, and about 5 MB more each time its window opens (measured 16 times). It is
    not in use, so macOS compresses it (99 of 109 MB after an hour), and it is gone when Lowline starts again. Lowline's own
    windows and views are all freed; with AULowpass 48 MB stay, however often it is opened. Apple's AUNBandEQ keeps some 20 MB more
    each time, also without a window.
- When it runs itself, SoundID Reference spreads its work over four threads of its own. With 16 frames that is 8.5 to 9 % of a performance core
  (measured on an M3 Pro). When the Mac is idle, macOS moves the same work to the slower efficiency cores, and the
  activity monitor shows 25 to 28 %, for the same number of instructions.
- A plugin whose content does not follow the size of its view gets a window of a fixed size.
- A plugin crash ends the process. launchd starts it again. After three crashes within two minutes the lanes start
  switched off, and the menu says so.

## Configuration

`~/Library/Application Support/Lowline/config.toml`, read at start and again whenever the file changes. A file with
an error changes nothing; the running setup continues and the menu shows the message with its line. The menu writes
only `enabled`, `bypass` and `buffer`, without destroying comments (`toml_edit`).

    [device.scarlett]
    uid = "..."                # `lowline devices` prints them
    name = "Scarlett 18i8 USB" # used if uid is missing
    buffer = 16                # frames; raised to the device's minimum
    # sample_rate = 48000      # only if Lowline should set it

    [[lane]]
    name = "Speakers"
    enabled = true             # the default
    # margin_ms = 1.0          # reserve between devices, see above
    inputs = ["scarlett:11", "scarlett:12"]
    outputs = ["scarlett:3", "scarlett:4"]
    [[lane.plugin]]
    id = "aufx/PSTj/SoWp"      # `lowline plugins` prints them
    # bypass = false
    # channels_out = 2         # default: as many as go in

    [[lane]]
    name = "Phones 2"
    enabled = false
    inputs = ["scarlett:11", "scarlett:12"]
    outputs = [{ to = "scarlett:5", gain_db = 0.0 }, "scarlett:6"]

Channels count from 1. An output takes the lane channel with its own place in the list, or the one in `from`. `buffer`
and `sample_rate` are set once per connection and only for devices of enabled lanes; a device that refuses is used as it
is. After a change of the rate from outside the buffer is set again, because macOS changes it too. `LOWLINE_HOME`
replaces the folder.

## Tray

`core/menu.rs` decides about icon, entries and words, `mac/tray.rs` turns them into `NSMenuItem`s.

The icon is an SF Symbol (template image) and follows the state by itself: `waveform` (running), `waveform.slash`
(nothing is on), `waveform.badge.magnifyingglass` (a lane waits, for example for a device) and
`waveform.badge.exclamationmark` (a line at the top of the menu, or a lane that needs the user). Of several lanes the
one in trouble counts. The menu is flat, so that everything common is one click after opening it:

    Speakers                     lane; a click switches it, a checkmark means on
      4.3 ms                     second line: delay, dropouts, missing outputs, or why it waits and what to do
        SoundID Reference...     opens the window
        Bypass SoundID Reference
    Phones 2
      Off
    -----
    Scarlett 18i8 USB            > Buffer Size: 16 frames (4.3 ms), 32, 64, 128
      48 kHz, 16 frames
    No Dropouts                  or "3 Dropouts, Reset", for all lanes that run
    -----
    Edit Configuration...   Open at Login   Quit Lowline

Problems (a broken config, a failed save) are at the top. An error says in plain words what has happened and what to do,
with an entry that opens the right place if there is one; its technical cause is in the tooltip only. Before macOS 14.4
there is no second line, so its text follows the name.

The menu is built when it opens, from what the engine knows already: no device is asked, and of the plugins only their
delay. The delay is calculated from what the drivers and plugins report, for the slowest input to the first output.
Dropouts are under- and overruns, plugin errors and overloads of the clock device.

Not in version 1: editing the wiring in the menu, meters, recording, MIDI, VST3.

## Command line

The same binary: `lowline devices`, `lowline plugins`, `lowline check [config]`, `lowline import-state <file> <lane> <slot>`,
`lowline run --headless [--seconds n]`. Without arguments it is the tray program.

## Permission and signing

Reading any input, a loopback included, needs the microphone permission: `NSMicrophoneUsageDescription`, bundle id
`io.github.hollarob.lowline`, `LSUIElement`. The app bundle is signed with a certificate, so that the permission survives an
update: releases with a Developer ID and notarised by Apple, own builds with an Apple Development certificate if there is one, else ad hoc
([DEVELOPING.md](DEVELOPING.md)). The hardened runtime has exceptions so that third-party plugins load. Without permission macOS delivers
silence, so the program detects the state, opens no device without it, and shows it in the menu. macOS asks once, when a
lane is switched on for the first time.
