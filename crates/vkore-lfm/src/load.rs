//! LFM3-1.7B from its published GGUF file.
//!
//! The blocks' projections are stored as `Q4_0`, which is already the packed
//! form the graphs hold; the embedding, tied to the output projection, is `Q6_K`.
//! Nothing is requantized. The file is refused unless it states the shape this
//! crate builds.

use std::path::Path;

use half::f16;

use crate::config::{Attention, Config, Kind, LFM3_1_7B};
use crate::gguf::{Format, Gguf, Value};
use crate::model::Weights;
use crate::weights::{Block, Linear, Mixer};

const EMBEDDING: &str = "token_embd.weight";
const Q4_GROUP: usize = 32;
const Q6_BLOCK: usize = 256;
const Q6_BYTES: usize = 210;
const Q6_GROUP: usize = 16;

/// One block of 32 four-bit weights: values in `[-8, 7]` and their scale.
fn q4(block: &[u8; 18]) -> ([i8; 32], f16) {
    let scale = f16::from_le_bytes([block[0], block[1]]);
    let mut values = [0; 32];
    for (j, byte) in block[2..].iter().enumerate() {
        values[j] = (byte & 15) as i8 - 8;
        values[j + 16] = (byte >> 4) as i8 - 8;
    }
    (values, scale)
}

/// One block of 256 six-bit weights: values in `[-32, 31]` and the scale of each
/// run of 16.
fn q6(block: &[u8]) -> ([i8; Q6_BLOCK], [f32; 16]) {
    assert_eq!(block.len(), Q6_BYTES);
    let (low, rest) = block.split_at(128);
    let (high, rest) = rest.split_at(64);
    let (factors, scale) = rest.split_at(16);
    let scale = f16::from_le_bytes([scale[0], scale[1]]).to_f32();
    let mut values = [0; Q6_BLOCK];
    let mut scales = [0.0; 16];
    for half in 0..2 {
        let (low, high) = (&low[half * 64..][..64], &high[half * 32..][..32]);
        let at = half * 128;
        for l in 0..32 {
            let combine = |bits: u8, upper: u8| ((bits & 15) | ((upper & 3) << 4)) as i8 - 32;
            values[at + l] = combine(low[l], high[l]);
            values[at + l + 32] = combine(low[l + 32], high[l] >> 2);
            values[at + l + 64] = combine(low[l] >> 4, high[l] >> 4);
            values[at + l + 96] = combine(low[l + 32] >> 4, high[l] >> 6);
        }
    }
    for (g, out) in scales.iter_mut().enumerate() {
        *out = scale * f32::from(factors[g] as i8);
    }
    (values, scales)
}

/// The model file, checked.
pub struct File {
    gguf: Gguf,
}

impl File {
    pub fn open(path: &Path) -> Result<Self, String> {
        let gguf = Gguf::open(path)?;
        check(&gguf, &LFM3_1_7B)?;
        Ok(Self { gguf })
    }

    pub fn gguf(&self) -> &Gguf {
        &self.gguf
    }

    fn projection(&self, name: &str, outputs: usize, inputs: usize) -> Result<Linear, String> {
        let bytes = self
            .gguf
            .rows(name, Format::Q4_0, inputs as u64, 0, outputs as u64)?;
        let mut values = Vec::with_capacity(outputs * inputs);
        let mut scales = Vec::with_capacity(outputs * inputs / Q4_GROUP);
        for block in bytes.as_chunks::<18>().0 {
            let (v, scale) = q4(block);
            if !scale.is_finite() {
                return Err(format!("tensor {name} holds a scale that is not finite"));
            }
            values.extend_from_slice(&v);
            scales.push(scale);
        }
        Ok(Linear {
            outputs,
            inputs,
            group: Q4_GROUP,
            values,
            scales,
        })
    }

    fn vector(&self, name: &str, length: usize) -> Result<Vec<f32>, String> {
        let bytes = self.gguf.rows(name, Format::F32, length as u64, 0, 1)?;
        Ok(bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect())
    }
}

