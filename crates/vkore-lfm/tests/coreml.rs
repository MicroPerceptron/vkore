//! The graphs and the runtime on Core ML, against the reference, on a tiny model.
#![cfg(target_os = "macos")]

use half::f16;
use virtio_accel_coreml::{CoreMlAccelerator, CoreMlComputeUnits};
use vkore_lfm::config::{Config, Kind, TINY};
use vkore_lfm::model::{Layout, Model, Weights};
use vkore_lfm::run::Device;
use vkore_lfm::weights::{Block, Linear, Mixer, Random};
use vkore_lfm::{graph, reference};

/// Pseudo-random weights for the tiny shape; binary16-exact where a graph
/// holds binary16.
struct Tiny {
    blocks: Vec<Block>,
    norm: Vec<f32>,
    head: Linear,
    embedding: Vec<f32>,
}

impl Tiny {
    fn new() -> Self {
        let mut random = Random(11);
        let blocks = TINY
            .layers
            .iter()
            .map(|kind| Block::random(&TINY, *kind, &mut random))
            .collect();
        Self {
            blocks,
            norm: random.vector(TINY.hidden, 1.0, 0.4),
            head: Linear::random(TINY.vocab, TINY.hidden, &mut random),
            embedding: random
                .vector(TINY.vocab * TINY.hidden, 0.0, 2.0)
                .iter()
                .map(|v| f16::from_f32(*v).to_f32())
                .collect(),
        }
    }

    /// What the whole model computes for `tokens`, from nothing: the last
    /// token's activations and scores.
    fn reference(&self, tokens: &[u32]) -> (Vec<f32>, Vec<f32>) {
        let mut hidden: Vec<f32> = tokens
            .iter()
            .flat_map(|t| self.embedding(*t).unwrap())
            .collect();
        for (block, kind) in self.blocks.iter().zip(TINY.layers) {
            hidden = match kind {
                Kind::Conv => {
                    let mut state = vec![0.0; (TINY.conv_width - 1) * TINY.hidden];
                    reference::conv_block(&TINY, block, &hidden, &mut state)
                }
                Kind::Attention(attention) => {
                    let positions: Vec<usize> = (0..tokens.len()).collect();
                    let (cos, sin) = TINY.rotation(*attention, &positions);
                    let window =
                        (*attention == vkore_lfm::Attention::Sliding).then_some(TINY.window);
                    reference::attention_block(
                        &TINY,
                        block,
                        &hidden,
                        (&cos, &sin),
                        0,
                        window,
                        &mut reference::Cache::default(),
                    )
                }
            };
        }
        let last = hidden.split_off(hidden.len() - TINY.hidden);
        let scores = reference::project(
            &self.head,
            &reference::norm(&last, &self.norm, TINY.norm_eps),
        );
        (last, scores)
    }
}

impl Weights for &Tiny {
    fn config(&self) -> &Config {
        &TINY
    }
    fn block(&self, index: usize) -> Result<Block, String> {
        Ok(self.blocks[index].clone())
    }
    fn output_norm(&self) -> Result<Vec<f32>, String> {
        Ok(self.norm.clone())
    }
    fn head(&self, part: usize, parts: usize) -> Result<Linear, String> {
        let rows = self.head.outputs / parts;
        let (k, groups) = (self.head.inputs, self.head.inputs / self.head.group);
        Ok(Linear {
            outputs: rows,
            values: self.head.values[part * rows * k..][..rows * k].to_vec(),
            scales: self.head.scales[part * rows * groups..][..rows * groups].to_vec(),
            ..self.head
        })
    }
    fn embedding(&self, token: u32) -> Result<Vec<f32>, String> {
        let d = TINY.hidden;
        Ok(self.embedding[token as usize * d..][..d].to_vec())
    }
}

/// Binary16 arithmetic against binary32: close, relative to the largest value.
fn close(what: &str, got: &[f32], want: &[f32], tolerance: f32) {
    assert_eq!(got.len(), want.len(), "{what}");
    let size = want.iter().fold(0.05f32, |m, v| m.max(v.abs()));
    let worst = got
        .iter()
        .zip(want)
        .map(|(g, w)| (g - w).abs())
        .fold(
            0.0f32,
            |m, e| if e.is_nan() { f32::INFINITY } else { m.max(e) },
        );
    println!("{what}: worst error {worst:.5} against values up to {size:.3}");
    assert!(worst <= tolerance * size, "{what}: {worst} against {size}");
}

const POLICIES: [CoreMlComputeUnits; 3] = [
    CoreMlComputeUnits::CpuAndGpu,
    CoreMlComputeUnits::CpuAndNeuralEngine,
    CoreMlComputeUnits::All,
];

#[test]
fn chunks_padding_and_single_steps_match_the_whole_model() {
    let tiny = Tiny::new();
    let layout = Layout {
        context: 24,
        chunk: 4,
    };
    let tokens: Vec<u32> = (0..24).map(|i| (i * 29 + 7) % TINY.vocab as u32).collect();
    for policy in POLICIES {
        let backend = CoreMlAccelerator::new_tosa_with_compute_units(policy).unwrap();
        let device = Device::new(&backend).unwrap();
        let mut model = Model::load(&device, &tiny, layout, |_, _| {}).unwrap();
        // Full chunks; a padded chunk (11 = 4+4+3); single steps for two; a
        // padded chunk again after them; and past the sliding window many times.
        for pass in 0..2 {
            let mut read = 0;
            for count in [11, 2, 1, 7, 1, 2] {
                let hidden = model.read(&tokens[read..read + count]).unwrap();
                read += count;
                assert_eq!(model.position(), read);
                let (want, scores) = tiny.reference(&tokens[..read]);
                let what = format!("{policy:?} pass {pass} after {read}");
                close(&what, &hidden, &want, 0.03);
                let got = model.scores(&hidden).unwrap();
                close(&format!("{what} scores"), &got, &scores, 0.05);
            }
            assert!(model.read(&[1]).is_err(), "read past its context");
            model.reset().unwrap();
        }
    }
}

#[test]
fn a_block_of_the_wrong_kind_is_refused() {
    let mut tiny = Tiny::new();
    tiny.blocks.swap(0, 1);
    assert!(matches!(tiny.blocks[0].mixer, Mixer::Attention { .. }));
    let backend = CoreMlAccelerator::new_tosa_with_compute_units(POLICIES[0]).unwrap();
    let device = Device::new(&backend).unwrap();
    let layout = Layout {
        context: 8,
        chunk: 4,
    };
    assert!(Model::load(&device, &tiny, layout, |_, _| {}).is_err());
}

#[test]
fn graphs_build_for_the_real_shape() {
    let mut random = Random(1);
    let config = vkore_lfm::config::LFM3_1_7B;
    let block = Block::random(&config, Kind::Conv, &mut random);
    assert!(graph::conv_block(&config, &block, 1).unwrap().len() > 60 << 20);
}
