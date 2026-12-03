//! The blocks as TOSA graphs.
//!
//! Slots follow the backends' rule: inputs in declared order, then outputs.
//! Shapes, with `M` new tokens, `C` cached ones, `G = heads / kv_heads`:
//!
//! - convolution block: `hidden [1,M,D]`, `state [1,width-1,D]` to
//!   `hidden [1,M,D]`, `fresh [1,M,D]`, the tokens' own convolution inputs, from
//!   which the host keeps the next state (so a chunk may end in padding);
//! - attention block: `hidden [1,M,D]`, `cos [1,M,head]`, `sin [1,M,head]`,
//!   `mask [1,C+M,G*M]`, `keys [kv,C,head]`, `values [kv,C,head]` to
//!   `hidden [1,M,D]`, `new keys [kv,M,head]`, `new values [kv,M,head]`.
//!
//! `cos`, `sin` and `mask` are binary32; everything else is binary16.

use half::f16;
use virtio_accel_tosa::{DType, Target};
use virtio_accel_tosa_build::{
    BuildError, OperatorKind, OwnedGraph, OwnedOperator, OwnedShape, OwnedTensor, quantized,
};

use crate::config::Config;
use crate::weights::{Block, Linear, Mixer};

/// The mixed integer and float profile the graphs declare.
pub const TARGET: Target = quantized::TARGET;

#[derive(Clone)]
struct Value {
    name: String,
    shape: Vec<i32>,
    dtype: DType,
}

struct Graph {
    graph: OwnedGraph<'static>,
    names: usize,
}

fn dims(shape: &[usize]) -> Vec<i32> {
    shape
        .iter()
        .map(|d| i32::try_from(*d).expect("a dimension fits i32"))
        .collect()
}

impl Graph {
    fn new(name: &str) -> Self {
        Self {
            graph: OwnedGraph::new(name.to_owned()),
            names: 0,
        }
    }

    fn name(&mut self) -> String {
        self.names += 1;
        format!("t{}", self.names)
    }

    fn tensor(&mut self, shape: Vec<i32>, dtype: DType) -> Value {
        let name = self.name();
        self.graph
            .push_tensor(OwnedTensor::new(name.clone(), shape.clone(), dtype));
        Value { name, shape, dtype }
    }

    fn input(&mut self, shape: &[usize], dtype: DType) -> Value {
        let value = self.tensor(dims(shape), dtype);
        self.graph.push_input(value.name.clone());
        value
    }

    fn op(&mut self, kind: OperatorKind, inputs: &[&str], output: &Value) {
        self.graph.push_operator(OwnedOperator::new(
            kind,
            inputs.iter().map(|name| (*name).to_owned()).collect(),
            vec![output.name.clone()],
        ));
    }

    fn apply(
        &mut self,
        kind: OperatorKind,
        inputs: &[&Value],
        shape: Vec<i32>,
        dtype: DType,
    ) -> Value {
        let output = self.tensor(shape, dtype);
        let names: Vec<&str> = inputs.iter().map(|v| v.name.as_str()).collect();
        self.op(kind, &names, &output);
        output
    }

    fn constant(&mut self, shape: Vec<i32>, dtype: DType, bytes: Vec<u8>) -> Value {
        let name = self.name();
        self.graph.push_tensor(OwnedTensor::constant(
            name.clone(),
            shape.clone(),
            dtype,
            bytes,
        ));
        let value = Value { name, shape, dtype };
        self.op(OperatorKind::Const, &[], &value);
        value
    }

    /// A binary32 or binary16 constant of one value, shaped to broadcast over `like`.
    fn scalar(&mut self, x: f32, like: &Value) -> Value {
        let shape = vec![1; like.shape.len()];
        let bytes = match like.dtype {
            DType::FP16 => f16::from_f32(x).to_le_bytes().to_vec(),
            _ => x.to_le_bytes().to_vec(),
        };
        self.constant(shape, like.dtype, bytes)
    }

    fn shape(&mut self, values: &[i32]) -> String {
        let name = self.name();
        self.graph.push_shape(OwnedShape::new(
            name.clone(),
            values.iter().map(|v| i64::from(*v)).collect(),
        ));
        self.graph.push_operator(OwnedOperator::new(
            OperatorKind::ConstShape,
            Vec::new(),
            vec![name.clone()],
        ));
        name
    }

    fn cast(&mut self, x: &Value, dtype: DType) -> Value {
        if x.dtype == dtype {
            return x.clone();
        }
        self.apply(OperatorKind::Cast, &[x], x.shape.clone(), dtype)
    }

