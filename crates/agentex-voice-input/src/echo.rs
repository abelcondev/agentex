//! The microphone without what this Mac is playing: Apple's voice processing,
//! as calls use it. Through speakers, the plain microphone hears the app's own
//! voice and takes it for the user's.

use crate::audio::{Microphone, Sink, SystemMicrophone};
use crate::{Error, SAMPLE_RATE};
use coreaudio::audio_unit::audio_format::LinearPcmFlags;
use coreaudio::audio_unit::render_callback::{Args, data::NonInterleaved};
use coreaudio::audio_unit::{AudioUnit, Element, IOType, SampleFormat, Scope, StreamFormat};
use std::any::Any;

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

impl Microphone for EchoCancellingMicrophone {
    fn authorize(&self, reply: Box<dyn FnOnce(Result<(), Error>) + Send>) {
        SystemMicrophone.authorize(reply);
    }

    fn open(&self, sink: Sink) -> Result<Box<dyn Any + Send>, Error> {
        let unit = open(sink).map_err(|e| Error::Microphone(e.to_string()))?;
        Ok(Box::new(unit))
    }
}

fn open(sink: Sink) -> Result<AudioUnit, coreaudio::Error> {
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
    unit.set_input_callback(move |args: Args<NonInterleaved<f32>>| {
        if let Some(samples) = args.data.channels().next() {
            sink.push(samples.to_vec(), SAMPLE_RATE);
        }
        Ok(())
    })?;
    unit.initialize()?;
    unit.start()?;
    Ok(unit)
}
