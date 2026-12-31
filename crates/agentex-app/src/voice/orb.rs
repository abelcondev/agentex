//! The orb of a voice conversation: a 72 px disc with waves of ember that
//! move with whoever is talking. A view of its own, drawn some thirty times a
//! second while something moves and not at all otherwise.

use std::f32::consts::TAU;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::*;

use crate::AgentexApp;

/// Its diameter.
pub(crate) const SIZE: f32 = 72.;
/// Pixels per side: twice its size, for a Retina screen.
const PIXELS: u32 = 144;
const FRAME: Duration = Duration::from_millis(33);

/// What the orb says is going on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Look {
    /// The models are loading, or the microphone is opening.
    Starting,
    Listening,
    /// The agent works, with nothing to say yet.
    Working,
    Speaking,
    Paused,
    /// It stopped: the text under the orb says why.
    Failed,
}

impl Look {
    fn moves(self) -> bool {
        !matches!(self, Look::Paused | Look::Failed)
    }
}

pub(crate) struct Orb {
    app: WeakEntity<AgentexApp>,
    look: Look,
    /// Where the waves are, in seconds of movement.
    at: f32,
    /// How much they are turned, in radians: they swirl while it works.
    turn: f32,
    /// How loud it looks: follows the sound, quicker up than down.
    energy: f32,
    /// From 0, dimmed, to 1.
    glow: f32,
    image: Option<Arc<RenderImage>>,
    frames: Option<Task<()>>,
}

impl Orb {
    pub(crate) fn new(app: WeakEntity<AgentexApp>, cx: &mut Context<Self>) -> Self {
        // GPUI keeps an image's texture until told otherwise.
        cx.on_release(|this, cx| {
            if let Some(image) = this.image.take() {
                cx.drop_image(image, None);
            }
        })
        .detach();
        let mut this = Self {
            app,
            look: Look::Starting,
            at: 0.,
            turn: 0.,
            energy: 0.,
            glow: 0.,
            image: None,
            frames: None,
        };
        this.draw(cx);
        this
    }

    /// Animates `look`, or rests: hidden, it takes no time at all.
    pub(crate) fn show(&mut self, look: Look, visible: bool, cx: &mut Context<Self>) {
        self.look = look;
        if !visible {
            self.frames = None;
            return;
        }
        if self.frames.is_some() || self.settled() {
            return;
        }
        self.frames = Some(cx.spawn(async move |this, cx| {
            let mut last = Instant::now();
            loop {
                cx.background_executor().timer(FRAME).await;
                let went_on = this.update(cx, |this, cx| {
                    let now = Instant::now();
                    this.step(now.duration_since(last).as_secs_f32().min(0.1), cx);
                    last = now;
                    if this.settled() {
                        this.frames = None;
                    }
                    this.frames.is_some()
                });
                if !went_on.unwrap_or(false) {
                    break;
                }
            }
        }));
    }

    /// Nothing moves any more.
    fn settled(&self) -> bool {
        !self.look.moves() && self.glow < 0.01 && self.energy < 0.01
    }

    fn step(&mut self, dt: f32, cx: &mut Context<Self>) {
        let level = self
            .app
            .read_with(cx, |app, _| app.voice_level())
            .unwrap_or(0.);
        let target = if self.look.moves() { level } else { 0. };
        let speed = if target > self.energy { 14. } else { 5. };
        self.energy += (target - self.energy) * (dt * speed).min(1.);
        let glow = if self.look.moves() { 1. } else { 0. };
        self.glow += (glow - self.glow) * (dt * 6.).min(1.);
        self.at += dt * self.glow * (0.9 + 1.6 * self.energy);
        if self.look == Look::Working {
            self.turn = (self.turn + dt * 1.1) % TAU;
        } else {
            // Back upright by the shorter way.
            let left = if self.turn > TAU / 2. {
                TAU - self.turn
            } else {
                -self.turn
            };
            self.turn = (self.turn + left * (dt * 4.).min(1.)).rem_euclid(TAU);
        }
        self.draw(cx);
    }

    fn draw(&mut self, cx: &mut Context<Self>) {
        let pixels = shade(PIXELS, self.at, self.turn, self.energy, self.glow);
        let buffer = image::ImageBuffer::from_raw(PIXELS, PIXELS, pixels).expect("4 bytes a pixel");
        let image = Arc::new(RenderImage::new(vec![image::Frame::new(buffer)]));
        if let Some(old) = self.image.replace(image) {
            cx.drop_image(old, None);
        }
        cx.notify();
    }
}

impl Render for Orb {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size(px(SIZE))
            .children(self.image.clone().map(|image| img(image).size(px(SIZE))))
    }
}

/// One ribbon: where it rests, its two frequencies and speeds, how much it
/// swings, how thick it is, and its color.
struct Wave {
    rest: f32,
    waves: [(f32, f32, f32); 2],
    swing: f32,
    width: f32,
    color: [f32; 3],
}

/// From the deepest to the one in front.
const WAVES: [Wave; 4] = [
    Wave {
        rest: 0.34,
        waves: [(2.1, 0.7, 0.4), (3.7, -0.5, 2.1)],
        swing: 0.7,
        width: 0.30,
        color: [0.62, 0.13, 0.02],
    },
    Wave {
        rest: 0.14,
        waves: [(2.7, -0.9, 1.7), (4.4, 0.8, 0.3)],
        swing: 0.9,
        width: 0.19,
        color: [0.90, 0.27, 0.06],
    },
    Wave {
        rest: -0.06,
        waves: [(3.2, 1.3, 3.0), (5.3, -1.1, 1.1)],
        swing: 1.1,
        width: 0.12,
        color: [1.0, 0.48, 0.24],
    },
    Wave {
        rest: -0.02,
        waves: [(3.9, -1.7, 0.9), (6.1, 1.5, 2.6)],
        swing: 1.2,
        width: 0.055,
        color: [1.0, 0.76, 0.54],
    },
];

