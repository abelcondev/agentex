//! Where speech starts and ends.

use crate::SAMPLE_RATE;
use std::collections::VecDeque;
use std::time::Duration;

/// Samples per detector frame: 16 ms.
pub(crate) const FRAME: usize = 256;

/// Speech starts when this many of the last eight frames have voice, so a key
/// press or a click does not start it.
pub(crate) const ONSET: u32 = 5;

/// Once speaking, this much quieter still counts: words trail off.
const SOFTER: f32 = 8.0;

/// Audio kept from before the start, so the first consonant is not lost.
const BEFORE: usize = SAMPLE_RATE as usize * 320 / 1000;

#[derive(Debug, PartialEq)]
pub(crate) enum Step {
    /// Nobody is speaking.
    Quiet,
    /// Speech started: the audio from just before it up to this frame.
    Started(Vec<f32>),
    /// Speech goes on; not `voiced` in a short pause.
    Speech { voiced: bool },
    /// It was quiet for long enough: this frame closes the speech.
    Ended,
}

pub(crate) enum Detector {
    Voice(Box<earshot::Detector>),
    /// Anything loud is voice.
    #[cfg(test)]
    Loudness,
}

impl Detector {
    pub(crate) fn voice() -> Self {
        Detector::Voice(earshot::Detector::default_boxed())
    }

    /// How likely `frame` has voice, from 0 to 1.
    fn score(&mut self, frame: &[f32]) -> f32 {
        match self {
            Detector::Voice(d) => d.predict(frame).as_f32(),
            #[cfg(test)]
            Detector::Loudness => f32::from(frame.iter().any(|s| s.abs() > 0.1)),
        }
    }

    fn reset(&mut self) {
        match self {
            Detector::Voice(d) => d.reset(),
            #[cfg(test)]
            Detector::Loudness => {}
        }
    }
}

pub(crate) struct Segmenter {
    detector: Detector,
    /// Below this, in dBFS, it is nobody's voice: the detector only tells
    /// what it sounds like, however faint.
    least: f32,
    /// How much louder than that it has to be for now.
    raised: f32,
    before: VecDeque<f32>,
    /// The last eight frames, one bit each: whether they had voice.
    recent: u8,
    speaking: bool,
    pub(crate) conversation: bool,
    // Detector hits in the onset window, including those below the limit.
    recent_voice: u8,
    // Comparing the upper median to the threshold needs only the difference
    // between counts on either side, even across a long turn's part cuts.
    balance: i64,
    strong: usize,
    /// Replace this frame with silence in the recognition buffer.
    pub(crate) suppress: bool,
    quiet: usize,
    /// Quiet frames that end the speech.
    end: usize,
}

impl Segmenter {
    pub(crate) fn new(detector: Detector, end_silence: Duration, least: f32) -> Self {
        let samples = end_silence.as_millis() as usize * SAMPLE_RATE as usize / 1000;
        Self {
            detector,
            least,
            raised: 0.0,
            before: VecDeque::with_capacity(BEFORE + FRAME),
            recent: 0,
            speaking: false,
            conversation: false,
            recent_voice: 0,
            balance: 0,
            strong: 0,
            suppress: false,
            quiet: 0,
            end: (samples / FRAME).max(1),
        }
    }

    /// Takes the next [`FRAME`] samples.
    pub(crate) fn frame(&mut self, frame: &[f32]) -> Step {
        let score = self.detector.score(frame);
        let level = decibels(frame) - self.raised;
        self.suppress = false;
        if self.speaking {
            // After a clear answer and 160 ms of quiet, require a comparable
            // voice to resume. Keep the pause but exclude faint background
            // audio from recognition, including its trailing context.
            self.suppress = self.conversation
                && self.strong >= 8
                && self.quiet >= 10
                && level < self.least.max(-39.0);
            // Lower than what starts speech, to not lose soft endings.
            let voiced = !self.suppress && score >= 0.35 && level >= self.least - SOFTER;
            if voiced {
                self.balance += if level >= self.least { 1 } else { -1 };
                self.strong += usize::from(level >= -32.0);
            }
            self.quiet = if voiced { 0 } else { self.quiet + 1 };
            if self.quiet < self.end {
                return Step::Speech { voiced };
            }
            self.speaking = false;
            self.recent = 0;
            self.recent_voice = 0;
            return Step::Ended;
        }
        self.before.extend(frame);
        let extra = self.before.len().saturating_sub(BEFORE);
        self.before.drain(..extra);
        self.recent_voice = self.recent_voice << 1 | u8::from(score >= 0.5);
        self.recent = self.recent << 1 | u8::from(score >= 0.5 && level >= self.least);
        if self.recent.count_ones() < ONSET {
            return Step::Quiet;
        }
        self.balance = i64::from(2 * ONSET - self.recent_voice.count_ones());
        self.strong = 0;
        self.speaking = true;
        self.quiet = 0;
        Step::Started(self.before.drain(..).collect())
    }

