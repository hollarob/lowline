//! Hosting Audio Units. Everything except [`Processor::process`] happens on the main thread.

use super::{check, status};
use crate::core::config::PluginId;
use crate::core::graph::Processor;
use crate::core::util::Planar;
use objc2_audio_toolbox::*;
use objc2_core_audio_types::*;
use objc2_core_foundation::*;
use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::mem::{MaybeUninit, size_of};
use std::ptr::{NonNull, null, null_mut};
use std::sync::Arc;

const MAX_CHANNELS: usize = 64;

fn description(id: PluginId) -> AudioComponentDescription {
    let [kind, subtype, manufacturer] = id.0;
    AudioComponentDescription {
        componentType: kind,
        componentSubType: subtype,
        componentManufacturer: manufacturer,
        componentFlags: 0,
        componentFlagsMask: 0,
    }
}

pub struct PluginInfo {
    pub id: PluginId,
    /// "Manufacturer: Name"
    pub name: String,
    pub version: String,
    pub is_v3: bool,
}

/// All installed effects.
pub fn list() -> Vec<PluginInfo> {
    let mut found = Vec::new();
    for kind in [*b"aufx", *b"aumf"] {
        let wanted = description(PluginId([u32::from_be_bytes(kind), 0, 0]));
        let mut component = null_mut();
        loop {
            // SAFETY: a null component starts the search, zeros in the description match anything.
            component = unsafe { AudioComponentFindNext(component, NonNull::from(&wanted)) };
            if component.is_null() {
                break;
            }
            found.extend(info(component));
        }
    }
    found.sort_by_key(|p| p.name.to_lowercase());
    found
}

/// One installed plugin.
pub fn find(id: PluginId) -> Option<PluginInfo> {
    // SAFETY: starts the search at the first component.
    let component = unsafe { AudioComponentFindNext(null_mut(), NonNull::from(&description(id))) };
    if component.is_null() { None } else { info(component) }
}

fn info(component: AudioComponent) -> Option<PluginInfo> {
    let mut description = description(PluginId([0; 3]));
    let mut version = 0u32;
    let mut name: *const CFString = null();
    // SAFETY: `component` comes from AudioComponentFindNext; the name is owned by the caller.
    let name = unsafe {
        if AudioComponentGetDescription(component, NonNull::from(&mut description)) != 0 {
            return None;
        }
        AudioComponentGetVersion(component, NonNull::from(&mut version));
        AudioComponentCopyName(component, NonNull::from(&mut name));
        NonNull::new(name.cast_mut()).map(|n| CFRetained::from_raw(n).to_string())
    };
    Some(PluginInfo {
        id: PluginId([
            description.componentType,
            description.componentSubType,
            description.componentManufacturer,
        ]),
        name: name.unwrap_or_default(),
        version: format!("{}.{}.{}", version >> 16, version >> 8 & 0xff, version & 0xff),
        is_v3: is_v3(&description),
    })
}

fn is_v3(description: &AudioComponentDescription) -> bool {
    description.componentFlags & AudioComponentFlags::IsV3AudioUnit.0 != 0
}

/// What the plugin's input callback reads from.
struct Feed {
    input: *const Planar,
    channels: usize,
    frames: usize,
    pulled: usize,
    /// The input is lent to the plugin as a copy, because plugins may write into it.
    copy: Planar,
}

pub(super) struct Unit {
    unit: AudioUnit,
    feed: UnsafeCell<Feed>,
}

// SAFETY: Audio Units may be rendered on one thread while another one uses their properties. `feed`
// is only touched by the thread that renders, inside `Processor::process`.
unsafe impl Send for Unit {}
unsafe impl Sync for Unit {}

impl Drop for Unit {
    fn drop(&mut self) {
        // SAFETY: the last reference is gone, so nobody renders. The control thread takes the
        // processors back before it drops them, and views are dropped there too, therefore this is the
        // main thread.
        unsafe {
            AudioUnitUninitialize(self.unit);
            AudioComponentInstanceDispose(self.unit);
        }
    }
}

/// The settings that need the plugin to be initialised again.
#[derive(Clone, Copy, PartialEq)]
pub struct Format {
    pub rate: f64,
    pub channels_in: usize,
    pub channels_out: usize,
    pub frames: usize,
}

/// A loaded plugin.
pub struct Instance {
    unit: Arc<Unit>,
    id: PluginId,
    name: String,
    format: Option<Format>,
}

