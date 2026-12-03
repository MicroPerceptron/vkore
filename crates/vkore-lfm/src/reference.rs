//! The blocks in plain binary32 arithmetic, following the published model code.
//! Slow and obvious on purpose: it is what the graphs are checked against.

use crate::config::Config;
use crate::weights::{Block, Linear, Mixer};

/// `rows` row vectors of `weights.inputs` through a projection.
pub fn project(weights: &Linear, x: &[f32]) -> Vec<f32> {
    let dense = weights.dense();
    x.chunks_exact(weights.inputs)
        .flat_map(|row| {
            dense
                .chunks_exact(weights.inputs)
                .map(move |w| w.iter().zip(row).map(|(w, x)| w * x).sum::<f32>())
        })
        .collect()
}

pub fn norm(x: &[f32], weight: &[f32], eps: f32) -> Vec<f32> {
    x.chunks_exact(weight.len())
        .flat_map(|row| {
            let mean = row.iter().map(|v| v * v).sum::<f32>() / row.len() as f32;
            let scale = (mean + eps).sqrt().recip();
            row.iter().zip(weight).map(move |(v, w)| v * scale * w)
        })
        .collect()
}

fn sigmoid(x: f32) -> f32 {
    (1.0 + (-x).exp()).recip()
}

fn add(a: &[f32], b: &[f32]) -> Vec<f32> {
    a.iter().zip(b).map(|(a, b)| a + b).collect()
}

fn feed(config: &Config, block: &Block, input: &[f32], mixed: &[f32]) -> Vec<f32> {
    let eps = config.norm_eps;
    let hidden = add(input, &norm(mixed, &block.mixer_post_norm, eps));
    let normed = norm(&hidden, &block.feed_norm, eps);
    let gate = project(&block.feed_gate, &normed);
    let up = project(&block.feed_up, &normed);
    let gated: Vec<f32> = gate
        .iter()
        .zip(&up)
        .map(|(g, u)| g * sigmoid(*g) * u)
        .collect();
    let down = project(&block.feed_down, &gated);
    add(&hidden, &norm(&down, &block.feed_post_norm, eps))
}

/// A convolution block; `state` holds the `width - 1` newest inputs of the
/// convolution and is moved on.
pub fn conv_block(
    config: &Config,
    block: &Block,
    hidden: &[f32],
    state: &mut Vec<f32>,
) -> Vec<f32> {
    let Mixer::Conv {
        input,
        taps,
        output,
    } = &block.mixer
    else {
        panic!("a convolution block");
    };
    let d = config.hidden;
    let m = hidden.len() / d;
    let normed = norm(hidden, &block.mixer_norm, config.norm_eps);
    let projected = project(input, &normed);
    let mut line = state.clone();
    let mut c = Vec::with_capacity(m * d);
    for row in projected.chunks_exact(3 * d) {
        line.extend((0..d).map(|i| row[i] * row[2 * d + i]));
        c.extend_from_slice(&row[d..2 * d]);
    }
    let mut gated = vec![0.0; m * d];
    for t in 0..m {
        for i in 0..d {
            let sum: f32 = (0..config.conv_width)
                .map(|k| line[(t + k) * d + i] * taps[i * config.conv_width + k].to_f32())
                .sum();
            gated[t * d + i] = c[t * d + i] * sum;
        }
    }
    *state = line[m * d..].to_vec();
    let mixed = project(output, &gated);
    feed(config, block, hidden, &mixed)
}

/// The keys and values of earlier tokens, `[slots, kv_heads * head_dim]`, each
/// slot with the position it holds.
#[derive(Clone, Default)]
pub struct Cache {
    pub keys: Vec<Vec<f32>>,
    pub values: Vec<Vec<f32>>,
    pub positions: Vec<usize>,
}

/// An attention block over the tokens at `first..`, seeing `cache` and the
/// tokens of this call up to its own, within `window` if there is one.
pub fn attention_block(
    config: &Config,
    block: &Block,
    hidden: &[f32],
    rotation: (&[f32], &[f32]),
    first: usize,
    window: Option<usize>,
    cache: &mut Cache,
) -> Vec<f32> {
    let Mixer::Attention {
        query,
        key,
        value,
        output,
        gate,
        query_norm,
        key_norm,
    } = &block.mixer
    else {
        panic!("an attention block");
    };
    let (d, heads, kv, size) = (
        config.hidden,
        config.heads,
        config.kv_heads,
        config.head_dim,
    );
    let m = hidden.len() / d;
    let normed = norm(hidden, &block.mixer_norm, config.norm_eps);
    let rotate = |x: &mut [f32], t: usize| {
        let (cos, sin) = (
            &rotation.0[t * size..][..size],
            &rotation.1[t * size..][..size],
        );
        for head in x.chunks_exact_mut(size) {
            let old = head.to_vec();
            for i in 0..size {
                let turned = if i < size / 2 {
                    -old[i + size / 2]
                } else {
                    old[i - size / 2]
                };
                head[i] = old[i] * cos[i] + turned * sin[i];
            }
        }
    };
    let mut q = norm(&project(query, &normed), query_norm, config.norm_eps);
    let mut k = norm(&project(key, &normed), key_norm, config.norm_eps);
    let v = project(value, &normed);
    let gates = project(gate, &normed);
    for t in 0..m {
        rotate(&mut q[t * heads * size..][..heads * size], t);
        rotate(&mut k[t * kv * size..][..kv * size], t);
    }
    for t in 0..m {
        cache.keys.push(k[t * kv * size..][..kv * size].to_vec());
        cache.values.push(v[t * kv * size..][..kv * size].to_vec());
        cache.positions.push(first + t);
    }
    let mut attended = vec![0.0; m * heads * size];
    for t in 0..m {
        let now = first + t;
        for head in 0..heads {
            let group = head / (heads / kv);
            let own = &q[(t * heads + head) * size..][..size];
            let seen: Vec<(usize, f32)> = cache
                .positions
                .iter()
                .enumerate()
                .filter(|(_, p)| **p <= now && window.is_none_or(|w| now - **p < w))
                .map(|(slot, _)| {
                    let other = &cache.keys[slot][group * size..][..size];
                    let score: f32 = own.iter().zip(other).map(|(a, b)| a * b).sum();
                    (slot, score * (size as f32).powf(-0.5))
                })
                .collect();
            let most = seen.iter().map(|s| s.1).fold(f32::MIN, f32::max);
            let total: f32 = seen.iter().map(|s| (s.1 - most).exp()).sum();
            let open = sigmoid(gates[t * heads + head]);
            for (slot, score) in seen {
                let weight = (score - most).exp() / total * open;
                for i in 0..size {
                    attended[(t * heads + head) * size + i] +=
                        weight * cache.values[slot][group * size + i];
                }
            }
        }
    }
    let mixed = project(output, &attended);
    feed(config, block, hidden, &mixed)
}