fn check(gguf: &Gguf, config: &Config) -> Result<(), String> {
    let architecture = gguf.get("general.architecture")?.text();
    if architecture != Some("lfm3") {
        return Err(format!("this is {architecture:?}, not an LFM3 model"));
    }
    for (key, expected) in [
        ("lfm3.block_count", config.layers.len()),
        ("lfm3.embedding_length", config.hidden),
        ("lfm3.feed_forward_length", config.intermediate),
        ("lfm3.attention.head_count", config.heads),
        ("lfm3.attention.key_length", config.head_dim),
        ("lfm3.attention.value_length", config.head_dim),
        ("lfm3.rope.dimension_count", config.head_dim),
        ("lfm3.attention.sliding_window", config.window),
        ("lfm3.shortconv.l_cache", config.conv_width),
    ] {
        let found = gguf.integer(key)?;
        if found != expected as u64 {
            return Err(format!("{key} is {found}; this build runs {expected}"));
        }
    }
    for (key, expected) in [
        ("lfm3.rope.freq_base", 1_000_000.0),
        ("lfm3.rope.freq_base_swa", 10_000.0),
        ("lfm3.attention.layer_norm_rms_epsilon", config.norm_eps),
    ] {
        let found = gguf.get(key)?.float().ok_or("not a number")? as f32;
        if (found - expected).abs() > expected * 1e-4 {
            return Err(format!("{key} is {found}; this build runs {expected}"));
        }
    }
    let list = |key: &str| -> Result<Vec<u64>, String> {
        gguf.get(key)?
            .array()
            .and_then(|a| a.iter().map(Value::integer).collect())
            .ok_or_else(|| format!("{key} is not a list of numbers"))
    };
    let heads = list("lfm3.attention.head_count_kv")?;
    let sliding = list("lfm3.attention.sliding_window_pattern")?;
    let kinds: Vec<(u64, u64)> = config
        .layers
        .iter()
        .map(|kind| match kind {
            Kind::Conv => (0, 0),
            Kind::Attention(Attention::Full) => (config.kv_heads as u64, 0),
            Kind::Attention(Attention::Sliding) => (config.kv_heads as u64, 1),
        })
        .collect();
    let stated: Vec<(u64, u64)> = heads
        .iter()
        .zip(&sliding)
        .map(|(h, s)| (*h, if *h == 0 { 0 } else { *s }))
        .collect();
    if stated != kinds {
        return Err("the file's blocks are not laid out as this build's are".into());
    }
    // The stored factors divide each rotation frequency: one for the rotated
    // pairs, huge for those left still.
    let first_full = config
        .layers
        .iter()
        .position(|k| *k == Kind::Attention(Attention::Full));
    if let Some(index) = first_full {
        let name = if gguf.tensor("rope_freqs.weight").is_ok() {
            "rope_freqs.weight".to_owned()
        } else {
            format!("blk.{index}.rope_freqs.weight")
        };
        let half = config.head_dim / 2;
        let bytes = gguf.rows(&name, Format::F32, half as u64, 0, 1)?;
        let frequencies = config.inverse_frequencies(Attention::Full);
        for (factor, frequency) in bytes.as_chunks::<4>().0.iter().zip(frequencies) {
            let factor = f32::from_le_bytes(*factor);
            let still = frequency == 0.0;
            if still != (factor > 1e20) || (!still && (factor - 1.0).abs() > 1e-4) {
                return Err("the file rotates its attention differently from this build".into());
            }
        }
    }
    Ok(())
}

impl Weights for File {
    fn config(&self) -> &Config {
        &LFM3_1_7B
    }