/// Takes the result of [`Instance::open`]; may be called on any thread.
pub type Opened = Box<dyn FnOnce(Result<Instance, String>) + Send>;

// SAFETY: only used to hand a new instance to the main thread.
unsafe impl Send for Instance {}

impl Instance {
    /// Loads a plugin and calls `done`: at once for the usual plugins (AUv2), later and on another
    /// thread for app extensions (AUv3).
    pub fn open(id: PluginId, done: Opened) {
        // SAFETY: starts the search at the first component.
        let component = unsafe { AudioComponentFindNext(null_mut(), NonNull::from(&description(id))) };
        if component.is_null() {
            return done(Err(format!("plugin {id} is not installed")));
        }
        let mut found = description(id);
        // SAFETY: `component` is valid.
        unsafe { AudioComponentGetDescription(component, NonNull::from(&mut found)) };
        let name = info(component).map(|i| i.name).unwrap_or_default();
        let wrap = move |unit: AudioUnit, code: i32| {
            if code != 0 || unit.is_null() {
                return Err(format!("{name} does not load: {}", status(code)));
            }
            let feed = Feed { input: null(), channels: 0, frames: 0, pulled: 0, copy: Planar::new(0, 0) };
            let unit = Arc::new(Unit { unit, feed: UnsafeCell::new(feed) });
            Ok(Self { unit, id, name: name.clone(), format: None })
        };
        if !is_v3(&found) {
            let mut unit = null_mut();
            // SAFETY: `component` is valid and `unit` receives the instance.
            let code = unsafe { AudioComponentInstanceNew(component, NonNull::from(&mut unit)) };
            return done(wrap(unit, code));
        }
        // Inside this process if the plugin allows it, else in the system's own process for it.
        let options = if found.componentFlags & AudioComponentFlags::CanLoadInProcess.0 != 0 {
            AudioComponentInstantiationOptions::LoadInProcess
        } else {
            AudioComponentInstantiationOptions::empty()
        };
        let done = std::sync::Mutex::new(Some(done));
        let block = block2::RcBlock::new(move |unit: AudioComponentInstance, code: i32| {
            let done = done.lock().ok().and_then(|mut done| done.take());
            if let Some(done) = done {
                done(wrap(unit, code));
            }
        });
        // SAFETY: `component` is valid; the system keeps the block until it has called it.
        unsafe { AudioComponentInstantiate(component, options, &block) };
    }

    pub fn id(&self) -> PluginId {
        self.id
    }

    /// The name without the manufacturer.
    pub fn name(&self) -> &str {
        self.name.split_once(": ").map_or(&self.name, |(_, name)| name)
    }

    pub fn unit(&self) -> AudioUnit {
        self.unit.unit
    }

    /// Keeps the plugin alive for what needs it, such as its view.
    pub(super) fn share(&self) -> Arc<Unit> {
        self.unit.clone()
    }

    fn set<T>(&self, what: &str, property: u32, scope: u32, value: &T) -> Result<(), String> {
        // SAFETY: every caller passes the type that belongs to the property.
        let code = unsafe {
            let data = std::ptr::from_ref(value).cast();
            AudioUnitSetProperty(self.unit(), property, scope, 0, data, size_of::<T>() as u32)
        };
        check(code, what).map_err(|e| format!("{}: {e}", self.name()))
    }

