//! Pocket TTS on the CPU: text in, 24 kHz audio out, a frame at a time.
//!
//! Follows Kyutai's own Rust port (`rust/src/model.rs` of kyutai-labs/pocket-tts,
//! MIT), minus what a single built-in voice doesn't need. Generation and
//! decoding share one thread: together they take about 10 ms per 80 ms frame
//! on an M4, so a second thread would buy nothing.

use crate::model::Model;
use crate::output::hurry;
use crate::speaker::Voice;
use crate::text::split_long;
use crate::{Error, Result};
use ptts::Tokenizer as _;
use ptts::flow_lm::{FlowLMState, NormalRng, StepInput};
use ptts::plan::FadeIn;
use ptts::tok::Tok;
use ptts::transformer::{LayerAttentionState, StreamingMHAState, StreamingTransformerState};
use ptts::tts_model::{TTSConfig, TTSModel, TTSState};
use std::path::Path;
use std::sync::Arc;
use xn::{CpuDevice, Tensor, Unquantized};

/// Hz of everything the model says.
pub const SAMPLE_RATE: u32 = 24_000;
const FRAMES_PER_SECOND: f64 = 12.5;

const TEMPERATURE: f32 = 0.3;
/// Text tokens in one generation: past this the model starts to skip words.
const MAX_TOKENS: usize = 50;
/// End of speech is ignored on the first frames: it can fire before a short
/// text has been said.
const MIN_FRAMES: usize = 6;
/// Quieter than this before the first word is silence.
const SILENCE: f32 = 0.008;
/// Silence kept before the first word: 40 ms.
const LEAD: usize = SAMPLE_RATE as usize / 25;
/// The model is small enough that more threads cost more than they save.
const THREADS: usize = 4;

type Cpu = Unquantized<f32, CpuDevice>;
type Kv = StreamingTransformerState<f32, CpuDevice>;

pub struct Pocket {
    model: TTSModel<Cpu>,
    tokenizer: Arc<Tok>,
    /// The model's state after hearing the voice: every generation starts here.
    voice: Kv,
    voice_len: usize,
    rng: NormalRng,
}

/// The tokenizer, which the model wants to own too.
struct Shared(Arc<Tok>);

impl ptts::Tokenizer for Shared {
    fn encode(&self, text: &str) -> xn::Result<Vec<u32>> {
        self.0.encode(text)
    }

    fn decode(&self, tokens: &[u32]) -> xn::Result<String> {
        self.0.decode(tokens)
    }
}

impl Pocket {
    pub fn load(files: &Model) -> Result<Self> {
        if !files.is_installed() {
            return Err(Error::ModelMissing);
        }
        start_threads();
        Self::read(files).map_err(|e| Error::ModelDamaged(e.to_string()))
    }

    fn read(files: &Model) -> std::result::Result<Self, Box<dyn std::error::Error>> {
        let config: TTSConfig = serde_json::from_str(include_str!("spanish.json"))?;
        let tokenizer = Arc::new(Tok::open(&files.tokenizer())?);
        let weights = ptts::loader::load_weights::<Cpu>(&files.weights(), &xn::CPU)?;
        let model = TTSModel::load(
            &weights,
            Box::new(Shared(tokenizer.clone())),
            &config,
            &Default::default(),
        )?;
        let (voice, voice_len) = read_voice(&files.voice(), &config)?;
        Ok(Self {
            model,
            tokenizer,
            voice,
            voice_len,
            rng: NormalRng::new(TEMPERATURE, 42)?,
        })
    }

