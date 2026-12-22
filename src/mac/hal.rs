//! Reading and setting device properties.

use super::check;
use crate::core::plan::{DeviceInfo, Setting};
use objc2_core_audio::*;
use objc2_core_audio_types::*;
use objc2_core_foundation::{CFRetained, CFString};
use std::ffi::c_void;
use std::mem::{MaybeUninit, size_of};
use std::ptr::{NonNull, null};

pub const INPUT: u32 = kAudioObjectPropertyScopeInput;
pub const OUTPUT: u32 = kAudioObjectPropertyScopeOutput;
pub const GLOBAL: u32 = kAudioObjectPropertyScopeGlobal;
/// The length of a device's ring buffer in frames. For drivers it is
/// `kAudioDevicePropertyZeroTimeStampPeriod`; programs can read it as well.
pub const RING: u32 = u32::from_be_bytes(*b"ring");
pub const SYSTEM: u32 = kAudioObjectSystemObject as u32;

pub fn address(selector: u32, scope: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress { mSelector: selector, mScope: scope, mElement: 0 }
}

/// Types that CoreAudio may fill in: any bit pattern is a valid value.
///
/// # Safety
/// Only for plain C data.
pub unsafe trait Plain: Copy {}
unsafe impl Plain for u32 {}
unsafe impl Plain for i32 {}
unsafe impl Plain for f64 {}
unsafe impl Plain for AudioValueRange {}
unsafe impl Plain for AudioStreamBasicDescription {}
unsafe impl Plain for *const CFString {}

pub fn get<T: Plain>(object: u32, selector: u32, scope: u32) -> Option<T> {
    let address = address(selector, scope);
    let mut value = MaybeUninit::<T>::uninit();
    let mut size = size_of::<T>() as u32;
    // SAFETY: the buffer has the size that is passed along, and `T` accepts any content. The value
    // is only used if CoreAudio has filled all of it.
    unsafe {
        let code = AudioObjectGetPropertyData(
            object,
            NonNull::from(&address),
            0,
            null(),
            NonNull::from(&mut size),
            NonNull::from(&mut value).cast(),
        );
        (code == 0 && size as usize == size_of::<T>()).then(|| value.assume_init())
    }
}

/// The raw bytes of a property of variable length, as 8-byte words for their alignment.
fn get_words(object: u32, selector: u32, scope: u32) -> Option<(Vec<u64>, usize)> {
    let address = address(selector, scope);
    let mut size = 0u32;
    // SAFETY: only writes `size`.
    let code = unsafe {
        AudioObjectGetPropertyDataSize(object, NonNull::from(&address), 0, null(), NonNull::from(&mut size))
    };
    if code != 0 {
        return None;
    }
    let mut words = vec![0u64; (size as usize).div_ceil(8).max(1)];
    // SAFETY: `words` holds at least `size` bytes.
    let code = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&address),
            0,
            null(),
            NonNull::from(&mut size),
            NonNull::from(words.as_mut_slice()).cast(),
        )
    };
    (code == 0).then_some((words, size as usize))
}

pub fn get_list<T: Plain>(object: u32, selector: u32, scope: u32) -> Vec<T> {
    let Some((words, size)) = get_words(object, selector, scope) else { return Vec::new() };
    const { assert!(align_of::<T>() <= 8) };
    // SAFETY: the words hold `size` initialised bytes, are aligned to 8, and `T` accepts any content.
    unsafe { std::slice::from_raw_parts(words.as_ptr().cast::<T>(), size / size_of::<T>()) }.to_vec()
}

fn text(object: u32, selector: u32) -> Option<String> {
    let string = NonNull::new(get::<*const CFString>(object, selector, GLOBAL)?.cast_mut())?;
    // SAFETY: CoreAudio passes the ownership of strings to the caller.
    Some(unsafe { CFRetained::from_raw(string) }.to_string())
}

pub fn set<T: Plain>(object: u32, selector: u32, scope: u32, value: T) -> Result<(), String> {
    let address = address(selector, scope);
    // SAFETY: `value` lives during the call and has the given size.
    let code = unsafe {
        AudioObjectSetPropertyData(
            object,
            NonNull::from(&address),
            0,
            null(),
            size_of::<T>() as u32,
            NonNull::from(&value).cast(),
        )
    };
    check(code, "setting a device property")
}

