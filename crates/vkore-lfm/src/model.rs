//! The whole model on one backend: the blocks in order, with the state each
//! carries from token to token.
//!
//! Every block is loaded twice, for one token and for a chunk of them, and both
//! programs share the block's state. A prompt is read in chunks, the last one
//! padded: padding follows the real tokens, so causality keeps it unseen, and
//! only real tokens enter a block's state.

use virtio_accel_core::Accelerator;

use crate::config::{Attention, Config, Kind};
use crate::graph;
use crate::run::{Buffer, Device};
use crate::weights::{Block, Linear, Mixer};
use half::f16;

/// A score no softmax keeps.
const HIDDEN: f32 = -1.0e9;

/// How a model is laid out for running.
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    /// Tokens a conversation may hold.
    pub context: usize,
    /// Tokens the chunk programs read at once.
    pub chunk: usize,
}

pub const LAYOUT: Layout = Layout {
    context: 4096,
    chunk: 64,
};

/// What a model is made of. Blocks are asked for one at a time, in order, so a
/// source need not hold them all.
pub trait Weights {
    fn config(&self) -> &Config;
    fn block(&self, index: usize) -> Result<Block, String>;
    fn output_norm(&self) -> Result<Vec<f32>, String>;
    /// The output projection, whose rows are cut into `parts` programs.
    fn head(&self, part: usize, parts: usize) -> Result<Linear, String>;
    /// A token's embedding, `hidden` values.
    fn embedding(&self, token: u32) -> Result<Vec<f32>, String>;
}

/// Buffers every block of one attention kind shares, and which positions the
/// slots of their caches hold.
struct Shared<A: Accelerator> {
    attention: Attention,
    capacity: usize,
    held: Vec<Option<usize>>,
    cos: Buffer<A>,
    sin: Buffer<A>,
    mask: Buffer<A>,
}

enum State<A: Accelerator> {
    Conv {
        state: Buffer<A>,
        fresh: Buffer<A>,
    },
    Attention {
        keys: Buffer<A>,
        values: Buffer<A>,
        new_keys: Buffer<A>,
        new_values: Buffer<A>,
    },
}

struct Layer<A: Accelerator> {
    kind: Kind,
    one: A::Program,
    chunk: A::Program,
    state: State<A>,
}

pub struct Model<'a, 'd, A: Accelerator, W: Weights> {
    device: &'d Device<'a, A>,
    weights: W,
    layout: Layout,
    layers: Vec<Layer<A>>,
    shared: Vec<Shared<A>>,
    /// The activations pass back and forth between these two.
    hidden: [Buffer<A>; 2],
    heads: Vec<(A::Program, Buffer<A>, usize)>,
    head_input: Buffer<A>,
    position: usize,
}

fn halves(values: &[f32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|v| f16::from_f32(*v).to_le_bytes())
        .collect()
}

pub(crate) fn from_halves(bytes: &[u8]) -> Vec<f32> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| f16::from_le_bytes(*b).to_f32())
        .collect()
}