    /// Prepares the plugin and returns the part that runs in the callback. The previous
    /// processor must be gone.
    pub fn prepare(&mut self, format: Format) -> Result<Box<dyn Processor>, String> {
        if self.format != Some(format) {
            self.format = None;
            self.check_channels(format.channels_in, format.channels_out)?;
            // SAFETY: the unit is valid and not being rendered.
            unsafe { AudioUnitUninitialize(self.unit()) };
            for (scope, channels) in
                [(kAudioUnitScope_Input, format.channels_in), (kAudioUnitScope_Output, format.channels_out)]
            {
                let stream = AudioStreamBasicDescription {
                    mSampleRate: format.rate,
                    mFormatID: kAudioFormatLinearPCM,
                    mFormatFlags: kAudioFormatFlagsNativeFloatPacked | kAudioFormatFlagIsNonInterleaved,
                    mBytesPerPacket: 4,
                    mFramesPerPacket: 1,
                    mBytesPerFrame: 4,
                    mChannelsPerFrame: channels as u32,
                    mBitsPerChannel: 32,
                    mReserved: 0,
                };
                let what = format!("{channels} channels at {} Hz", format.rate);
                self.set(&what, kAudioUnitProperty_StreamFormat, scope, &stream)?;
            }
            let callback = AURenderCallbackStruct {
                inputProc: Some(supply),
                inputProcRefCon: self.unit.feed.get().cast(),
            };
            let scope = kAudioUnitScope_Input;
            self.set("its input", kAudioUnitProperty_SetRenderCallback, scope, &callback)?;
            // Some plugins size their work by this; very small values are unusual.
            let most = format.frames.max(512) as u32;
            let scope = kAudioUnitScope_Global;
            self.set("block size", kAudioUnitProperty_MaximumFramesPerSlice, scope, &most)?;
            // SAFETY: the unit is valid.
            check(unsafe { AudioUnitInitialize(self.unit()) }, "starting")
                .map_err(|e| format!("{}: {e}", self.name()))?;
            // SAFETY: the unit is not being rendered, so nobody else uses `feed`.
            let feed = unsafe { &mut *self.unit.feed.get() };
            feed.channels = format.channels_in;
            feed.copy = Planar::new(format.channels_in, format.frames);
            self.format = Some(format);
        }
        // Else a delay or reverb would play what it still holds from the last time. Starting alone does
        // not clear everything either: a compressor (AUDynamicsProcessor) keeps its gain.
        // SAFETY: the unit is valid and not being rendered.
        check(unsafe { AudioUnitReset(self.unit(), kAudioUnitScope_Global, 0) }, "resetting")
            .map_err(|e| format!("{}: {e}", self.name()))?;
        Ok(Box::new(Renderer {
            unit: self.unit.clone(),
            channels_out: format.channels_out,
            time: 0.0,
            list: BufferList { count: 0, buffers: [EMPTY; MAX_CHANNELS] },
        }))
    }

    /// Compares the channels with those that the plugin lists. Most plugins refuse others themselves,
    /// but some start anyway and leave channels silent (AUReverb2 with 2 in and 4 out).
    fn check_channels(&self, inputs: usize, outputs: usize) -> Result<(), String> {
        let mut list = [AUChannelInfo { inChannels: 0, outChannels: 0 }; 256];
        let mut size = size_of_val(&list) as u32;
        // SAFETY: the buffer has the size that is passed along.
        let code = unsafe {
            let (property, scope) = (kAudioUnitProperty_SupportedNumChannels, kAudioUnitScope_Global);
            let (data, size) = (NonNull::from(&mut list).cast(), NonNull::from(&mut size));
            AudioUnitGetProperty(self.unit(), property, scope, 0, data, size)
        };
        let count = if code == 0 { size as usize / size_of::<AUChannelInfo>() } else { 0 };
        let listed = &list[..count.min(list.len())];
        // Without a list, the plugin itself has the last word.
        let fits = listed.is_empty() || listed.iter().any(|c| fits(*c, inputs, outputs));
        if fits && inputs.max(outputs) <= MAX_CHANNELS {
            return Ok(());
        }
        Err(format!("{}: {inputs} channels in and {outputs} out are not supported", self.name()))
    }

    /// Delay in seconds that the plugin reports.
    pub fn latency(&self) -> f64 {
        self.get::<f64>(kAudioUnitProperty_Latency).unwrap_or(0.0)
    }

    /// A global property. Only for types that accept any content.
    pub(super) fn get<T: Copy>(&self, property: u32) -> Option<T> {
        let mut value = MaybeUninit::<T>::uninit();
        let mut size = size_of::<T>() as u32;
        // SAFETY: the buffer has the size that is passed along; see above for the content.
        unsafe {
            let data = NonNull::from(&mut value).cast();
            let size = NonNull::from(&mut size);
            let code = AudioUnitGetProperty(self.unit(), property, kAudioUnitScope_Global, 0, data, size);
            (code == 0 && size.read() as usize == size_of::<T>()).then(|| value.assume_init())
        }
    }

    /// The plugin's settings as a property list.
    pub fn state(&self) -> Result<Vec<u8>, String> {
        let state = self.get::<*mut CFPropertyList>(kAudioUnitProperty_ClassInfo).and_then(NonNull::new);
        let state = state.ok_or_else(|| format!("{} does not give its state", self.name()))?;
        // SAFETY: the caller owns the returned property list.
        let state = unsafe { CFRetained::from_raw(state) };
        let format = CFPropertyListFormat::BinaryFormat_v1_0;
        // SAFETY: no options, and errors are not asked for.
        let data = unsafe { CFPropertyListCreateData(None, Some(&state), format, 0, null_mut()) };
        data.map(|d| d.to_vec()).ok_or_else(|| format!("the state of {} cannot be stored", self.name()))
    }