/// Channels per stream.
pub fn streams(object: u32, scope: u32) -> Vec<usize> {
    let Some((words, size)) = get_words(object, kAudioDevicePropertyStreamConfiguration, scope) else {
        return Vec::new();
    };
    if size < size_of::<AudioBufferList>() {
        return Vec::new();
    }
    let list = words.as_ptr().cast::<AudioBufferList>();
    // SAFETY: the property is an AudioBufferList of `size` bytes, which starts with the number of
    // buffers. The number is limited to what fits into the memory.
    unsafe {
        let offset = std::mem::offset_of!(AudioBufferList, mBuffers);
        let count = ((*list).mNumberBuffers as usize).min((size - offset) / size_of::<AudioBuffer>());
        let first = (&raw const (*list).mBuffers).cast::<AudioBuffer>();
        (0..count).map(|i| (*first.add(i)).mNumberChannels as usize).collect()
    }
}

fn latency(object: u32, scope: u32) -> u32 {
    let read = |selector| get::<u32>(object, selector, scope).unwrap_or(0);
    let stream = get_list::<u32>(object, kAudioDevicePropertyStreams, scope).first().copied();
    read(kAudioDevicePropertyLatency)
        + read(kAudioDevicePropertySafetyOffset)
        + stream.and_then(|s| get::<u32>(s, kAudioStreamPropertyLatency, GLOBAL)).unwrap_or(0)
}

fn problem(object: u32) -> Option<String> {
    let owner = get::<i32>(object, kAudioDevicePropertyHogMode, GLOBAL).unwrap_or(-1);
    if owner != -1 && owner != std::process::id() as i32 {
        return Some("another program uses it exclusively".into());
    }
    let float = |stream: u32| {
        get::<AudioStreamBasicDescription>(stream, kAudioStreamPropertyVirtualFormat, GLOBAL).is_some_and(
            |f| {
                f.mFormatID == kAudioFormatLinearPCM
                    && f.mFormatFlags & kAudioFormatFlagIsFloat != 0
                    && f.mBitsPerChannel == 32
            },
        )
    };
    let mut streams = get_list::<u32>(object, kAudioDevicePropertyStreams, INPUT);
    streams.extend(get_list::<u32>(object, kAudioDevicePropertyStreams, OUTPUT));
    (!streams.into_iter().all(float)).then(|| "its sample format is not 32-bit float".into())
}

/// All devices that are connected and alive. Reads properties only.
pub fn devices() -> Vec<DeviceInfo> {
    let objects = get_list::<u32>(SYSTEM, kAudioHardwarePropertyDevices, GLOBAL);
    objects.into_iter().filter_map(info).collect()
}

pub fn info(object: u32) -> Option<DeviceInfo> {
    if get::<u32>(object, kAudioDevicePropertyDeviceIsAlive, GLOBAL)? == 0 {
        return None;
    }
    let range = get::<AudioValueRange>(object, kAudioDevicePropertyBufferFrameSizeRange, GLOBAL);
    let ranges = get_list::<AudioValueRange>(object, kAudioDevicePropertyAvailableNominalSampleRates, GLOBAL);
    let mut rates = Vec::new();
    for range in ranges {
        let usual = [44_100.0, 48_000.0, 88_200.0, 96_000.0, 176_400.0, 192_000.0];
        let inside = usual.into_iter().filter(|r| range.mMinimum <= *r && *r <= range.mMaximum);
        rates.extend(inside.chain([range.mMinimum, range.mMaximum]));
    }
    rates.sort_by(f64::total_cmp);
    rates.dedup();
    Some(DeviceInfo {
        object,
        uid: text(object, kAudioDevicePropertyDeviceUID)?,
        name: text(object, kAudioObjectPropertyName).unwrap_or_default(),
        inputs: streams(object, INPUT).iter().sum(),
        outputs: streams(object, OUTPUT).iter().sum(),
        rate: get(object, kAudioDevicePropertyNominalSampleRate, GLOBAL).filter(|r| *r > 0.0)?,
        buffer: get(object, kAudioDevicePropertyBufferFrameSize, GLOBAL).filter(|b| *b > 0)?,
        buffer_range: range.map_or((1, 4096), |r| (r.mMinimum as u32, r.mMaximum as u32)),
        rates,
        input_latency: latency(object, INPUT),
        output_latency: latency(object, OUTPUT),
        problem: problem(object),
    })
}