    /// Says one chunk, handing each frame to `play` until it returns false.
    fn say(&mut self, text: &str, play: &mut dyn FnMut(&[f32]) -> bool) -> xn::Result<bool> {
        let tokens = self.tokenizer.encode(text)?;
        // Upstream's allowance: a third of a second per token, two spare.
        let seconds = tokens.len() as f64 / 3.0 + 2.0;
        let max_frames = (seconds * FRAMES_PER_SECOND).ceil() as usize;
        let after_end = if text.split_whitespace().count() <= 4 {
            5
        } else {
            3
        };

        let budget = self.voice_len + tokens.len() + max_frames + 1;
        let mut state = TTSState::<Cpu> {
            flow_lm_state: FlowLMState::new(self.voice.with_seq_budget(budget)?, None),
        };
        self.model.prompt_text_and_bos(&mut state, &tokens)?;
        let mut decoder = self.model.init_mimi_state(1)?;
        // A fresh decoder starts with a click, and so would the cut below.
        let mut fade = FadeIn::new(SAMPLE_RATE as usize);

        // The model takes some 300 ms to start talking: not worth waiting for.
        let (mut silent, mut lead) = (true, vec![]);
        let mut previous: Option<Tensor<f32, CpuDevice>> = None;
        let mut end = None;
        for frame in 0..max_frames {
            let input = match &previous {
                None => StepInput::Bos { batch: 1 },
                Some(latent) => StepInput::Latent(latent),
            };
            let (latent, ended) = self.model.generate_step(&mut state, input, &mut self.rng)?;
            if ended && frame >= MIN_FRAMES {
                end.get_or_insert(frame + after_end);
            }
            if end.is_some_and(|end| frame >= end) {
                break;
            }
            let mut audio = self.model.decode_latent(&latent, &mut decoder)?.to_vec()?;
            fade.apply(&mut audio);
            if silent {
                lead.append(&mut audio);
                let Some(word) = lead.iter().position(|s| s.abs() > SILENCE) else {
                    previous = Some(latent);
                    continue;
                };
                audio = lead.split_off(word.saturating_sub(LEAD));
                silent = false;
                fade.restart();
                fade.apply(&mut audio);
            }
            if !play(&audio) {
                return Ok(false);
            }
            previous = Some(latent);
        }
        Ok(true)
    }
}

impl Voice for Pocket {
    fn speak(&mut self, text: &str, play: &mut dyn FnMut(&[f32]) -> bool) -> Result<()> {
        let tokenizer = self.tokenizer.clone();
        let tokens = |s: &str| tokenizer.encode(s).map_or(0, |t| t.len());
        for chunk in split_long(text, MAX_TOKENS, &tokens) {
            let more = self
                .say(&chunk, play)
                .map_err(|e| Error::Synthesis(e.to_string()))?;
            if !more {
                break;
            }
        }
        Ok(())
    }
}

/// Starts xn's worker threads. Its own default is one per core, and its setter
/// writes `RAYON_NUM_THREADS` into the environment, which every process the
/// app starts would inherit.
fn start_threads() {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let config = xn::threadpool::PoolConfig {
        workers: THREADS.min(cores) - 1,
        spin_budget: None,
    };
    xn::threadpool::start_pool_with(config, |work| {
        std::thread::Builder::new()
            .name("agentex-voice-output-worker".into())
            .spawn(move || {
                hurry();
                work();
            })
            .expect("could not start a speech worker thread");
    });
}

/// Reads a voice as Pocket TTS publishes them: for each layer, a cache of
/// `[keys and values, batch, positions, heads, dim]` and how much of it is used.
fn read_voice(
    path: &Path,
    config: &TTSConfig,
) -> std::result::Result<(Kv, usize), Box<dyn std::error::Error>> {
    let bytes = std::fs::read(path)?;
    let file = safetensors::SafeTensors::deserialize(&bytes)?;
    let heads = config.flow_lm.num_heads;
    let dim = config.flow_lm.d_model / heads;
    let mut layer_states = vec![];
    let mut len = 0;
    for layer in 0..config.flow_lm.num_layers {
        let cache = file.tensor(&format!("transformer.layers.{layer}.self_attn/cache"))?;
        let offset = file.tensor(&format!("transformer.layers.{layer}.self_attn/offset"))?;
        let used = offset
            .data()
            .first_chunk()
            .map(|b| i64::from_le_bytes(*b))
            .unwrap_or(0);
        let used = usize::try_from(used)?;
        let positions = match *cache.shape() {
            [2, 1, positions, h, d] if h == heads && d == dim && used <= positions => positions,
            _ => return Err("the voice is not for this model".into()),
        };
        if cache.dtype() != safetensors::Dtype::F32 {
            return Err("the voice is not in float32".into());
        }
        let (floats, _) = cache.data().as_chunks::<4>();
        let read = |start: usize| {
            let values = floats[start..start + used * heads * dim].iter();
            let values = values.map(|b| f32::from_le_bytes(*b)).collect();
            Tensor::from_vec(values, (1, used, heads, dim), &xn::CPU)
        };
        layer_states.push(LayerAttentionState::FlowLm(StreamingMHAState {
            k_cache: read(0)?,
            v_cache: read(positions * heads * dim)?,
            current_end: used,
            ring: None,
        }));
        len = used;
    }
    Ok((StreamingTransformerState { layer_states }, len))
}