    /// An elementwise operator, broadcasting dimensions of size one.
    fn pair(&mut self, kind: OperatorKind, a: &Value, b: &Value) -> Value {
        let shape = a
            .shape
            .iter()
            .zip(&b.shape)
            .map(|(a, b)| *a.max(b))
            .collect();
        self.apply(kind, &[a, b], shape, a.dtype)
    }

    fn add(&mut self, a: &Value, b: &Value) -> Value {
        self.pair(OperatorKind::Add, a, b)
    }

    fn sub(&mut self, a: &Value, b: &Value) -> Value {
        self.pair(OperatorKind::Sub, a, b)
    }

    fn mul(&mut self, a: &Value, b: &Value) -> Value {
        let shift = self.constant(vec![1], DType::INT8, vec![0]);
        let shape = a
            .shape
            .iter()
            .zip(&b.shape)
            .map(|(a, b)| *a.max(b))
            .collect();
        self.apply(OperatorKind::Mul, &[a, b, &shift], shape, a.dtype)
    }

    fn unary(&mut self, kind: OperatorKind, x: &Value) -> Value {
        self.apply(kind, &[x], x.shape.clone(), x.dtype)
    }

    fn reduce(&mut self, kind: OperatorKind, x: &Value, axis: usize) -> Value {
        let mut shape = x.shape.clone();
        shape[axis] = 1;
        self.apply(kind, &[x], shape, x.dtype)
    }

    fn reshape(&mut self, x: &Value, shape: &[usize]) -> Value {
        let shape = dims(shape);
        let target = self.shape(&shape);
        let output = self.tensor(shape, x.dtype);
        self.op(OperatorKind::Reshape, &[&x.name, &target], &output);
        output
    }

    fn transpose(&mut self, x: &Value, perm: [usize; 3]) -> Value {
        let shape = perm.iter().map(|axis| x.shape[*axis]).collect();
        let mut perms = [0; 6];
        for (slot, axis) in perms.iter_mut().zip(perm) {
            *slot = axis as i32;
        }
        self.apply(
            OperatorKind::Transpose { perms, rank: 3 },
            &[x],
            shape,
            x.dtype,
        )
    }

    /// `size` elements of `axis` from `start`, every other axis whole.
    fn slice(&mut self, x: &Value, axis: usize, start: usize, size: usize) -> Value {
        let mut begin = vec![0; x.shape.len()];
        let mut shape = x.shape.clone();
        begin[axis] = start as i32;
        shape[axis] = size as i32;
        let begin = self.shape(&begin);
        let extent = self.shape(&shape);
        let output = self.tensor(shape, x.dtype);
        self.op(OperatorKind::Slice, &[&x.name, &begin, &extent], &output);
        output
    }

    fn concat(&mut self, parts: &[&Value], axis: usize) -> Value {
        let mut shape = parts[0].shape.clone();
        shape[axis] = parts.iter().map(|p| p.shape[axis]).sum();
        let dtype = parts[0].dtype;
        self.apply(
            OperatorKind::Concat { axis: axis as i32 },
            parts,
            shape,
            dtype,
        )
    }

    /// `[B,H,W] x [B,W,C]`, accumulating in the result's type.
    fn matmul(&mut self, a: &Value, b: &Value) -> Value {
        let zero_a = self.constant(vec![1], a.dtype, vec![0; width(a.dtype)]);
        let zero_b = self.constant(vec![1], b.dtype, vec![0; width(b.dtype)]);
        let shape = vec![a.shape[0], a.shape[1], b.shape[2]];
        self.apply(
            OperatorKind::MatMul,
            &[a, b, &zero_a, &zero_b],
            shape,
            a.dtype,
        )
    }

    /// An integer-weight projection of `[1,M,inputs]`, in the pattern backends keep packed:
    /// `CAST(int8) * scale`, reshaped and transposed into a matrix product.
    fn project(&mut self, x: &Value, weights: &Linear) -> Value {
        let (n, k, group) = (weights.outputs, weights.inputs, weights.group);
        let groups = k / group;
        let stored = self.constant(
            dims(&[n, groups, group]),
            DType::INT8,
            weights.values.iter().map(|v| *v as u8).collect(),
        );
        let decoded = self.cast(&stored, DType::FP16);
        let scales = self.constant(
            dims(&[n, groups, 1]),
            DType::FP16,
            weights
                .scales
                .iter()
                .flat_map(|s| s.to_le_bytes())
                .collect(),
        );
        let scaled = self.mul(&decoded, &scales);
        let matrix = self.reshape(&scaled, &[1, n, k]);
        let matrix = self.transpose(&matrix, [0, 2, 1]);
        self.matmul(x, &matrix)
    }

