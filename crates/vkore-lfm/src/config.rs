//! The shape of the model.

/// Which kind of attention a block uses.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Attention {
    /// Every earlier token, rotating half of each head's dimensions.
    Full,
    /// Only the newest [`Config::window`] tokens.
    Sliding,
}

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub hidden: usize,
    pub intermediate: usize,
    pub heads: usize,
    pub kv_heads: usize,
    pub head_dim: usize,
    /// Taps of the short convolution, the current token included.
    pub conv_width: usize,
    pub window: usize,
    pub vocab: usize,
    pub norm_eps: f32,
    pub layers: &'static [Kind],
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Conv,
    Attention(Attention),
}

const C: Kind = Kind::Conv;
const F: Kind = Kind::Attention(Attention::Full);
const S: Kind = Kind::Attention(Attention::Sliding);

/// `LiquidAI/LFM3-1.7B`, from its `config.json`.
pub const LFM3_1_7B: Config = Config {
    hidden: 2048,
    intermediate: 7680,
    heads: 16,
    kv_heads: 4,
    head_dim: 128,
    conv_width: 7,
    window: 256,
    vocab: 128_000,
    norm_eps: 1e-5,
    layers: &[
        C, C, F, C, S, C, F, C, S, C, F, C, S, C, F, C, S, C, F, C, S, C, F, C,
    ],
};

/// A model small enough to check by hand-written arithmetic.
pub const TINY: Config = Config {
    hidden: 64,
    intermediate: 96,
    heads: 4,
    kv_heads: 2,
    head_dim: 16,
    conv_width: 7,
    window: 4,
    vocab: 96,
    norm_eps: 1e-5,
    layers: &[C, F, S],
};

impl Config {
    /// The inverse rotation frequency of each dimension pair of a head. Full
    /// attention rotates only the first half of the pairs; the rest stay zero.
    pub fn inverse_frequencies(&self, attention: Attention) -> Vec<f32> {
        let half = self.head_dim / 2;
        let (theta, rotated) = match attention {
            Attention::Full => (1_000_000.0f32, half / 2),
            Attention::Sliding => (10_000.0, half),
        };
        (0..half)
            .map(|i| {
                if i < rotated {
                    theta.powf(-((2 * i) as f32) / self.head_dim as f32)
                } else {
                    0.0
                }
            })
            .collect()
    }

    /// The cosine and sine of each position's rotation, `[positions, head_dim]`.
    pub fn rotation(&self, attention: Attention, positions: &[usize]) -> (Vec<f32>, Vec<f32>) {
        let frequencies = self.inverse_frequencies(attention);
        let half = frequencies.len();
        let mut cos = Vec::with_capacity(positions.len() * self.head_dim);
        let mut sin = Vec::with_capacity(positions.len() * self.head_dim);
        for position in positions {
            for i in 0..self.head_dim {
                let angle = *position as f32 * frequencies[i % half];
                cos.push(angle.cos());
                sin.push(angle.sin());
            }
        }
        (cos, sin)
    }
}