pub fn apply(object: u32, setting: &Setting) -> Result<(), String> {
    match setting {
        Setting::Buffer(frames) => set(object, kAudioDevicePropertyBufferFrameSize, GLOBAL, *frames),
        Setting::Rate(rate) => set(object, kAudioDevicePropertyNominalSampleRate, GLOBAL, *rate),
    }
}

/// Lets the Mac sleep although this program has audio devices running.
pub fn allow_sleep() -> Result<(), String> {
    set(SYSTEM, kAudioHardwarePropertySleepingIsAllowed, GLOBAL, 1u32)
}

/// Limits a callback to the streams that carry the wanted channels, so that the others cost
/// nothing. A device without this feature delivers all of them, which works as well.
pub fn use_streams(object: u32, scope: u32, id: AudioDeviceIOProcID, channels: &[usize]) {
    let streams = streams(object, scope);
    let Some(id) = id else { return };
    if streams.is_empty() {
        return;
    }
    #[repr(C)]
    struct Head {
        id: *mut c_void,
        count: u32,
    }
    const HEAD: usize = std::mem::offset_of!(AudioHardwareIOProcStreamUsage, mStreamIsOn);
    let size = HEAD + streams.len() * size_of::<u32>();
    let mut words = vec![0u64; size.div_ceil(8)];
    let mut first = 0;
    // SAFETY: `words` is large enough for the head and one u32 per stream, and aligned to 8.
    let code = unsafe {
        let base = words.as_mut_ptr();
        base.cast::<Head>().write(Head { id: id as *mut c_void, count: streams.len() as u32 });
        for (i, count) in streams.iter().enumerate() {
            let used = channels.iter().any(|c| (first..first + count).contains(c));
            base.cast::<u8>().add(HEAD).cast::<u32>().add(i).write(u32::from(used));
            first += count;
        }
        AudioObjectSetPropertyData(
            object,
            NonNull::from(&address(kAudioDevicePropertyIOProcStreamUsage, scope)),
            0,
            null(),
            size as u32,
            NonNull::new_unchecked(base).cast(),
        )
    };
    let _ = code; // See above: refusing is allowed.
}

/// A property listener that calls the functions in [`super::events`]. Ends when dropped.
pub struct Listener {
    object: u32,
    addresses: Vec<AudioObjectPropertyAddress>,
}

unsafe extern "C-unwind" fn on_change(
    _object: u32,
    count: u32,
    addresses: NonNull<AudioObjectPropertyAddress>,
    _context: *mut c_void,
) -> i32 {
    // SAFETY: CoreAudio passes `count` addresses.
    let addresses = unsafe { std::slice::from_raw_parts(addresses.as_ptr(), count as usize) };
    if addresses.iter().any(|a| a.mSelector == kAudioHardwarePropertyServiceRestarted) {
        super::events::service_restarted();
    } else {
        super::events::changed();
    }
    0
}

impl Listener {
    pub fn system() -> Self {
        Self::new(
            SYSTEM,
            &[(kAudioHardwarePropertyDevices, GLOBAL), (kAudioHardwarePropertyServiceRestarted, GLOBAL)],
        )
    }

    pub fn device(object: u32) -> Self {
        Self::new(
            object,
            &[
                (kAudioDevicePropertyDeviceIsAlive, GLOBAL),
                (kAudioDevicePropertyNominalSampleRate, GLOBAL),
                (kAudioDevicePropertyBufferFrameSize, GLOBAL),
                (kAudioDevicePropertyHogMode, GLOBAL),
                (kAudioDevicePropertyStreamConfiguration, INPUT),
                (kAudioDevicePropertyStreamConfiguration, OUTPUT),
            ],
        )
    }

    fn new(object: u32, properties: &[(u32, u32)]) -> Self {
        let mut addresses: Vec<_> = properties.iter().map(|(s, scope)| address(*s, *scope)).collect();
        // SAFETY: the listener is a plain function without context.
        addresses.retain(|a| unsafe {
            AudioObjectAddPropertyListener(object, NonNull::from(a), Some(on_change), std::ptr::null_mut())
                == 0
        });
        Self { object, addresses }
    }

    pub fn object(&self) -> u32 {
        self.object
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        for address in &self.addresses {
            // SAFETY: as above. Fails harmlessly if the device is gone.
            unsafe {
                AudioObjectRemovePropertyListener(
                    self.object,
                    NonNull::from(address),
                    Some(on_change),
                    std::ptr::null_mut(),
                )
            };
        }
    }
}