    fn floats(&mut self, shape: &[usize], values: &[f32]) -> Value {
        self.constant(
            dims(shape),
            DType::FP32,
            values.iter().flat_map(|v| v.to_le_bytes()).collect(),
        )
    }

    /// Root mean square normalisation over the last axis, in binary32.
    fn norm(&mut self, x: &Value, weight: &[f32], eps: f32) -> Value {
        let wide = self.cast(x, DType::FP32);
        let square = self.mul(&wide, &wide);
        let sum = self.reduce(OperatorKind::ReduceSum { axis: 2 }, &square, 2);
        let inverse = self.scalar(1.0 / weight.len() as f32, &sum);
        let mean = self.mul(&sum, &inverse);
        let eps = self.scalar(eps, &mean);
        let mean = self.add(&mean, &eps);
        let scale = self.unary(OperatorKind::Rsqrt, &mean);
        let unit = self.mul(&wide, &scale);
        let weight = self.floats(&[1, 1, weight.len()], weight);
        let out = self.mul(&unit, &weight);
        self.cast(&out, x.dtype)
    }

    /// The second half of a block, shared by both kinds: the residual of the mixer,
    /// then the gated feed-forward network and its residual.
    fn feed(&mut self, config: &Config, block: &Block, input: &Value, mixed: &Value) -> Value {
        let eps = config.norm_eps;
        let mixed = self.norm(mixed, &block.mixer_post_norm, eps);
        let hidden = self.add(input, &mixed);
        let normed = self.norm(&hidden, &block.feed_norm, eps);
        let gate = self.project(&normed, &block.feed_gate);
        let open = self.unary(OperatorKind::Sigmoid, &gate);
        let gate = self.mul(&gate, &open);
        let up = self.project(&normed, &block.feed_up);
        let gated = self.mul(&gate, &up);
        let down = self.project(&gated, &block.feed_down);
        let down = self.norm(&down, &block.feed_post_norm, eps);
        self.add(&hidden, &down)
    }

    fn finish(mut self, outputs: &[&Value]) -> Result<Vec<u8>, BuildError> {
        for output in outputs {
            self.graph.push_output(output.name.clone());
        }
        self.graph.build(TARGET)
    }
}

fn width(dtype: DType) -> usize {
    if dtype == DType::FP32 { 4 } else { 2 }
}

/// A convolution block over `m` new tokens.
pub fn conv_block(config: &Config, block: &Block, m: usize) -> Result<Vec<u8>, BuildError> {
    let Mixer::Conv {
        input,
        taps,
        output,
    } = &block.mixer
    else {
        panic!("a convolution graph needs a convolution block");
    };
    let (d, history) = (config.hidden, config.conv_width - 1);
    let mut g = Graph::new("lfm3_conv");
    let hidden = g.input(&[1, m, d], DType::FP16);
    let state = g.input(&[1, history, d], DType::FP16);

    let normed = g.norm(&hidden, &block.mixer_norm, config.norm_eps);
    let projected = g.project(&normed, input);
    let b = g.slice(&projected, 2, 0, d);
    let c = g.slice(&projected, 2, d, d);
    let x = g.slice(&projected, 2, 2 * d, d);
    let fresh = g.mul(&b, &x);
    let line = g.concat(&[&state, &fresh], 1);
    let mut sum = None;
    for tap in 0..config.conv_width {
        let window = g.slice(&line, 1, tap, m);
        let weight = g.constant(
            dims(&[1, 1, d]),
            DType::FP16,
            (0..d)
                .flat_map(|channel| taps[channel * config.conv_width + tap].to_le_bytes())
                .collect(),
        );
        let term = g.mul(&window, &weight);
        sum = Some(match sum {
            Some(sum) => g.add(&sum, &term),
            None => term,
        });
    }
    let convolved = sum.expect("at least one tap");
    let gated = g.mul(&c, &convolved);
    let mixed = g.project(&gated, output);
    let result = g.feed(config, block, &hidden, &mixed);
    g.finish(&[&result, &fresh])
}

