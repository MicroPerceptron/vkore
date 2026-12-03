//! A model that holds one conversation and answers it.
//!
//! Each request carries the whole conversation. What the model has already read
//! is kept: when a request continues exactly what was read, only the new tokens
//! are read, otherwise the model starts over. A sliding window and a
//! convolution state cannot be wound back, so a changed past cannot be reused.

use virtio_accel_core::Accelerator;

use crate::calls::{self, MAX_CALLS};
use crate::model::{Model, Weights};
use crate::prompt::{self, Call, Marks, Tool, Turn};
use crate::sample;
use crate::tokenizer::Tokenizer;

/// Tokens that must remain for a reply, or the request is refused.
const MIN_REPLY: usize = 64;

/// What to answer.
#[derive(Clone, Debug)]
pub struct Request {
    pub turns: Vec<Turn>,
    pub tools: Vec<Tool>,
    /// The most tokens the reply may hold.
    pub limit: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Finish {
    /// The model ended its reply.
    Stop,
    /// The reply reached the limit, or the end of the context.
    Length,
    /// The reply asks for function calls.
    Calls,
}

#[derive(Debug)]
pub struct Generated {
    pub text: String,
    pub calls: Vec<Call>,
    pub finish: Finish,
    pub prompt_tokens: usize,
    pub completion_tokens: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    Cancelled,
    /// The conversation leaves the model too little room to answer.
    TooLong {
        prompt: usize,
        context: usize,
    },
    Other(String),
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

pub struct Session<'a, 'd, A: Accelerator, W: Weights> {
    model: Model<'a, 'd, A, W>,
    tokenizer: Tokenizer,
    marks: Marks,
    context: usize,
    chunk: usize,
    /// The tokens the model has read, in order.
    fed: Vec<u32>,
}

/// The longest prefix of `bytes` that is whole characters, as text.
fn whole(bytes: &mut Vec<u8>) -> String {
    let end = match std::str::from_utf8(bytes) {
        Ok(_) => bytes.len(),
        Err(error) if error.error_len().is_none() => error.valid_up_to(),
        // Bytes that can never be text: show them as the replacement character.
        Err(_) => bytes.len(),
    };
    let text = String::from_utf8_lossy(&bytes[..end]).into_owned();
    bytes.drain(..end);
    text
}

impl<'a, 'd, A: Accelerator, W: Weights> Session<'a, 'd, A, W> {
    pub fn new(
        model: Model<'a, 'd, A, W>,
        tokenizer: Tokenizer,
        context: usize,
        chunk: usize,
    ) -> Result<Self, String> {
        let marks = Marks::new(&tokenizer)?;
        Ok(Self {
            model,
            tokenizer,
            marks,
            context,
            chunk: chunk.max(1),
            fed: Vec::new(),
        })
    }

    /// Read `tokens`, a chunk at a time so a request can be stopped between them.
    fn read(&mut self, tokens: &[u32], cancelled: &dyn Fn() -> bool) -> Result<Vec<f32>, Failure> {
        let mut hidden = Vec::new();
        for piece in tokens.chunks(self.chunk) {
            if cancelled() {
                return Err(Failure::Cancelled);
            }
            hidden = self.model.read(piece)?;
            self.fed.extend_from_slice(piece);
        }
        Ok(hidden)
    }

    /// Answer `request`. `text` is given the reply's words as they come, never
    /// those of a function call. `cancelled` is asked between tokens.
    pub fn run(
        &mut self,
        request: &Request,
        cancelled: &dyn Fn() -> bool,
        text: &mut dyn FnMut(&str),
    ) -> Result<Generated, Failure> {
        let result = self.generate(request, cancelled, text);
        if matches!(result, Err(Failure::Other(_))) {
            // What the model holds can no longer be trusted to match `fed`.
            self.fed.clear();
        }
        result
    }

    fn generate(
        &mut self,
        request: &Request,
        cancelled: &dyn Fn() -> bool,
        text: &mut dyn FnMut(&str),
    ) -> Result<Generated, Failure> {
        let ids = prompt::conversation(
            &self.tokenizer,
            &self.marks,
            &request.turns,
            &request.tools,
            false,
        )?;
        let room = self.context.saturating_sub(ids.len() + 1);
        if room < MIN_REPLY {
            return Err(Failure::TooLong {
                prompt: ids.len(),
                context: self.context,
            });
        }
        let limit = request.limit.clamp(1, room);

        let kept = self
            .fed
            .iter()
            .zip(&ids)
            .take_while(|(a, b)| a == b)
            .count();
        let mut hidden = if !self.fed.is_empty() && kept == self.fed.len() && kept < ids.len() {
            self.read(&ids[kept..], cancelled)?
        } else {
            self.model.reset()?;
            self.fed.clear();
            self.read(&ids, cancelled)?
        };

        let marks = self.marks;
        let mut seen = self.fed.clone();
        let mut made: Vec<u32> = Vec::new();
        let mut pending: Vec<u8> = Vec::new();
        let mut shown = String::new();
        let mut calling = false;
        let mut finish = Finish::Stop;
        loop {
            if cancelled() {
                return Err(Failure::Cancelled);
            }
            let token = sample::next(&self.model.scores(&hidden)?, &seen);
            if token == marks.end || token == marks.text_end {
                break;
            }
            made.push(token);
            seen.push(token);
            if token == marks.call {
                calling = true;
            }
            if !calling && !self.tokenizer.is_control(token) {
                pending.extend(self.tokenizer.decode(token));
                let words = whole(&mut pending);
                if !words.is_empty() {
                    text(&words);
                    shown.push_str(&words);
                }
            }
            if made.len() >= limit || self.model.position() + 1 >= self.context {
                finish = Finish::Length;
                break;
            }
            hidden = self.model.read(&[token])?;
            self.fed.push(token);
        }

        let reply = calls::parse(&self.tokenizer, &self.marks, &made);
        if !calling {
            // Bytes still held back are the end of the words.
            let rest = String::from_utf8_lossy(&std::mem::take(&mut pending)).into_owned();
            if !rest.is_empty() {
                text(&rest);
            }
        } else if reply.malformed {
            // What was withheld as a call turned out to be words.
            if let Some(rest) = reply.text.strip_prefix(shown.as_str()) {
                text(rest);
            }
        }
        if !reply.calls.is_empty() {
            finish = Finish::Calls;
        }
        debug_assert!(reply.calls.len() <= MAX_CALLS);
        Ok(Generated {
            text: reply.text,
            calls: reply.calls,
            finish,
            prompt_tokens: ids.len(),
            completion_tokens: made.len(),
        })
    }
}