/// The orb as BGRA, `size` pixels a side: `at` moves the waves, `turn` turns
/// them, `energy` makes them swing and `glow` lights them, both from 0 to 1.
fn shade(size: u32, at: f32, turn: f32, energy: f32, glow: f32) -> Vec<u8> {
    /// Steps each wave's height is worked out at, across the disc.
    const STEPS: usize = 256;
    let swing = 0.10 + 0.42 * energy.clamp(0., 1.);
    let heights = WAVES.each_ref().map(|wave| {
        std::array::from_fn::<f32, { STEPS + 1 }, _>(|i| {
            let x = i as f32 / STEPS as f32 * 2. - 1.;
            let [a, b] = wave
                .waves
                .map(|(frequency, speed, phase)| (x * frequency + at * speed * 2. + phase).sin());
            // Tied at the rim, so that nothing is cut by it.
            wave.rest * (1. - 0.5 * x * x)
                + (0.62 * a + 0.38 * b) * swing * wave.swing * (1. - x * x)
        })
    });
    let (sin, cos) = turn.sin_cos();
    let half = size as f32 / 2.;
    // The disc leaves a little room for its halo.
    let radius = 0.9;
    let edge = 1.5 / half;
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for j in 0..size {
        for i in 0..size {
            let (px, py) = ((i as f32 + 0.5) / half - 1., (j as f32 + 0.5) / half - 1.);
            let r = (px * px + py * py).sqrt() / radius;
            if r > 1.111 {
                out.extend([0; 4]);
                continue;
            }
            let inside = ((1. - r) * radius / edge + 0.5).clamp(0., 1.);
            let (x, y) = (
                (px * cos + py * sin) / radius,
                (py * cos - px * sin) / radius,
            );
            // A dark ball lit from above.
            let lit = 0.5 - 0.5 * py;
            let mut color = [0.13 + 0.10 * lit, 0.045 + 0.03 * lit, 0.02 + 0.015 * lit];
            let step = ((x.clamp(-1., 1.) + 1.) / 2. * STEPS as f32) as usize;
            for (wave, heights) in WAVES.iter().zip(&heights) {
                let d = (y - heights[step]) / wave.width;
                // Sharp above, trailing off below, like light through water.
                let light = if d < 0. {
                    (-d * d * 3.).exp()
                } else {
                    (-d * 1.1).exp()
                };
                let light = light * (0.42 + 0.58 * glow) * (0.8 + 0.35 * energy);
                for (c, w) in color.iter_mut().zip(wave.color) {
                    *c += (w - *c) * light.min(1.) * 0.86;
                }
            }
            // The rim catches the light, more at the top.
            let rim = r.min(1.).powi(7) * (0.22 + 0.30 * lit) * (0.5 + 0.5 * glow);
            for (c, w) in color.iter_mut().zip([1.0, 0.55, 0.32]) {
                *c += (w - *c) * rim;
            }
            // Dimmed, it loses its color too.
            let gray = 0.30 * color[0] + 0.59 * color[1] + 0.11 * color[2];
            let fade = 0.55 * (1. - glow);
            let color = color.map(|c| (c + (gray - c) * fade) * (0.72 + 0.28 * glow));
            let halo = (1. - inside)
                * ((1.111 - r) / 0.111).clamp(0., 1.).powi(2)
                * glow
                * (0.16 + 0.34 * energy);
            let alpha = inside + halo;
            let mix = |c: f32, h: f32| (c * inside + h * halo) / alpha.max(1e-4);
            let [r, g, b] = [mix(color[0], 1.0), mix(color[1], 0.48), mix(color[2], 0.24)];
            out.extend([b, g, r, alpha].map(|c| (c.clamp(0., 1.) * 255.) as u8));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{PIXELS, shade};

    fn pixel(image: &[u8], x: u32, y: u32) -> [u8; 4] {
        let at = ((y * PIXELS + x) * 4) as usize;
        image[at..at + 4].try_into().unwrap()
    }

    #[test]
    fn it_is_an_ember_disc_with_clear_corners() {
        let image = shade(PIXELS, 1., 0., 0.5, 1.);
        assert_eq!(image.len(), (PIXELS * PIXELS * 4) as usize);
        assert_eq!(pixel(&image, 0, 0), [0; 4]);
        let [b, g, r, a] = pixel(&image, PIXELS / 2, PIXELS / 2 + 10);
        assert!(a == 255 && r > g && g > b, "{r} {g} {b} {a}");
    }

    #[test]
    fn sound_and_time_move_the_waves() {
        let difference = |a: &[u8], b: &[u8]| {
            let sum: u64 = a.iter().zip(b).map(|(a, b)| a.abs_diff(*b) as u64).sum();
            sum / a.len() as u64
        };
        let quiet = shade(PIXELS, 1., 0., 0., 1.);
        assert!(difference(&quiet, &shade(PIXELS, 1., 0., 1., 1.)) > 5);
        assert!(difference(&quiet, &shade(PIXELS, 2., 0., 0., 1.)) > 1);
        assert_eq!(difference(&quiet, &shade(PIXELS, 1., 0., 0., 1.)), 0);
    }
}
