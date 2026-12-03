//! LFM3 as static tensor graphs.
//!
//! The model is 24 blocks, each either a gated short convolution or an
//! attention block, followed by a gated feed-forward network. Every block is one
//! TOSA program with 4-bit weights held as constants, so a backend runs a block
//! in one submission and may keep the weights packed. What changes from token to
//! token (activations, convolution state, the key and value caches, the position
//! rotation and the attention mask) is bound as buffers.
//!
//! [`reference`] computes the same blocks plainly in binary32, to check a
//! backend against. [`model`] runs them in order with their state, [`load`] reads
//! the published weights, and [`tokenizer`] and [`prompt`] turn text into tokens.

pub mod calls;
pub mod config;
#[cfg(target_os = "macos")]
pub mod engine;
pub mod gguf;
pub mod graph;
pub mod load;
pub mod model;
pub mod prompt;
pub mod reference;
pub mod run;
pub mod sample;
pub mod session;
pub mod tokenizer;
pub mod weights;

pub use config::{Attention, Config};
pub use weights::{Block, Linear};
