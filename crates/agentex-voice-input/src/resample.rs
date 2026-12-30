//! Streaming conversion of microphone audio to 16 kHz.

use crate::SAMPLE_RATE;
use std::f64::consts::PI;

/// Zero crossings of the filter on each side: enough to keep what folds back
/// above 8 kHz inaudible to the model.
const CROSSINGS: f64 = 16.0;

/// A windowed-sinc resampler that keeps its state between chunks, so the
/// result does not depend on how the audio was split.
pub(crate) struct Resampler {
    /// Input samples per output sample.
    step: f64,
    cutoff: f64,
    /// Half the filter's length, in input samples.
    half: usize,
    input: Vec<f32>,
    /// Where the next output sample falls in `input`.
    at: f64,
}

impl Resampler {
    pub(crate) fn new(rate: u32) -> Self {
        let step = f64::from(rate) / f64::from(SAMPLE_RATE);
        // Below the lower of both Nyquist limits, with room for the roll-off.
        let cutoff = (1.0 / step).min(1.0) * 0.94;
        let half = (CROSSINGS / cutoff).ceil() as usize;
        Self {
            step,
            cutoff,
            half,
            // Silence before the first sample, for the filter to reach back to.
            input: vec![0.0; half],
            at: half as f64,
        }
    }

    pub(crate) fn push(&mut self, samples: &[f32], out: &mut Vec<f32>) {
        if self.step == 1.0 {
            out.extend_from_slice(samples);
            return;
        }
        self.input.extend_from_slice(samples);
        while self.at as usize + self.half < self.input.len() {
            let first = self.at as usize + 1 - self.half;
            let mut sum = 0.0;
            for (i, sample) in self.input[first..first + 2 * self.half].iter().enumerate() {
                sum += f64::from(*sample) * self.weight((first + i) as f64 - self.at);
            }
            out.push(sum as f32);
            self.at += self.step;
        }
        let used = (self.at as usize + 1).saturating_sub(self.half);
        let used = used.min(self.input.len());
        self.input.drain(..used);
        self.at -= used as f64;
    }

    fn weight(&self, distance: f64) -> f64 {
        let x = distance * self.cutoff;
        let sinc = if x.abs() < 1e-9 {
            1.0
        } else {
            (PI * x).sin() / (PI * x)
        };
        // Hann window.
        let window = 0.5 + 0.5 * (PI * distance / self.half as f64).cos();
        self.cutoff * sinc * window
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(hz: f64, rate: u32, seconds: f64) -> Vec<f32> {
        (0..(f64::from(rate) * seconds) as usize)
            .map(|i| (2.0 * PI * hz * i as f64 / f64::from(rate)).sin() as f32)
            .collect()
    }

    fn convert(samples: &[f32], rate: u32, chunk: usize) -> Vec<f32> {
        let mut r = Resampler::new(rate);
        let mut out = Vec::new();
        for c in samples.chunks(chunk) {
            r.push(c, &mut out);
        }
        out
    }

    fn rms(s: &[f32]) -> f32 {
        (s.iter().map(|x| x * x).sum::<f32>() / s.len() as f32).sqrt()
    }

    #[test]
    fn keeps_speech_and_drops_what_would_fold_back() {
        for rate in [24_000, 44_100, 48_000] {
            let kept = convert(&tone(1_000.0, rate, 1.0), rate, 512);
            assert!((kept.len() as i64 - 16_000).abs() < 40, "{}", kept.len());
            let expected = tone(1_000.0, SAMPLE_RATE, 1.0);
            let error = kept[200..15_000]
                .iter()
                .zip(&expected[200..])
                .map(|(a, b)| (a - b).abs())
                .fold(0.0, f32::max);
            assert!(error < 0.01, "{rate}: {error}");

            let folded = convert(&tone(10_000.0, rate, 1.0), rate, 512);
            assert!(rms(&folded[200..15_000]) < 0.01, "{rate}");
        }
        // Telephone-quality headsets are below 16 kHz.
        let up = convert(&tone(1_000.0, 8_000, 1.0), 8_000, 160);
        assert!((rms(&up[200..15_000]) - 0.707).abs() < 0.02);
    }

    #[test]
    fn does_not_depend_on_how_audio_is_split() {
        let samples = tone(440.0, 44_100, 0.5);
        let whole = convert(&samples, 44_100, samples.len());
        for chunk in [1, 441] {
            let split = convert(&samples, 44_100, chunk);
            assert_eq!(whole.len(), split.len());
            for (a, b) in whole.iter().zip(&split) {
                assert!((a - b).abs() < 1e-5, "{chunk}: {a} {b}");
            }
        }
        let same = tone(440.0, 16_000, 0.1);
        assert_eq!(convert(&same, 16_000, 100), same);
    }
}
