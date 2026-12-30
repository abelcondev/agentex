//! The Mac's sound output.

use crate::speaker::Sound;
use crate::{Error, Result};
use std::sync::Arc;

/// Something that plays a [`Sound`] while it is started. Used from one thread.
pub trait Output {
    fn start(&mut self) -> Result<()>;
    fn stop(&mut self);
}

/// The system's default output. CoreAudio converts from the model's rate and
/// follows the user when they switch to other speakers or headphones.
#[cfg(target_os = "macos")]
pub struct DefaultOutput {
    sound: Arc<Sound>,
    unit: Option<coreaudio::audio_unit::AudioUnit>,
}

#[cfg(target_os = "macos")]
impl DefaultOutput {
    pub fn new(sound: Arc<Sound>) -> Self {
        Self { sound, unit: None }
    }

    fn open(&self) -> std::result::Result<coreaudio::audio_unit::AudioUnit, coreaudio::Error> {
        use coreaudio::audio_unit::audio_format::LinearPcmFlags;
        use coreaudio::audio_unit::render_callback::{Args, data::NonInterleaved};
        use coreaudio::audio_unit::{
            AudioUnit, Element, IOType, SampleFormat, Scope, StreamFormat,
        };

        let mut unit = AudioUnit::new_uninitialized(IOType::DefaultOutput)?;
        let format = StreamFormat {
            sample_rate: f64::from(crate::SAMPLE_RATE),
            sample_format: SampleFormat::F32,
            flags: LinearPcmFlags::IS_FLOAT
                | LinearPcmFlags::IS_PACKED
                | LinearPcmFlags::IS_NON_INTERLEAVED,
            // The same on both sides, rather than trusting how one channel
            // is spread.
            channels: 2,
        };
        unit.set_stream_format(format, Scope::Input, Element::Output)?;
        let sound = self.sound.clone();
        unit.set_render_callback(move |mut args: Args<NonInterleaved<f32>>| {
            let mut channels = args.data.channels_mut();
            if let Some(left) = channels.next() {
                sound.render(left);
                for other in channels {
                    other.copy_from_slice(left);
                }
            }
            Ok(())
        })?;
        unit.initialize()?;
        unit.start()?;
        Ok(unit)
    }
}

#[cfg(target_os = "macos")]
impl Output for DefaultOutput {
    fn start(&mut self) -> Result<()> {
        // A new one each time: the last may have died with its device.
        self.unit = None;
        self.unit = Some(self.open().map_err(|e| Error::Output(e.to_string()))?);
        Ok(())
    }

    fn stop(&mut self) {
        self.unit = None;
    }
}

/// Everything but playback works elsewhere, so the tests run there.
#[cfg(not(target_os = "macos"))]
pub struct DefaultOutput;

#[cfg(not(target_os = "macos"))]
impl DefaultOutput {
    pub fn new(_: Arc<Sound>) -> Self {
        Self
    }
}

#[cfg(not(target_os = "macos"))]
impl Output for DefaultOutput {
    fn start(&mut self) -> Result<()> {
        Err(Error::Output("speech only plays on macOS for now".into()))
    }

    fn stop(&mut self) {}
}

/// Puts the calling thread ahead of builds and other background work. Speech
/// is heard as it is made: on a busy Mac it would otherwise stutter.
pub fn hurry() {
    #[cfg(target_os = "macos")]
    // SAFETY: it only changes the scheduling of the calling thread. If it is
    // refused, the thread stays as it was.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0);
    }
}