    pub fn set_state(&self, data: &[u8]) -> Result<(), String> {
        // Whether a plugin notices that a state is not its own is up to the plugin.
        let owner = state_owner(data).map_err(|e| format!("{}: its saved state: {e}", self.name()))?;
        if owner != self.id {
            return Err(format!("{}: its saved state belongs to {owner}", self.name()));
        }
        let state = read_state(data)?;
        let state: *const CFPropertyList = CFRetained::as_ptr(&state).as_ptr();
        self.set("its saved state", kAudioUnitProperty_ClassInfo, kAudioUnitScope_Global, &state)
    }
}

/// Whether an entry of `kAudioUnitProperty_SupportedNumChannels` allows these channels.
fn fits(entry: AUChannelInfo, inputs: usize, outputs: usize) -> bool {
    let (most_in, most_out) = (i32::from(entry.inChannels), i32::from(entry.outChannels));
    // -1 and -2 stand for any number, lower values for a total that must not be exceeded.
    let side = |entry: i32, channels: usize| match entry {
        -2 | -1 => true,
        ..-2 => channels <= entry.unsigned_abs() as usize,
        _ => channels == entry as usize,
    };
    // Twice -1 means any number, but the same on both sides.
    side(most_in, inputs) && side(most_out, outputs) && ((most_in, most_out) != (-1, -1) || inputs == outputs)
}

fn read_state(data: &[u8]) -> Result<CFRetained<CFPropertyList>, String> {
    let data = CFData::from_bytes(data);
    // SAFETY: no options, and neither format nor errors are asked for.
    unsafe { CFPropertyListCreateWithData(None, Some(&data), 0, null_mut(), null_mut()) }
        .ok_or_else(|| "not a property list".into())
}

/// Which plugin a saved state belongs to.
pub fn state_owner(data: &[u8]) -> Result<PluginId, String> {
    let state = read_state(data)?;
    let state = state.downcast_ref::<CFDictionary>().ok_or("not the state of an Audio Unit")?;
    let code = |key: &str| {
        let key = CFString::from_str(key);
        // SAFETY: the keys of a property list are strings; the value is checked before its use.
        let value = unsafe { state.value(CFRetained::as_ptr(&key).as_ptr().cast_const().cast()) };
        let value = NonNull::new(value.cast_mut().cast::<CFType>())?;
        // SAFETY: values of property lists are CoreFoundation objects, alive as long as `state`.
        unsafe { value.as_ref() }.downcast_ref::<CFNumber>()?.as_i64().map(|n| n as u32)
    };
    match (code("type"), code("subtype"), code("manufacturer")) {
        (Some(kind), Some(subtype), Some(manufacturer)) => Ok(PluginId([kind, subtype, manufacturer])),
        _ => Err("not the state of an Audio Unit".into()),
    }
}

/// An AudioBufferList with room for more than one buffer.
#[repr(C)]
struct BufferList {
    count: u32,
    buffers: [AudioBuffer; MAX_CHANNELS],
}

const EMPTY: AudioBuffer = AudioBuffer { mNumberChannels: 1, mDataByteSize: 0, mData: null_mut() };

struct Renderer {
    unit: Arc<Unit>,
    channels_out: usize,
    time: f64,
    list: BufferList,
}

// SAFETY: the pointers in `list` are set anew for every block.
unsafe impl Send for Renderer {}

