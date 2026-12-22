//! A device's callback: it moves samples between CoreAudio's buffers and a [`DeviceGraph`].

use super::{check, hal};
use crate::core::graph::{DeviceGraph, Handle, Node};
use crate::core::plan::DeviceSpec;
use crate::core::stats::DeviceStats;
use crate::core::util::Planar;
use assert_no_alloc::assert_no_alloc;
use objc2_core_audio::*;
use objc2_core_audio_types::*;
use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{
    AtomicBool,
    Ordering::{Relaxed, SeqCst},
};
use std::time::{Duration, Instant};

/// A callback that has not come for so long will not come any more; the largest block takes 0.1 s.
const DEAD: Duration = Duration::from_millis(250);

/// What the callback owns.
struct Run {
    graph: DeviceGraph,
    input: Planar,
    output: Planar,
    used_inputs: Vec<usize>,
    used_outputs: Vec<usize>,
    rate: f64,
    seconds_per_tick: f64,
}

/// Shared between a callback and the control thread. One is leaked per started device (some
/// hundred bytes), so that a callback that comes late, after the device was stopped, still finds
/// valid memory with `ended` set.
struct Shared {
    busy: AtomicBool,
    ended: AtomicBool,
    run: UnsafeCell<Option<Run>>,
    stats: DeviceStats,
}

// SAFETY: `run` is used by the callback between setting and clearing `busy`, if `ended` is not set,
// and by the control thread only after it has set `ended` and seen `busy` cleared.
unsafe impl Sync for Shared {}

/// A running device.
pub struct Stream {
    object: u32,
    id: AudioDeviceIOProcID,
    shared: &'static Shared,
    /// Blocks that overwrite everything the device may still play.
    ring: u64,
    pub handle: Handle,
}

impl Stream {
    pub fn start(spec: &DeviceSpec) -> Result<Self, String> {
        let (graph, handle) = DeviceGraph::new(spec.rate);
        let frames = spec.buffer as usize;
        // SAFETY: no precondition.
        let ticks = unsafe { AudioGetHostClockFrequency() };
        let run = Run {
            graph,
            input: Planar::new(spec.inputs, frames),
            output: Planar::new(spec.outputs, frames),
            used_inputs: spec.used_inputs.clone(),
            used_outputs: spec.used_outputs.clone(),
            rate: spec.rate,
            seconds_per_tick: 1.0 / ticks,
        };
        let shared: &'static Shared = Box::leak(Box::new(Shared {
            busy: AtomicBool::new(false),
            ended: AtomicBool::new(false),
            run: UnsafeCell::new(Some(run)),
            stats: DeviceStats::default(),
        }));
        let context = std::ptr::from_ref(shared).cast_mut().cast::<c_void>();
        // If a device does not tell, more than any known one has.
        let ring = hal::get::<u32>(spec.object, hal::RING, hal::GLOBAL).filter(|r| *r > 0).unwrap_or(16_384);
        // Two more blocks are on their way when a callback returns.
        let ring = u64::from(ring.div_ceil(spec.buffer.max(1))) + 3;
        let mut stream = Self { object: spec.object, id: None, shared, ring, handle };
        // SAFETY: `context` stays valid forever; the callback treats it as `&Shared`.
        unsafe {
            let id = NonNull::from(&mut stream.id);
            check(AudioDeviceCreateIOProcID(spec.object, Some(callback), context, id), "opening the device")?;
            hal::use_streams(spec.object, hal::INPUT, stream.id, &spec.used_inputs);
            hal::use_streams(spec.object, hal::OUTPUT, stream.id, &spec.used_outputs);
            // The counter of overloads is not essential; without it the callback's own timing remains.
            let overload = hal::address(kAudioDeviceProcessorOverload, hal::GLOBAL);
            AudioObjectAddPropertyListener(spec.object, NonNull::from(&overload), Some(on_overload), context);
            let started = check(AudioDeviceStart(spec.object, stream.id), "starting the device");
            if let Err(error) = started {
                stream.stop();
                return Err(error);
            }
        }
        Ok(stream)
    }

    pub fn stats(&self) -> &'static DeviceStats {
        &self.shared.stats
    }

    /// Waits until the silence after the last lane has reached every part of the device's ring
    /// buffer. A device that stops earlier cuts off the fade-out, and often plays a block of old sound
    /// from the ring's previous round. Takes about 0.25 s, and no longer than `DEAD` if the device is gone.
    fn drain(&self) {
        let blocks = || self.shared.stats.blocks.load(Relaxed);
        let end = blocks() + self.ring;
        let (mut last, mut since) = (blocks(), Instant::now());
        while last < end && since.elapsed() < DEAD {
            std::thread::sleep(Duration::from_millis(5));
            let now = blocks();
            if now != last {
                (last, since) = (now, Instant::now());
            }
        }
    }

    /// Ends the callback and returns the nodes it still had. Errors do not matter here: the
    /// device may be gone already.
    pub fn stop(self) -> Vec<Box<Node>> {
        self.drain();
        let context = std::ptr::from_ref(self.shared).cast_mut().cast::<c_void>();
        // SAFETY: the same values as in `start`.
        unsafe {
            AudioDeviceStop(self.object, self.id);
            AudioDeviceDestroyIOProcID(self.object, self.id);
            let overload = hal::address(kAudioDeviceProcessorOverload, hal::GLOBAL);
            AudioObjectRemovePropertyListener(
                self.object,
                NonNull::from(&overload),
                Some(on_overload),
                context,
            );
        }
        self.shared.ended.store(true, SeqCst);
        while self.shared.busy.load(SeqCst) {
            std::thread::sleep(Duration::from_micros(100));
        }
        // SAFETY: `ended` is set and `busy` is not: no callback uses it now or later.
        let run = unsafe { (*self.shared.run.get()).take() };
        run.map(|run| run.graph.into_nodes()).unwrap_or_default()
    }
}

