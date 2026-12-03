//! A block's weights, as the graphs and the reference both read them.

use half::f16;

use crate::config::{Config, Kind};

/// A projection `[outputs, inputs]` of integer weights, one binary16 scale to
/// each `group` of inputs. A backend keeps it four bits a weight when every value
/// is in `[-8, 7]`, and eight otherwise.
#[derive(Clone)]
pub struct Linear {
    pub outputs: usize,
    pub inputs: usize,
    /// Weights per scale, along the input dimension.
    pub group: usize,
    /// Row-major.
    pub values: Vec<i8>,
    /// Row-major `[outputs, inputs / group]`, finite.
    pub scales: Vec<f16>,
}

impl Linear {
    /// The weights as binary32, for the reference.
    pub fn dense(&self) -> Vec<f32> {
        self.values
            .iter()
            .enumerate()
            .map(|(at, value)| f32::from(*value) * self.scales[at / self.group].to_f32())
            .collect()
    }

    /// Pseudo-random four-bit weights, for tests and timing; some scales are
    /// negative, as a real file's are.
    pub fn random(outputs: usize, inputs: usize, random: &mut Random) -> Self {
        const GROUP: usize = 32;
        assert!(inputs.is_multiple_of(GROUP));
        // Keeps a projection's output near the size of its input.
        let scale = 0.22 / (inputs as f32).sqrt();
        Self {
            outputs,
            inputs,
            group: GROUP,
            values: (0..outputs * inputs)
                .map(|_| (random.next() >> 60) as i8 - 8)
                .collect(),
            scales: (0..outputs * inputs / GROUP)
                .map(|_| {
                    let sign = if random.next() & 3 == 0 { -1.0 } else { 1.0 };
                    f16::from_f32(sign * scale * (0.75 + 0.5 * random.unit()))
                })
                .collect(),
        }
    }
}

/// What mixes tokens in a block. A model holds a few dozen, so the variants'
/// difference in size does not matter.
#[derive(Clone)]
#[allow(clippy::large_enum_variant)]
pub enum Mixer {
    Conv {
        /// `[3 * hidden, hidden]`.
        input: Linear,
        /// `[hidden, conv_width]`, oldest tap first.
        taps: Vec<f16>,
        output: Linear,
    },
    Attention {
        query: Linear,
        key: Linear,
        value: Linear,
        output: Linear,
        /// `[heads, hidden]`: one sigmoid gate per head.
        gate: Linear,
        query_norm: Vec<f32>,
        key_norm: Vec<f32>,
    },
}

#[derive(Clone)]
pub struct Block {
    pub mixer_norm: Vec<f32>,
    pub mixer: Mixer,
    pub mixer_post_norm: Vec<f32>,
    pub feed_norm: Vec<f32>,
    /// `[intermediate, hidden]`, through SiLU.
    pub feed_gate: Linear,
    /// `[intermediate, hidden]`.
    pub feed_up: Linear,
    /// `[hidden, intermediate]`.
    pub feed_down: Linear,
    pub feed_post_norm: Vec<f32>,
}

/// SplitMix64.
pub struct Random(pub u64);

impl Random {
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform in `[0, 1)`.
    pub fn unit(&mut self) -> f32 {
        (self.next() >> 40) as f32 / (1u64 << 24) as f32
    }

    pub fn vector(&mut self, length: usize, centre: f32, spread: f32) -> Vec<f32> {
        (0..length)
            .map(|_| centre + spread * (self.unit() - 0.5))
            .collect()
    }
}

impl Block {
    /// A block of the given kind with pseudo-random weights.
    pub fn random(config: &Config, kind: Kind, random: &mut Random) -> Self {
        let d = config.hidden;
        let mixer = match kind {
            Kind::Conv => Mixer::Conv {
                input: Linear::random(3 * d, d, random),
                taps: random
                    .vector(d * config.conv_width, 0.0, 0.6)
                    .into_iter()
                    .map(f16::from_f32)
                    .collect(),
                output: Linear::random(d, d, random),
            },
            Kind::Attention(_) => {
                let kv = config.kv_heads * config.head_dim;
                let all = config.heads * config.head_dim;
                Mixer::Attention {
                    query: Linear::random(all, d, random),
                    key: Linear::random(kv, d, random),
                    value: Linear::random(kv, d, random),
                    output: Linear::random(d, all, random),
                    gate: Linear::random(config.heads, d, random),
                    query_norm: random.vector(config.head_dim, 1.0, 0.4),
                    key_norm: random.vector(config.head_dim, 1.0, 0.4),
                }
            }
        };
        Self {
            mixer_norm: random.vector(d, 1.0, 0.4),
            mixer,
            mixer_post_norm: random.vector(d, 0.5, 0.2),
            feed_norm: random.vector(d, 1.0, 0.4),
            feed_gate: Linear::random(config.intermediate, d, random),
            feed_up: Linear::random(config.intermediate, d, random),
            feed_down: Linear::random(d, config.intermediate, random),
            feed_post_norm: random.vector(d, 0.5, 0.2),
        }
    }
}