    /// Count the configured silence too. At the deadline, allow only
    /// onset candidates already in the eight-frame window to qualify.
    pub(crate) fn can_resume(&self, extra: usize) -> bool {
        let limit = 5 * SAMPLE_RATE as usize / FRAME;
        let elapsed = self.end + extra;
        if elapsed < limit {
            return true;
        }
        let late = elapsed - limit;
        self.end < limit && late < 8 && self.recent >> late != 0
    }

    pub(crate) fn too_faint(&self) -> bool {
        self.conversation && self.balance < 0
    }

    /// Asks for a voice `louder` dB louder than usual, from now on.
    pub(crate) fn raise(&mut self, louder: f32) {
        self.raised = louder;
    }

    /// Starts over, forgetting speech that was going on: whether there was.
    pub(crate) fn reset(&mut self) -> bool {
        self.interrupted();
        std::mem::take(&mut self.speaking)
    }

    /// The audio that follows does not continue what came before (a pause).
    /// Speech that was going on still is, and its silence is counted anew.
    pub(crate) fn interrupted(&mut self) {
        self.recent_voice = 0;
        self.detector.reset();
        self.before.clear();
        self.recent = 0;
        self.quiet = 0;
    }
}

/// The power of `samples` in dBFS: 0 is as loud as it gets, -100 silence.
pub(crate) fn decibels(samples: &[f32]) -> f32 {
    let power = samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32;
    10.0 * power.max(1e-10).log10()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOUD: [f32; FRAME] = [0.5; FRAME];
    const SILENT: [f32; FRAME] = [0.0; FRAME];

    fn segmenter() -> Segmenter {
        // Ten frames.
        Segmenter::new(Detector::Loudness, Duration::from_millis(160), -45.0)
    }

    #[test]
    fn silence_and_clicks_are_not_speech() {
        let mut s = segmenter();
        for i in 0..500 {
            // Two loud frames (32 ms) now and then.
            let frame = if i % 20 < 2 { &LOUD } else { &SILENT };
            assert_eq!(s.frame(frame), Step::Quiet);
        }
    }

    #[test]
    fn speech_keeps_its_beginning_and_ends_after_the_silence() {
        let mut s = segmenter();
        for _ in 0..100 {
            s.frame(&SILENT);
        }
        for _ in 0..4 {
            assert_eq!(s.frame(&LOUD), Step::Quiet);
        }
        let Step::Started(audio) = s.frame(&LOUD) else {
            panic!("five loud frames start speech");
        };
        assert_eq!(audio.len(), BEFORE);
        assert_eq!(audio.iter().filter(|s| **s > 0.0).count(), 5 * FRAME);
        // A pause shorter than the limit does not end it.
        for _ in 0..9 {
            assert_eq!(s.frame(&SILENT), Step::Speech { voiced: false });
        }
        assert_eq!(s.frame(&LOUD), Step::Speech { voiced: true });
        for _ in 0..9 {
            assert_eq!(s.frame(&SILENT), Step::Speech { voiced: false });
        }
        assert_eq!(s.frame(&SILENT), Step::Ended);
        assert_eq!(s.frame(&SILENT), Step::Quiet);
    }

    #[test]
    fn an_interruption_restarts_the_silence() {
        let mut s = segmenter();
        for _ in 0..5 {
            s.frame(&LOUD);
        }
        for _ in 0..9 {
            s.frame(&SILENT);
        }
        s.interrupted();
        for _ in 0..9 {
            assert_eq!(s.frame(&SILENT), Step::Speech { voiced: false });
        }
        assert_eq!(s.frame(&SILENT), Step::Ended);
    }

    #[test]
    fn a_faint_voice_is_nobodys() {
        let level = |value: f32| [value; FRAME];
        // -6, -14 and 0 dBFS.
        let (loud, soft, louder) = (level(0.5), level(0.2), level(1.0));
        let mut s = Segmenter::new(Detector::Loudness, Duration::from_millis(160), -10.0);
        let starts = |s: &mut Segmenter, frame: &[f32]| {
            s.reset();
            (0..20).any(|_| matches!(s.frame(frame), Step::Started(_)))
        };
        assert!(!starts(&mut s, &soft));
        assert!(starts(&mut s, &loud));
        // Words trail off without ending the speech.
        assert_eq!(s.frame(&soft), Step::Speech { voiced: true });
        s.raise(8.0);
        assert!(!starts(&mut s, &loud));
        assert!(starts(&mut s, &louder));
        s.raise(0.0);
        assert!(starts(&mut s, &loud));
    }

    #[test]
    fn the_voice_detector_ignores_silence_and_noise() {
        let mut s = Segmenter::new(Detector::voice(), Duration::from_millis(500), -100.0);
        let mut seed = 7u32;
        for i in 0..1_000 {
            let mut frame = SILENT;
            if i >= 500 {
                for sample in &mut frame {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    *sample = ((seed >> 8) as f32 / 16_777_216.0 - 0.5) * 0.02;
                }
            }
            assert_eq!(s.frame(&frame), Step::Quiet, "frame {i}");
        }
    }
}