impl Processor for Renderer {
    fn process(&mut self, input: &Planar, output: &mut Planar, frames: usize) -> bool {
        let bytes = (frames * size_of::<f32>()) as u32;
        self.list.count = self.channels_out as u32;
        for (channel, buffer) in self.list.buffers.iter_mut().take(self.channels_out).enumerate() {
            let data = output.ch_mut(channel);
            if data.len() < frames {
                return false;
            }
            *buffer = AudioBuffer { mData: data.as_mut_ptr().cast(), mDataByteSize: bytes, ..EMPTY };
        }
        // SAFETY: `feed` is only read by `supply` during AudioUnitRender below, on this thread, while
        // `input` is borrowed. The buffer list has the layout of AudioBufferList.
        let (code, flags) = unsafe {
            let feed = &mut *self.unit.feed.get();
            (feed.input, feed.frames, feed.pulled) = (input, frames, 0);
            let mut time = MaybeUninit::<AudioTimeStamp>::zeroed().assume_init();
            time.mSampleTime = self.time;
            time.mHostTime = objc2_core_audio::AudioGetCurrentHostTime();
            time.mFlags = AudioTimeStampFlags::SampleTimeValid | AudioTimeStampFlags::HostTimeValid;
            let mut flags = AudioUnitRenderActionFlags::empty();
            let code = AudioUnitRender(
                self.unit.unit,
                &mut flags,
                NonNull::from(&time),
                0,
                frames as u32,
                NonNull::from(&mut self.list).cast(),
            );
            (*self.unit.feed.get()).input = null();
            (code, flags)
        };
        self.time += frames as f64;
        if code != 0 {
            return false;
        }
        let silent = flags.contains(AudioUnitRenderActionFlags::UnitRenderAction_OutputIsSilence);
        for (channel, buffer) in self.list.buffers.iter().take(self.channels_out).enumerate() {
            let data = output.ch_mut(channel);
            let from = buffer.mData.cast_const().cast::<f32>();
            if silent {
                data.iter_mut().take(frames).for_each(|x| *x = 0.0);
            } else if from != data.as_ptr() {
                // The plugin has put a buffer of its own into the list.
                if from.is_null() || buffer.mDataByteSize < bytes {
                    return false;
                }
                // SAFETY: the plugin's buffer holds `frames` samples and is not ours.
                unsafe { std::ptr::copy(from, data.as_mut_ptr(), frames) };
            }
        }
        true
    }
}

/// Called by the plugin to get its input.
unsafe extern "C-unwind" fn supply(
    context: NonNull<c_void>,
    _flags: NonNull<AudioUnitRenderActionFlags>,
    _time: NonNull<AudioTimeStamp>,
    _bus: u32,
    frames: u32,
    list: *mut AudioBufferList,
) -> i32 {
    // SAFETY: `context` is the `feed` of a living unit, filled by `process` further up the stack.
    unsafe {
        let feed = &mut *context.cast::<Feed>().as_ptr();
        let start = feed.pulled;
        let frames = frames as usize;
        let Some(input) = feed.input.as_ref() else { return kAudioUnitErr_NoConnection };
        if list.is_null() || start + frames > feed.frames {
            return kAudioUnitErr_TooManyFramesToProcess;
        }
        feed.pulled += frames;
        let buffers = (&raw mut (*list).mBuffers).cast::<AudioBuffer>();
        for channel in 0..(*list).mNumberBuffers as usize {
            let buffer = &mut *buffers.add(channel);
            let from = input.ch(channel).get(start..start + frames);
            let Some(from) = from.filter(|_| channel < feed.channels) else {
                if buffer.mData.is_null() {
                    return kAudioUnitErr_NoConnection;
                }
                std::ptr::write_bytes(buffer.mData.cast::<f32>(), 0, frames);
                continue;
            };
            if buffer.mData.is_null() {
                let Some(copy) = feed.copy.ch_mut(channel).get_mut(start..start + frames) else {
                    return kAudioUnitErr_TooManyFramesToProcess;
                };
                buffer.mData = copy.as_mut_ptr().cast();
                buffer.mDataByteSize = (frames * size_of::<f32>()) as u32;
            }
            std::ptr::copy(from.as_ptr(), buffer.mData.cast(), frames);
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_lists_are_read_as_apple_describes_them() {
        let allows = |entry: (i16, i16), inputs, outputs| {
            fits(AUChannelInfo { inChannels: entry.0, outChannels: entry.1 }, inputs, outputs)
        };
        assert!(allows((1, 2), 1, 2) && !allows((1, 2), 2, 2) && !allows((1, 2), 1, 1));
        assert!(allows((-1, -1), 6, 6) && !allows((-1, -1), 1, 2));
        assert!(allows((-1, -2), 1, 2) && allows((-2, -1), 5, 3));
        assert!(allows((-1, 2), 7, 2) && !allows((-1, 2), 7, 1));
        assert!(allows((-8, -4), 8, 3) && !allows((-8, -4), 9, 3) && !allows((-8, -4), 8, 5));
    }
}