    fn block(&self, index: usize) -> Result<Block, String> {
        let c = &LFM3_1_7B;
        let (d, i) = (c.hidden, c.intermediate);
        let name = |part: &str| format!("blk.{index}.{part}.weight");
        let kind = *c.layers.get(index).ok_or("no such block")?;
        let mixer = match kind {
            Kind::Conv => {
                let taps = self.gguf.rows(
                    &name("shortconv.conv"),
                    Format::F32,
                    c.conv_width as u64,
                    0,
                    d as u64,
                )?;
                Mixer::Conv {
                    input: self.projection(&name("shortconv.in_proj"), 3 * d, d)?,
                    taps: taps
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|b| f16::from_f32(f32::from_le_bytes(*b)))
                        .collect(),
                    output: self.projection(&name("shortconv.out_proj"), d, d)?,
                }
            }
            Kind::Attention(_) => {
                let (all, kv) = (c.heads * c.head_dim, c.kv_heads * c.head_dim);
                Mixer::Attention {
                    query: self.projection(&name("attn_q"), all, d)?,
                    key: self.projection(&name("attn_k"), kv, d)?,
                    value: self.projection(&name("attn_v"), kv, d)?,
                    output: self.projection(&name("attn_output"), d, all)?,
                    gate: self.projection(&name("attn_gate"), c.heads, d)?,
                    query_norm: self.vector(&name("attn_q_norm"), c.head_dim)?,
                    key_norm: self.vector(&name("attn_k_norm"), c.head_dim)?,
                }
            }
        };
        Ok(Block {
            mixer_norm: self.vector(&name("attn_norm"), d)?,
            mixer,
            mixer_post_norm: self.vector(&name("post_attention_norm"), d)?,
            feed_norm: self.vector(&name("ffn_norm"), d)?,
            // The published code's `w1`, which SiLU gates, and `w3`.
            feed_gate: self.projection(&name("ffn_gate"), i, d)?,
            feed_up: self.projection(&name("ffn_up"), i, d)?,
            feed_down: self.projection(&name("ffn_down"), d, i)?,
            feed_post_norm: self.vector(&name("post_ffw_norm"), d)?,
        })
    }

    fn output_norm(&self) -> Result<Vec<f32>, String> {
        self.vector("output_norm.weight", LFM3_1_7B.hidden)
    }

    fn head(&self, part: usize, parts: usize) -> Result<Linear, String> {
        let c = &LFM3_1_7B;
        let rows = c.vocab / parts;
        let bytes = self.gguf.rows(
            EMBEDDING,
            Format::Q6K,
            c.hidden as u64,
            (part * rows) as u64,
            rows as u64,
        )?;
        let mut values = Vec::with_capacity(rows * c.hidden);
        let mut scales = Vec::with_capacity(rows * c.hidden / Q6_GROUP);
        for block in bytes.as_chunks::<Q6_BYTES>().0 {
            let (v, s) = q6(block);
            values.extend_from_slice(&v);
            scales.extend(s.map(f16::from_f32));
        }
        Ok(Linear {
            outputs: rows,
            inputs: c.hidden,
            group: Q6_GROUP,
            values,
            scales,
        })
    }

    fn embedding(&self, token: u32) -> Result<Vec<f32>, String> {
        let d = LFM3_1_7B.hidden;
        let bytes = self
            .gguf
            .rows(EMBEDDING, Format::Q6K, d as u64, token.into(), 1)?;
        let mut row = Vec::with_capacity(d);
        for block in bytes.as_chunks::<Q6_BYTES>().0 {
            let (values, scales) = q6(block);
            row.extend(
                values
                    .iter()
                    .enumerate()
                    .map(|(at, v)| f32::from(*v) * scales[at / Q6_GROUP]),
            );
        }
        Ok(row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn four_bit_blocks_interleave_their_nibbles() {
        let mut block = [0x88u8; 18];
        block[..2].copy_from_slice(&f16::from_f32(-0.5).to_le_bytes());
        block[2] = 0xf0;
        block[17] = 0x19;
        let (values, scale) = q4(&block);
        assert_eq!(scale.to_f32(), -0.5);
        assert_eq!(
            (values[0], values[16], values[15], values[31]),
            (-8, 7, 1, -7)
        );
        assert!(values[1..15].iter().all(|v| *v == 0));
    }

    #[test]
    fn six_bit_blocks_take_two_high_bits_and_a_scale_per_sixteen() {
        let mut block = [0u8; Q6_BYTES];
        // The first weight of each quarter of the first half: low nibble or high
        // nibble of two low bytes, with two bits each from one high byte.
        block[0] = 0x5a;
        block[32] = 0xc3;
        block[128] = 0b11_10_01_00;
        block[192] = 2;
        block[199] = (-3i8) as u8;
        block[208..].copy_from_slice(&f16::from_f32(0.5).to_le_bytes());
        let (values, scales) = q6(&block);
        assert_eq!(values[0], 0x0a - 32);
        assert_eq!(values[32], 0x13 - 32);
        assert_eq!(values[64], 0x25 - 32);
        assert_eq!(values[96], 0x3c - 32);
        assert_eq!(values[1], -32);
        assert_eq!((scales[0], scales[7], scales[1]), (1.0, -1.5, 0.0));
    }
}
