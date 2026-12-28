//! The audio output of an Apple TV. The output rodio plays through has no
//! tvOS, so here the system's remote I/O unit asks for samples itself, from
//! the same mixer rodio plays through elsewhere.

use rodio::{
    dynamic_mixer::{mixer, DynamicMixer, DynamicMixerController},
    Sink,
};
use std::{ffi::c_void, ptr, sync::Arc};

const CHANNELS: u16 = 2;
const RATE: u32 = 48_000;

const fn code(name: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*name)
}

#[repr(C)]
struct ComponentDescription {
    kind: u32,
    sub_kind: u32,
    manufacturer: u32,
    flags: u32,
    flags_mask: u32,
}

#[repr(C)]
struct StreamDescription {
    sample_rate: f64,
    format: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels: u32,
    bits_per_channel: u32,
    reserved: u32,
}

#[repr(C)]
struct Buffer {
    channels: u32,
    bytes: u32,
    data: *mut c_void,
}

#[repr(C)]
struct BufferList {
    count: u32,
    buffers: [Buffer; 1],
}

type Render = unsafe extern "C" fn(*mut c_void, *mut u32, *const c_void, u32, u32, *mut BufferList) -> i32;

#[repr(C)]
struct RenderCallback {
    render: Render,
    context: *mut c_void,
}

const OUTPUT: u32 = code(b"auou");
const REMOTE_IO: u32 = code(b"rioc");
const APPLE: u32 = code(b"appl");
const LINEAR_PCM: u32 = code(b"lpcm");
/// Floats, packed.
const FLOAT_PACKED: u32 = 1 | 8;
const STREAM_FORMAT: u32 = 8;
const SET_RENDER_CALLBACK: u32 = 23;
const INPUT_SCOPE: u32 = 1;

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioComponentFindNext(after: *mut c_void, description: *const ComponentDescription) -> *mut c_void;
    fn AudioComponentInstanceNew(component: *mut c_void, instance: *mut *mut c_void) -> i32;
    fn AudioComponentInstanceDispose(instance: *mut c_void) -> i32;
    fn AudioUnitSetProperty(unit: *mut c_void, property: u32, scope: u32, element: u32, data: *const c_void, size: u32) -> i32;
    fn AudioUnitInitialize(unit: *mut c_void) -> i32;
    fn AudioUnitUninitialize(unit: *mut c_void) -> i32;
    fn AudioOutputUnitStart(unit: *mut c_void) -> i32;
    fn AudioOutputUnitStop(unit: *mut c_void) -> i32;
}

/// The system asks for the next samples; silence once the mixer has none.
unsafe extern "C" fn render(context: *mut c_void, _: *mut u32, _: *const c_void, _: u32, frames: u32, list: *mut BufferList) -> i32 {
    // SAFETY: `context` points to a heap-allocated `DynamicMixer<f32>` that
    // stays valid until `Output::drop` stops and disposes the unit, and the
    // unit invokes this callback from one render thread at a time.
    unsafe {
        if context.is_null() || list.is_null() || (*list).count == 0 {
            return 0;
        }
        let mixer = &mut *context.cast::<DynamicMixer<f32>>();
        let buffer = &(*list).buffers[0];
        if buffer.data.is_null() {
            return 0;
        }
        let count = (frames as usize)
            .saturating_mul(usize::from(CHANNELS))
            .min(buffer.bytes as usize / size_of::<f32>());
        let samples = std::slice::from_raw_parts_mut(buffer.data.cast::<f32>(), count);
        for sample in samples {
            *sample = mixer.next().unwrap_or(0.0);
        }
    }
    0
}

/// The running output. Owned by the audio thread for its lifetime.
pub struct Output {
    controller: Arc<DynamicMixerController<f32>>,
    unit: *mut c_void,
    context: *mut DynamicMixer<f32>,
}

impl Output {
    pub fn open() -> Result<Output, String> {
        let (controller, source) = mixer::<f32>(CHANNELS, RATE);
        let context = Box::into_raw(Box::new(source));
        let description = ComponentDescription { kind: OUTPUT, sub_kind: REMOTE_IO, manufacturer: APPLE, flags: 0, flags_mask: 0 };
        let bytes = u32::from(CHANNELS) * 4;
        let format = StreamDescription {
            sample_rate: f64::from(RATE),
            format: LINEAR_PCM,
            format_flags: FLOAT_PACKED,
            bytes_per_packet: bytes,
            frames_per_packet: 1,
            bytes_per_frame: bytes,
            channels: u32::from(CHANNELS),
            bits_per_channel: 32,
            reserved: 0,
        };
        let callback = RenderCallback { render, context: context.cast::<c_void>() };
        // SAFETY: each call follows its C ABI contract; on any setup error we
        // uninitialize/dispose the created unit (if any) and reclaim `context`.
        unsafe {
            let component = AudioComponentFindNext(ptr::null_mut(), &description);
            if component.is_null() {
                drop(Box::from_raw(context));
                return Err("没有音频输出组件".into());
            }
            let mut unit = ptr::null_mut();
            if let Err(err) = check(AudioComponentInstanceNew(component, &mut unit)) {
                drop(Box::from_raw(context));
                return Err(err);
            }
            let size = |bytes: usize| bytes as u32;
            let setup = check(AudioUnitSetProperty(unit, STREAM_FORMAT, INPUT_SCOPE, 0, ptr::from_ref(&format).cast(), size(size_of::<StreamDescription>())))
                .and_then(|()| check(AudioUnitSetProperty(unit, SET_RENDER_CALLBACK, INPUT_SCOPE, 0, ptr::from_ref(&callback).cast(), size(size_of::<RenderCallback>()))))
                .and_then(|()| check(AudioUnitInitialize(unit)));
            if let Err(err) = setup {
                let _ = AudioComponentInstanceDispose(unit);
                drop(Box::from_raw(context));
                return Err(err);
            }
            if let Err(err) = check(AudioOutputUnitStart(unit)) {
                let _ = AudioUnitUninitialize(unit);
                let _ = AudioComponentInstanceDispose(unit);
                drop(Box::from_raw(context));
                return Err(err);
            }
            Ok(Output { controller, unit, context })
        }
    }

    /// Attaches a decoded track of `(channels, rate)` to this output after
    /// `configure` populates the sink, so the mixer never sees an empty queue.
    pub(crate) fn attach_track(
        &mut self,
        channels: u16,
        rate: u32,
        configure: impl FnOnce(&Sink, bool),
    ) -> Result<Sink, String> {
        let (sink, queue) = Sink::new_idle();
        configure(&sink, false);
        self.controller
            .add(crate::audio::TrackQueue::new(queue, channels, rate));
        Ok(sink)
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        // SAFETY: stop and dispose the unit before freeing `self.context` so
        // no render callback can access freed memory.
        unsafe {
            let _ = AudioOutputUnitStop(self.unit);
            let _ = AudioUnitUninitialize(self.unit);
            let _ = AudioComponentInstanceDispose(self.unit);
            drop(Box::from_raw(self.context));
        }
    }
}

fn check(status: i32) -> Result<(), String> {
    if status == 0 { Ok(()) } else { Err(format!("音频输出出错（{status}）")) }
}