unsafe extern "C-unwind" fn on_overload(
    _object: u32,
    _count: u32,
    _addresses: NonNull<AudioObjectPropertyAddress>,
    context: *mut c_void,
) -> i32 {
    // SAFETY: registered in `Stream::start` with a leaked `Shared`.
    let shared = unsafe { &*context.cast_const().cast::<Shared>() };
    shared.stats.overloads.fetch_add(1, Relaxed);
    0
}

/// Lets the processor treat denormal numbers as zero; they would slow it down a lot.
fn flush_denormals() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: sets the FZ bit of the floating point control register of this thread, which belongs
    // to this program's callback.
    unsafe {
        let mut control: u64;
        std::arch::asm!("mrs {}, fpcr", out(reg) control, options(nomem, nostack));
        control |= 1 << 24;
        std::arch::asm!("msr fpcr, {}", in(reg) control, options(nomem, nostack));
    }
    #[cfg(not(target_arch = "aarch64"))]
    compile_error!("Lowline supports Apple Silicon only");
}

unsafe extern "C-unwind" fn callback(
    _device: u32,
    now: NonNull<AudioTimeStamp>,
    input: NonNull<AudioBufferList>,
    _input_time: NonNull<AudioTimeStamp>,
    output: NonNull<AudioBufferList>,
    _output_time: NonNull<AudioTimeStamp>,
    context: *mut c_void,
) -> i32 {
    // SAFETY: `context` is a leaked `Shared`; for `run` see there. CoreAudio's pointers are valid
    // during the call.
    unsafe {
        let shared = &*context.cast_const().cast::<Shared>();
        shared.busy.store(true, SeqCst);
        if !shared.ended.load(SeqCst)
            && let Some(run) = &mut *shared.run.get()
        {
            assert_no_alloc(|| run.block(now.as_ref(), input, output, &shared.stats));
        }
        shared.busy.store(false, SeqCst);
    }
    0
}

