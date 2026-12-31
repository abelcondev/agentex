//! A bounded microphone check. No recognition model, session or chat.
use crate::{
    Error, Microphone, Sink,
    resample::Resampler,
    segment::{FRAME, decibels},
    session::Msg,
};
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use std::{
    sync::mpsc::{Sender, channel},
    time::{Duration, Instant},
};

pub struct Meter {
    stop: Sender<Msg>,
    pub readings: UnboundedReceiver<Reading>,
}

impl Drop for Meter {
    fn drop(&mut self) {
        let _ = self.stop.send(Msg::Cancel);
    }
}

#[derive(Clone, Copy)]
pub struct Reading {
    pub db: f32,
    pub ambient: Ambient,
}

#[derive(Clone, Copy)]
pub enum Ambient {
    Sampling,
    Unreliable,
    Suggest(i32),
}

impl Meter {
    /// Call only on explicit request. Dropping the meter stops capture,
    /// including when authorization is still pending.
    pub fn start(mic: impl Microphone) -> Result<Self, Error> {
        let (stop, rx) = channel();
        let tx = stop.clone();
        let (out, readings) = unbounded();
        std::thread::Builder::new()
            .name("voice-meter".into())
            .spawn(move || {
                let reply = tx.clone();
                mic.authorize(Box::new(move |result| {
                    let _ = reply.send(Msg::Allowed(result));
                }));
                if !matches!(
                    rx.recv_timeout(Duration::from_secs(30)),
                    Ok(Msg::Allowed(Ok(())))
                ) || out.is_closed()
                {
                    return;
                }
                let Ok(_capture) = mic.open(Sink { tx, capture: 1 }) else {
                    return;
                };
                measure(rx, out);
            })
            .map_err(|e| Error::Microphone(e.to_string()))?;
        Ok(Self { stop, readings })
    }
}

fn measure(rx: std::sync::mpsc::Receiver<Msg>, out: UnboundedSender<Reading>) {
    let mut detector = earshot::Detector::default_boxed();
    let mut pending = Vec::new();
    let mut source = None;
    let mut levels = Vec::new();
    let mut speech = false;
    let mut ambient = Ambient::Sampling;
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut count = 0;
    while Instant::now() < deadline {
        let Ok(Msg::Audio { samples, rate, .. }) = rx.recv_timeout(Duration::from_secs(2)) else {
            break;
        };
        let (initial, resampler) = source.get_or_insert_with(|| (rate, Resampler::new(rate)));
        if *initial != rate {
            break;
        }
        resampler.push(&samples, &mut pending);
        let whole = pending.len() / FRAME * FRAME;
        for frame in pending[..whole].as_chunks::<FRAME>().0 {
            count += 1;
            let db = decibels(frame);
            // Skip the first 320 ms while the echo canceller starts.
            if (21..=170).contains(&count) {
                speech |= detector.predict(&frame[..]).as_f32() >= 0.35;
                levels.push(db);
                if count == 170 {
                    ambient = recommend(&mut levels, speech);
                }
            }
            if count % 5 == 0 && out.unbounded_send(Reading { db, ambient }).is_err() {
                return;
            }
        }
        pending.drain(..whole);
    }
}

// Use the room's upper decile plus 12 dB of headroom. Never make the mic
// more sensitive automatically. Reject silence, loud or changing rooms.
fn recommend(levels: &mut [f32], speech: bool) -> Ambient {
    levels.sort_by(f32::total_cmp);
    let high = levels[levels.len() * 9 / 10];
    if speech || levels[0] <= -95. || high > -42. || levels[levels.len() - 1] - levels[0] > 12. {
        Ambient::Unreliable
    } else {
        Ambient::Suggest((high.ceil() as i32 + 12).max(-45))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_stable_room_noise_suggests_a_change() {
        assert!(matches!(
            recommend(&mut [-51.; 150], false),
            Ambient::Suggest(-39)
        ));
        assert!(matches!(
            recommend(&mut [-65.; 150], false),
            Ambient::Suggest(-45)
        ));
        for level in [-100., -30.] {
            assert!(matches!(
                recommend(&mut [level; 150], false),
                Ambient::Unreliable
            ));
        }
        assert!(matches!(
            recommend(&mut [-51.; 150], true),
            Ambient::Unreliable
        ));
        let mut spike = [-60.; 150];
        spike[10] = -35.;
        assert!(matches!(recommend(&mut spike, false), Ambient::Unreliable));
    }
}