/// An attention block over `m` new tokens with room for `cached` earlier ones.
pub fn attention_block(
    config: &Config,
    block: &Block,
    m: usize,
    cached: usize,
) -> Result<Vec<u8>, BuildError> {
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
        panic!("an attention graph needs an attention block");
    };
    let (d, heads, kv, size) = (
        config.hidden,
        config.heads,
        config.kv_heads,
        config.head_dim,
    );
    let rows = heads / kv * m;
    let mut g = Graph::new("lfm3_attention");
    let hidden = g.input(&[1, m, d], DType::FP16);
    let cos = g.input(&[1, m, size], DType::FP32);
    let sin = g.input(&[1, m, size], DType::FP32);
    let mask = g.input(&[1, cached + m, rows], DType::FP32);
    let old_keys = g.input(&[kv, cached, size], DType::FP16);
    let old_values = g.input(&[kv, cached, size], DType::FP16);

    // Projects, splits into heads `[count, M, head]`, normalises where asked, rotates.
    let split = |g: &mut Graph, x: &Value, weights: &Linear, count: usize| {
        let flat = g.project(x, weights);
        let grid = g.reshape(&flat, &[m, count, size]);
        g.transpose(&grid, [1, 0, 2])
    };
    let rotate = |g: &mut Graph, x: &Value| {
        let x = g.cast(x, DType::FP32);
        let low = g.slice(&x, 2, 0, size / 2);
        let high = g.slice(&x, 2, size / 2, size / 2);
        let minus = g.scalar(-1.0, &high);
        let high = g.mul(&high, &minus);
        let turned = g.concat(&[&high, &low], 2);
        let a = g.mul(&x, &cos);
        let b = g.mul(&turned, &sin);
        g.add(&a, &b)
    };

    let normed = g.norm(&hidden, &block.mixer_norm, config.norm_eps);
    let q = split(&mut g, &normed, query, heads);
    let q = g.norm(&q, query_norm, config.norm_eps);
    let q = rotate(&mut g, &q);
    let k = split(&mut g, &normed, key, kv);
    let k = g.norm(&k, key_norm, config.norm_eps);
    let k = rotate(&mut g, &k);
    let new_values = split(&mut g, &normed, value, kv);
    let new_keys = g.cast(&k, DType::FP16);

    // Heads that share a key head sit in consecutive rows, so no key is repeated.
    let q = g.reshape(&q, &[kv, rows, size]);
    let q = g.transpose(&q, [0, 2, 1]);
    let wide_old = g.cast(&old_keys, DType::FP32);
    let scores_old = g.matmul(&wide_old, &q);
    let scores_new = g.matmul(&k, &q);
    // `[kv, C+M, rows]`: the softmax runs down axis 1.
    let scores = g.concat(&[&scores_old, &scores_new], 1);
    let scale = g.scalar((size as f32).powf(-0.5), &scores);
    let scores = g.mul(&scores, &scale);
    let scores = g.add(&scores, &mask);
    let most = g.reduce(
        OperatorKind::ReduceMax {
            axis: 1,
            nan_mode: virtio_accel_tosa::NanPropagationMode::PROPAGATE,
        },
        &scores,
        1,
    );
    let shifted = g.sub(&scores, &most);
    let raised = g.unary(OperatorKind::Exp, &shifted);
    let total = g.reduce(OperatorKind::ReduceSum { axis: 1 }, &raised, 1);
    let share = g.unary(OperatorKind::Reciprocal, &total);
    let weights = g.mul(&raised, &share);
    let weights = g.cast(&weights, DType::FP16);
    let over_old = g.slice(&weights, 1, 0, cached);
    let over_new = g.slice(&weights, 1, cached, m);
    let over_old = g.transpose(&over_old, [0, 2, 1]);
    let over_new = g.transpose(&over_new, [0, 2, 1]);
    let from_old = g.matmul(&over_old, &old_values);
    let from_new = g.matmul(&over_new, &new_values);
    let attended = g.add(&from_old, &from_new);
    let attended = g.reshape(&attended, &[heads, m, size]);

    let gates = g.project(&normed, gate);
    let gates = g.unary(OperatorKind::Sigmoid, &gates);
    // `[1,M,heads]` to `[heads,M,1]`.
    let gates = g.transpose(&gates, [2, 1, 0]);
    let attended = g.mul(&attended, &gates);
    let attended = g.transpose(&attended, [1, 0, 2]);
    let attended = g.reshape(&attended, &[1, m, heads * size]);
    let mixed = g.project(&attended, output);
    let result = g.feed(config, block, &hidden, &mixed);
    g.finish(&[&result, &new_keys, &new_values])
}

/// The last normalisation and the projection onto a run of the vocabulary, for
/// one token: `hidden [1,1,D]` to `logits [1,1,rows]`.
pub fn head(config: &Config, norm: &[f32], rows: &Linear) -> Result<Vec<u8>, BuildError> {
    let mut g = Graph::new("lfm3_head");
    let hidden = g.input(&[1, 1, config.hidden], DType::FP16);
    let normed = g.norm(&hidden, norm, config.norm_eps);
    let logits = g.project(&normed, rows);
    g.finish(&[&logits])
}