fn floats(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

/// The parts the output projection is cut into, to stay under a backend's
/// artifact limit.
const HEAD_PARTS: usize = 2;

impl<'a, 'd, A: Accelerator, W: Weights> Model<'a, 'd, A, W> {
    /// Load every program. `progress` is told after each block.
    pub fn load(
        device: &'d Device<'a, A>,
        weights: W,
        layout: Layout,
        mut progress: impl FnMut(usize, usize),
    ) -> Result<Self, String> {
        let config = *weights.config();
        let (d, size, kv) = (config.hidden, config.head_dim, config.kv_heads);
        let group = config.heads / kv;
        let Layout { context, chunk } = layout;
        let mut shared: Vec<Shared<A>> = Vec::new();
        for attention in [Attention::Full, Attention::Sliding] {
            if !config.layers.contains(&Kind::Attention(attention)) {
                continue;
            }
            let capacity = match attention {
                Attention::Full => context,
                Attention::Sliding => config.window,
            };
            shared.push(Shared {
                attention,
                capacity,
                held: vec![None; capacity],
                cos: device.buffer(chunk * size * 4)?,
                sin: device.buffer(chunk * size * 4)?,
                mask: device.buffer((capacity + chunk) * group * chunk * 4)?,
            });
        }
        let mut layers = Vec::new();
        for (index, kind) in config.layers.iter().copied().enumerate() {
            let block = weights.block(index)?;
            let mixes = matches!(block.mixer, Mixer::Conv { .. });
            if mixes != (kind == Kind::Conv) {
                return Err(format!("block {index} is not of the kind the shape names"));
            }
            let (one, many, state) = match kind {
                Kind::Conv => {
                    let build =
                        |m| graph::conv_block(&config, &block, m).map_err(|e| e.to_string());
                    (
                        device.load(&build(1)?)?,
                        device.load(&build(chunk)?)?,
                        State::Conv {
                            state: device.buffer((config.conv_width - 1) * d * 2)?,
                            fresh: device.buffer(chunk * d * 2)?,
                        },
                    )
                }
                Kind::Attention(attention) => {
                    let capacity = match attention {
                        Attention::Full => context,
                        Attention::Sliding => config.window,
                    };
                    let build = |m| {
                        graph::attention_block(&config, &block, m, capacity)
                            .map_err(|e| e.to_string())
                    };
                    (
                        device.load(&build(1)?)?,
                        device.load(&build(chunk)?)?,
                        State::Attention {
                            keys: device.buffer(kv * capacity * size * 2)?,
                            values: device.buffer(kv * capacity * size * 2)?,
                            new_keys: device.buffer(kv * chunk * size * 2)?,
                            new_values: device.buffer(kv * chunk * size * 2)?,
                        },
                    )
                }
            };
            layers.push(Layer {
                kind,
                one,
                chunk: many,
                state,
            });
            progress(index + 1, config.layers.len());
        }
        let norm = weights.output_norm()?;
        let mut heads = Vec::new();
        for part in 0..HEAD_PARTS {
            let rows = weights.head(part, HEAD_PARTS)?;
            let graph = graph::head(&config, &norm, &rows).map_err(|e| e.to_string())?;
            let out = device.buffer(rows.outputs * 2)?;
            heads.push((device.load(&graph)?, out, rows.outputs));
        }
        Ok(Self {
            device,
            layout,
            layers,
            shared,
            hidden: [device.buffer(chunk * d * 2)?, device.buffer(chunk * d * 2)?],
            heads,
            head_input: device.buffer(d * 2)?,
            position: 0,
            weights,
        })
    }

    /// Run every program once, then forget what was read. On Core ML a program's
    /// first submission takes seconds. This moves that cost out of the first
    /// reply; it does not prevent the later stalls recorded in the README.
    pub fn warm_up(&mut self) -> Result<(), String> {
        // The fewest tokens that go to the chunk programs.
        let chunk = self.layout.chunk.min(3);
        if chunk + 1 > self.layout.context {
            return Ok(());
        }
        self.read(&vec![0; chunk])?;
        let hidden = self.read(&[0])?;
        self.scores(&hidden)?;
        self.reset()
    }

    /// Tokens read so far.
    pub fn position(&self) -> usize {
        self.position
    }

    /// Forget the conversation.
    pub fn reset(&mut self) -> Result<(), String> {
        self.position = 0;
        for shared in &mut self.shared {
            shared.held.fill(None);
        }
        for layer in &mut self.layers {
            if let State::Conv { state, .. } = &mut layer.state {
                let zeros = vec![0; state.len()];
                self.device.write(state, 0, &zeros)?;
            }
        }
        Ok(())
    }

    /// Read `tokens` and return the last one's activations.
    pub fn read(&mut self, mut tokens: &[u32]) -> Result<Vec<f32>, String> {
        if tokens.is_empty() {
            return Err("nothing to read".into());
        }
        if self.position + tokens.len() > self.layout.context {
            return Err(format!(
                "the conversation would pass {} tokens",
                self.layout.context
            ));
        }
        loop {
            // Below three tokens, single steps cost less than a padded chunk.
            let (count, width) = if tokens.len() > 2 && self.layout.chunk > 1 {
                (tokens.len().min(self.layout.chunk), self.layout.chunk)
            } else {
                (1, 1)
            };
            let (now, rest) = tokens.split_at(count);
            let last = self.step(now, width)?;
            if rest.is_empty() {
                return Ok(last);
            }
            tokens = rest;
        }
    }

    /// One submission of every block: `tokens` real ones in programs `width` wide.
    fn step(&mut self, tokens: &[u32], width: usize) -> Result<Vec<f32>, String> {
        let config = *self.weights.config();
        let (d, size, kv) = (config.hidden, config.head_dim, config.kv_heads);
        let group = config.heads / kv;
        let count = tokens.len();
        let first = self.position;

        let mut input = Vec::with_capacity(width * d * 2);
        for token in tokens {
            input.extend(halves(&self.weights.embedding(*token)?));
        }
        input.resize(width * d * 2, 0);
        self.device.write(&mut self.hidden[0], 0, &input)?;

        let positions: Vec<usize> = (first..first + width).collect();
        for shared in &mut self.shared {
            let (cos, sin) = config.rotation(shared.attention, &positions);
            self.device.write(&mut shared.cos, 0, &floats(&cos))?;
            self.device.write(&mut shared.sin, 0, &floats(&sin))?;
            let columns = group * width;
            let mut mask = vec![HIDDEN; (shared.capacity + width) * columns];
            let window = (shared.attention == Attention::Sliding).then_some(config.window);
            for (row, line) in mask.chunks_exact_mut(columns).enumerate() {
                let other = if row < shared.capacity {
                    shared.held[row]
                } else {
                    let t = row - shared.capacity;
                    (t < count).then_some(first + t)
                };
                let Some(other) = other else { continue };
                for (column, score) in line.iter_mut().enumerate() {
                    let now = first + column % width;
                    if other <= now && window.is_none_or(|w| now - other < w) {
                        *score = 0.0;
                    }
                }
            }
            self.device.write(&mut shared.mask, 0, &floats(&mask))?;
        }

        let hidden_bytes = width * d * 2;
        let mut from = 0;
        for layer in &mut self.layers {
            let program = if width == 1 { &layer.one } else { &layer.chunk };
            let (source, target) = (&self.hidden[from], &self.hidden[1 - from]);
            match &mut layer.state {
                State::Conv { state, fresh } => {
                    self.device.run(
                        program,
                        &[(source, hidden_bytes), (state, state.len())],
                        &[(target, hidden_bytes), (fresh, hidden_bytes)],
                    )?;
                    // The newest `width - 1` inputs, of the old state and then of
                    // the real tokens just read.
                    let mut line = self.device.read(state, 0, state.len())?;
                    line.extend(self.device.read(fresh, 0, count * d * 2)?);
                    self.device.write(state, 0, &line[count * d * 2..])?;
                }
                State::Attention {
                    keys,
                    values,
                    new_keys,
                    new_values,
                } => {
                    let Kind::Attention(attention) = layer.kind else {
                        return Err("a block lost its kind".into());
                    };
                    let shared = self
                        .shared
                        .iter()
                        .find(|s| s.attention == attention)
                        .ok_or("a block lost its buffers")?;
                    let capacity = shared.capacity;
                    let rotation = width * size * 4;
                    let fresh_bytes = kv * width * size * 2;
                    self.device.run(
                        program,
                        &[
                            (source, hidden_bytes),
                            (&shared.cos, rotation),
                            (&shared.sin, rotation),
                            (&shared.mask, (capacity + width) * group * width * 4),
                            (keys, keys.len()),
                            (values, values.len()),
                        ],
                        &[
                            (target, hidden_bytes),
                            (new_keys, fresh_bytes),
                            (new_values, fresh_bytes),
                        ],
                    )?;
                    let row = size * 2;
                    for (cache, new) in [(keys, new_keys), (values, new_values)] {
                        let fresh = self.device.read(new, 0, fresh_bytes)?;
                        for head in 0..kv {
                            for t in 0..count {
                                let slot = (first + t) % capacity;
                                self.device.write(
                                    cache,
                                    (head * capacity + slot) * row,
                                    &fresh[(head * width + t) * row..][..row],
                                )?;
                            }
                        }
                    }
                }
            }
            from = 1 - from;
        }
        for shared in &mut self.shared {
            for t in 0..count {
                shared.held[(first + t) % shared.capacity] = Some(first + t);
            }
        }
        self.position += count;
        let last = self
            .device
            .read(&self.hidden[from], (count - 1) * d * 2, d * 2)?;
        Ok(from_halves(&last))
    }

    /// The score of every vocabulary entry after the activations `hidden`.
    pub fn scores(&mut self, hidden: &[f32]) -> Result<Vec<f32>, String> {
        self.device
            .write(&mut self.head_input, 0, &halves(hidden))?;
        let mut scores = Vec::new();
        for (program, out, rows) in &mut self.heads {
            self.device.run(
                program,
                &[(&self.head_input, self.head_input.len())],
                &[(out, *rows * 2)],
            )?;
            scores.extend(from_halves(&self.device.read(out, 0, *rows * 2)?));
        }
        Ok(scores)
    }
}
