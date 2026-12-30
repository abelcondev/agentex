//! The microphone: permission and capture.

use crate::Error;
use crate::session::Msg;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, FromSample, Sample, SampleFormat, SizedSample};
use std::any::Any;
use std::sync::mpsc::Sender;

/// Where captured audio comes from. [`SystemMicrophone`] is the real one;
/// anything else (a recording, an echo-cancelled source) can stand in for it.
pub trait Microphone: Send + Sync + 'static {
    /// Finds out whether capture is allowed, asking the user if they were never
    /// asked. Must not block: `reply` may be called later, from any thread.
    fn authorize(&self, reply: Box<dyn FnOnce(Result<(), Error>) + Send>);

    /// Starts capturing into `sink`. Dropping the returned value must stop the
    /// capture and release the device. Called off the UI thread.
    fn open(&self, sink: Sink) -> Result<Box<dyn Any + Send>, Error>;
}

/// Receives the audio of one capture. Audio from a capture that was already
/// closed is ignored.
#[derive(Clone)]
pub struct Sink {
    pub(crate) tx: Sender<Msg>,
    pub(crate) capture: u64,
}

impl Sink {
    /// Mono samples in [-1, 1], at `rate` Hz.
    pub fn push(&self, samples: Vec<f32>, rate: u32) {
        let _ = self.tx.send(Msg::Audio {
            capture: self.capture,
            samples,
            rate,
        });
    }

    /// The device stopped working: the session ends with [`Error::Microphone`].
    pub fn lost(&self, reason: String) {
        let _ = self.tx.send(Msg::Lost {
            capture: self.capture,
            reason,
        });
    }
}

/// The system's default input device.
pub struct SystemMicrophone;

impl Microphone for SystemMicrophone {
    #[cfg(target_os = "macos")]
    fn authorize(&self, reply: Box<dyn FnOnce(Result<(), Error>) + Send>) {
        use block2::RcBlock;
        use objc2::runtime::Bool;
        use objc2_av_foundation::{AVAuthorizationStatus, AVCaptureDevice, AVMediaTypeAudio};
        use std::sync::Mutex;

        // SAFETY: an immutable string constant of AVFoundation.
        let Some(audio) = (unsafe { AVMediaTypeAudio }) else {
            return reply(Err(Error::Microphone("AVFoundation is missing".into())));
        };
        // SAFETY: a class method with a valid media type.
        let status = unsafe { AVCaptureDevice::authorizationStatusForMediaType(audio) };
        match status {
            AVAuthorizationStatus::Authorized => reply(Ok(())),
            AVAuthorizationStatus::NotDetermined => {
                let reply = Mutex::new(Some(reply));
                let answered = RcBlock::new(move |granted: Bool| {
                    if let Some(reply) = reply.lock().unwrap().take() {
                        reply(if granted.as_bool() {
                            Ok(())
                        } else {
                            Err(Error::PermissionDenied)
                        });
                    }
                });
                // SAFETY: the block is `Send` in all it captures and the system
                // copies it, so it may run later on any thread.
                unsafe {
                    AVCaptureDevice::requestAccessForMediaType_completionHandler(audio, &answered)
                };
            }
            _ => reply(Err(Error::PermissionDenied)),
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn authorize(&self, reply: Box<dyn FnOnce(Result<(), Error>) + Send>) {
        reply(Ok(()))
    }

    fn open(&self, sink: Sink) -> Result<Box<dyn Any + Send>, Error> {
        let device = cpal::default_host()
            .default_input_device()
            .ok_or_else(|| Error::Microphone("no input device".into()))?;
        let config = device.default_input_config().map_err(device_error)?;
        let stream = match config.sample_format() {
            SampleFormat::F32 => stream::<f32>(&device, config.into(), sink),
            SampleFormat::I16 => stream::<i16>(&device, config.into(), sink),
            SampleFormat::I32 => stream::<i32>(&device, config.into(), sink),
            other => {
                return Err(Error::Microphone(format!(
                    "unsupported sample format {other}"
                )));
            }
        }?;
        stream.play().map_err(device_error)?;
        Ok(Box::new(stream))
    }
}

fn stream<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    sink: Sink,
) -> Result<cpal::Stream, Error>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = usize::from(config.channels.max(1));
    let rate = config.sample_rate;
    let errors = sink.clone();
    let mut downmix = Downmix::new(channels);
    device
        .build_input_stream(
            config,
            move |data: &[T], _: &_| sink.push(downmix.mono(data), rate),
            move |e| match e.kind() {
                // The stream goes on: another default device, a lost buffer.
                ErrorKind::DeviceChanged | ErrorKind::Xrun | ErrorKind::RealtimeDenied => {}
                _ => errors.lost(e.to_string()),
            },
            None,
        )
        .map_err(device_error)
}

/// Picks the channel with the voice. Averaging them would leave a microphone
/// on one input of a many-channel interface too quiet to be heard.
struct Downmix {
    channel: usize,
    /// The recent power of each channel.
    power: Vec<f32>,
}

impl Downmix {
    fn new(channels: usize) -> Self {
        Self {
            channel: 0,
            power: vec![0.0; channels],
        }
    }

    fn mono<T: Sample>(&mut self, data: &[T]) -> Vec<f32>
    where
        f32: FromSample<T>,
    {
        let channels = self.power.len();
        for (channel, power) in self.power.iter_mut().enumerate() {
            let samples = data.iter().skip(channel).step_by(channels);
            let sum: f32 = samples.map(|s| f32::from_sample(*s).powi(2)).sum();
            *power = *power * 0.9 + sum * 0.1;
        }
        let powers = self.power.iter().enumerate();
        if let Some((loudest, power)) = powers.max_by(|a, b| a.1.total_cmp(b.1))
            // Clearly louder, to not jump between two that are alike.
            && *power > self.power[self.channel] * 4.0
        {
            self.channel = loudest;
        }
        let samples = data.iter().skip(self.channel).step_by(channels);
        samples.map(|s| f32::from_sample(*s)).collect()
    }
}

fn device_error(e: cpal::Error) -> Error {
    match e.kind() {
        ErrorKind::PermissionDenied => Error::PermissionDenied,
        _ => Error::Microphone(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_voice_keeps_its_volume_whatever_input_it_is_on() {
        let mut downmix = Downmix::new(18);
        let mut data = vec![0.0f32; 18 * 480];
        for frame in data.chunks_mut(18) {
            frame[3] = 0.5;
            // Hum on another input.
            frame[0] = 0.01;
        }
        assert_eq!(downmix.mono(&data), [0.5; 480]);

        // Two alike: stays on one.
        let mut downmix = Downmix::new(2);
        let data: Vec<f32> = (0..960).map(|i| [0.4, 0.5][i % 2]).collect();
        assert_eq!(downmix.mono(&data), [0.4; 480]);
        assert_eq!(Downmix::new(1).mono(&[0.1f32, 0.2]), [0.1, 0.2]);
    }
}