/// One of CoreAudio's buffers with its place among the device's channels.
struct Buffer {
    data: *mut f32,
    first: usize,
    channels: usize,
    frames: usize,
}

/// # Safety
/// `list` must be valid, with as many buffers as it says.
unsafe fn buffers(list: NonNull<AudioBufferList>) -> impl Iterator<Item = Buffer> {
    let list = list.as_ptr();
    // SAFETY: see above.
    let (count, base) =
        unsafe { ((*list).mNumberBuffers, (&raw mut (*list).mBuffers).cast::<AudioBuffer>()) };
    let mut first = 0;
    (0..count as usize).map(move |i| {
        // SAFETY: `i` is below the number of buffers.
        let buffer = unsafe { &*base.add(i) };
        let channels = buffer.mNumberChannels as usize;
        let place = first;
        first += channels;
        Buffer {
            data: buffer.mData.cast(),
            first: place,
            channels,
            frames: (buffer.mDataByteSize as usize / size_of::<f32>()).checked_div(channels).unwrap_or(0),
        }
    })
}

impl Run {
    /// # Safety
    /// The lists must be valid and hold interleaved 32-bit floats.
    unsafe fn block(
        &mut self,
        now: &AudioTimeStamp,
        input: NonNull<AudioBufferList>,
        output: NonNull<AudioBufferList>,
        stats: &DeviceStats,
    ) {
        let begin = Instant::now();
        flush_denormals();
        // SAFETY: passed on.
        let (inputs, outputs) = (|| unsafe { buffers(input) }, || unsafe { buffers(output) });
        let frames = outputs().chain(inputs()).map(|b| b.frames).max().unwrap_or(0);
        let ticks = if now.mFlags.contains(AudioTimeStampFlags::HostTimeValid) {
            now.mHostTime
        } else {
            // SAFETY: no precondition; reads a register.
            unsafe { AudioGetCurrentHostTime() }
        };
        let time = ticks as f64 * self.seconds_per_tick;

        // Normally one round: the buffers have the size that the device was started with.
        let mut done = 0;
        while done < frames {
            let count = (frames - done).min(self.input.frames().max(self.output.frames()));
            if count == 0 {
                break;
            }
            for buffer in inputs() {
                for &channel in &self.used_inputs {
                    if !(buffer.first..buffer.first + buffer.channels).contains(&channel) {
                        continue;
                    }
                    let to = self.input.ch_mut(channel).iter_mut().take(count);
                    if buffer.data.is_null() || buffer.frames < done + count {
                        to.for_each(|x| *x = 0.0);
                        stats.bad_layout.fetch_add(1, Relaxed);
                        continue;
                    }
                    let offset = done * buffer.channels + channel - buffer.first;
                    for (i, x) in to.enumerate() {
                        // SAFETY: frame `done + i` is below `buffer.frames`, checked above.
                        *x = unsafe { *buffer.data.add(offset + i * buffer.channels) };
                    }
                }
            }
            let now = time + done as f64 / self.rate;
            self.graph.process(&self.input, &mut self.output, count, now);
            for buffer in outputs() {
                if buffer.data.is_null() {
                    continue; // A stream that was switched off.
                }
                for &channel in &self.used_outputs {
                    if !(buffer.first..buffer.first + buffer.channels).contains(&channel) {
                        continue;
                    }
                    if buffer.frames < done + count {
                        stats.bad_layout.fetch_add(1, Relaxed);
                        continue;
                    }
                    let offset = done * buffer.channels + channel - buffer.first;
                    for (i, x) in self.output.ch(channel).iter().take(count).enumerate() {
                        // SAFETY: as above.
                        unsafe { *buffer.data.add(offset + i * buffer.channels) = *x };
                    }
                }
            }
            done += count;
        }
        let load = begin.elapsed().as_secs_f64() * self.rate / frames.max(1) as f64;
        stats.load.add(load as f32);
        if load > 1.0 {
            stats.overloads.fetch_add(1, Relaxed);
        }
        stats.blocks.fetch_add(1, Relaxed);
    }
}
