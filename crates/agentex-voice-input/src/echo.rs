//! The microphone without what this Mac is playing: Apple's voice processing,
//! as calls use it. Through speakers, the plain microphone hears the app's own
//! voice and takes it for the user's.

use crate::audio::{Microphone, Sink, SystemMicrophone};
use crate::{Error, SAMPLE_RATE};
use coreaudio::audio_unit::audio_format::LinearPcmFlags;
use coreaudio::audio_unit::render_callback::{Args, data::NonInterleaved};
use coreaudio::audio_unit::{AudioUnit, Element, IOType, SampleFormat, Scope, StreamFormat};
use objc2_audio_toolbox::{
    AURenderCallbackStruct, AudioUnitRender, AudioUnitRenderActionFlags,
    kAudioOutputUnitProperty_SetInputCallback,
};
use objc2_core_audio_types::{AudioBuffer, AudioBufferList, AudioTimeStamp};
use std::any::Any;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::Duration;

/// The system's default input device, minus everything its default output
/// plays, whichever part of the app or of the system plays it. Someone
/// speaking over it still comes through.
pub struct EchoCancellingMicrophone;

/// `kAUVoiceIOProperty_OtherAudioDuckingConfiguration`, since macOS 14.
const DUCKING: u32 = 2108;

/// `AUVoiceIOOtherAudioDuckingConfiguration`.
#[repr(C)]
struct Ducking {
    advanced: u8,
    level: u32,
}

/// `kAUVoiceIOOtherAudioDuckingLevelMin`.
const DUCK_LEAST: u32 = 10;

/// `kAUVoiceIOProperty_VoiceProcessingEnableAGC`.
const GAIN_CONTROL: u32 = 2101;

/// The unit doesn't tell when its device goes away: it just goes quiet, while
/// silence itself keeps arriving as samples.
const GONE: Duration = Duration::from_secs(3);

impl Microphone for EchoCancellingMicrophone {
    fn authorize(&self, reply: Box<dyn FnOnce(Result<(), Error>) + Send>) {
        SystemMicrophone.authorize(reply);
    }

    fn open(&self, sink: Sink) -> Result<Box<dyn Any + Send>, Error> {
        let unit = open(sink).map_err(|e| Error::Microphone(e.to_string()))?;
        Ok(Box::new(unit))
    }
}

fn open(sink: Sink) -> Result<Capture, coreaudio::Error> {
    let mut unit = AudioUnit::new_uninitialized(IOType::VoiceProcessingIO)?;
    // By default everything else that plays gets quieter while the microphone
    // is open, the app's own voice included. Older systems don't have it.
    let least = Ducking {
        advanced: 0,
        level: DUCK_LEAST,
    };
    let _ = unit.set_property(DUCKING, Scope::Global, Element::Output, Some(&least));
    // The automatic gain lifts whatever is left between sentences: the room, a
    // distant voice, the last of the echo.
    let _ = unit.set_property(GAIN_CONTROL, Scope::Global, Element::Output, Some(&0u32));
    let format = StreamFormat {
        sample_rate: f64::from(SAMPLE_RATE),
        sample_format: SampleFormat::F32,
        flags: LinearPcmFlags::IS_FLOAT
            | LinearPcmFlags::IS_PACKED
            | LinearPcmFlags::IS_NON_INTERLEAVED,
        channels: 1,
    };
    // What it captures, and what it would play: nothing.
    unit.set_stream_format(format, Scope::Output, Element::Input)?;
    unit.set_stream_format(format, Scope::Input, Element::Output)?;
    unit.set_render_callback(|mut args: Args<NonInterleaved<f32>>| {
        for channel in args.data.channels_mut() {
            channel.fill(0.0);
        }
        Ok(())
    })?;
    let calls = Arc::new(AtomicU64::new(0));
    let mut ear = Box::new(Ear {
        unit: *unit.as_ref(),
        sink: sink.clone(),
        calls: calls.clone(),
        samples: Vec::with_capacity(SAMPLE_RATE as usize),
    });
    let callback = AURenderCallbackStruct {
        inputProc: Some(hear),
        inputProcRefCon: (&raw mut *ear).cast(),
    };
    unit.set_property(
        kAudioOutputUnitProperty_SetInputCallback,
        Scope::Global,
        Element::Output,
        Some(&callback),
    )?;
    unit.initialize()?;
    unit.start()?;
    Ok(Capture {
        unit,
        _ear: ear,
        _watch: watch(sink, calls),
    })
}

/// Reports the microphone lost once it stops calling. Ends when the sender it
/// returns is dropped.
fn watch(sink: Sink, calls: Arc<AtomicU64>) -> Sender<()> {
    let (open, closed) = channel();
    std::thread::spawn(move || {
        let mut before = u64::MAX;
        while closed.recv_timeout(GONE) == Err(RecvTimeoutError::Timeout) {
            let now = calls.load(Ordering::Relaxed);
            if now == before {
                sink.lost("it stopped sending sound".into());
                break;
            }
            before = now;
        }
    });
    open
}

/// The open microphone. The fields are dropped in order: once the unit is
/// stopped and gone, nothing calls the ear any more.
struct Capture {
    #[expect(dead_code, reason = "dropping it is what stops it")]
    unit: AudioUnit,
    _ear: Box<Ear>,
    _watch: Sender<()>,
}

/// What the audio thread works with.
struct Ear {
    unit: objc2_audio_toolbox::AudioUnit,
    sink: Sink,
    samples: Vec<f32>,
    /// How many times it was called.
    calls: Arc<AtomicU64>,
}

// SAFETY: the unit is only a handle, which Core Audio lets any thread use, and
// the rest is touched by the audio thread alone until the unit is gone.
unsafe impl Send for Ear {}

/// Takes what was captured. Not coreaudio-rs's own callback: that one asks the
/// unit for its format whenever the number of samples changes, which waits for
/// a lock that stopping the unit holds while it waits for this thread. The
/// microphone then never closed, and no other opened.
unsafe extern "C-unwind" fn hear(
    ear: NonNull<c_void>,
    flags: NonNull<AudioUnitRenderActionFlags>,
    time: NonNull<AudioTimeStamp>,
    bus: u32,
    frames: u32,
    _: *mut AudioBufferList,
) -> i32 {
    // SAFETY: `open` gives a pointer to an `Ear` that outlives the unit, and
    // the unit calls this from one thread at a time.
    let ear = unsafe { ear.cast::<Ear>().as_mut() };
    ear.calls.fetch_add(1, Ordering::Relaxed);
    ear.samples.resize(frames as usize, 0.0);
    let mut buffers = AudioBufferList {
        mNumberBuffers: 1,
        mBuffers: [AudioBuffer {
            mNumberChannels: 1,
            mDataByteSize: frames * size_of::<f32>() as u32,
            mData: ear.samples.as_mut_ptr().cast(),
        }],
    };
    // SAFETY: the buffer holds the samples asked for, in the format set above.
    let status = unsafe {
        AudioUnitRender(
            ear.unit,
            flags.as_ptr(),
            time,
            bus,
            frames,
            NonNull::from(&mut buffers),
        )
    };
    if status == 0 {
        ear.sink.push(ear.samples.clone(), SAMPLE_RATE);
    }
    status
}
