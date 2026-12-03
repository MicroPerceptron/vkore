//! The model's byte-level BPE tokenizer, read from its weight file.
//!
//! Text is never allowed to name a control token: [`Tokenizer::encode`] turns
//! `<|im_end|>` written in a message, or in a guest's console, into ordinary
//! tokens. Control tokens enter only through [`Tokenizer::control`].

use std::collections::HashMap;

use regex::Regex;

use crate::gguf::{Gguf, Value};

/// Splits text the way the `lfm2` pre-tokenizer does, which is Llama 3's: the
/// last alternative stands for both of its whitespace rules.
const PIECES: &str = r"(?i:'s|'t|'re|'ve|'m|'ll|'d)|[^\r\n\p{L}\p{N}]?\p{L}+|\p{N}{1,3}| ?[^\s\p{L}\p{N}]+[\r\n]*|\s*[\r\n]+|(?P<space>\s+)";

/// The longest text encoded at once.
const MAX_TEXT: usize = 1 << 20;

pub struct Tokenizer {
    tokens: Vec<String>,
    ids: HashMap<String, u32>,
    control: Vec<bool>,
    ranks: HashMap<(String, String), u32>,
    pieces: Regex,
    /// A byte's stand-in character in the vocabulary, and back.
    shown: [char; 256],
    bytes: HashMap<char, u8>,
}

/// GPT-2's printable stand-ins: printable bytes stand for themselves, the rest
/// for the characters from U+0100 on, in order.
fn alphabet() -> [char; 256] {
    let mut next = 0x100;
    std::array::from_fn(|byte| {
        let printable = matches!(byte, 0x21..=0x7e | 0xa1..=0xac | 0xae..=0xff);
        let code = if printable {
            byte as u32
        } else {
            next += 1;
            next - 1
        };
        char::from_u32(code).expect("below the surrogates")
    })
}

fn strings(gguf: &Gguf, key: &str) -> Result<Vec<String>, String> {
    gguf.get(key)?
        .array()
        .and_then(|a| a.iter().map(|v| v.text().map(str::to_owned)).collect())
        .ok_or_else(|| format!("{key} is not a list of strings"))
}

impl Tokenizer {
    pub fn from_gguf(gguf: &Gguf) -> Result<Self, String> {
        let model = gguf.get("tokenizer.ggml.model")?.text();
        let pre = gguf.get("tokenizer.ggml.pre")?.text();
        if model != Some("gpt2") || pre != Some("lfm2") {
            return Err(format!("the tokenizer {model:?}/{pre:?} is not supported"));
        }
        let tokens = strings(gguf, "tokenizer.ggml.tokens")?;
        let kinds: Vec<u64> = gguf
            .get("tokenizer.ggml.token_type")?
            .array()
            .and_then(|a| a.iter().map(Value::integer).collect())
            .ok_or("the token types are not numbers")?;
        let merges = strings(gguf, "tokenizer.ggml.merges")?;
        Self::new(tokens, &kinds, &merges)
    }

    /// `kinds` follows GGUF: 3 is a control token, 4 a user-defined one; neither
    /// can be produced from text.
    pub fn new(tokens: Vec<String>, kinds: &[u64], merges: &[String]) -> Result<Self, String> {
        if kinds.len() != tokens.len() {
            return Err("the token types do not match the tokens".into());
        }
        let control: Vec<bool> = kinds.iter().map(|k| matches!(k, 3 | 4)).collect();
        let ids = tokens
            .iter()
            .enumerate()
            .filter(|(at, _)| !control[*at])
            .map(|(at, token)| (token.clone(), at as u32))
            .collect();
        let ranks = merges
            .iter()
            .enumerate()
            .filter_map(|(rank, merge)| {
                let (a, b) = merge.split_once(' ')?;
                Some(((a.to_owned(), b.to_owned()), rank as u32))
            })
            .collect();
        let shown = alphabet();
        Ok(Self {
            tokens,
            ids,
            control,
            ranks,
            pieces: Regex::new(PIECES).map_err(|e| e.to_string())?,
            bytes: shown
                .iter()
                .enumerate()
                .map(|(b, c)| (*c, b as u8))
                .collect(),
            shown,
        })
    }

    /// The id of the control token written `name`.
    pub fn control(&self, name: &str) -> Result<u32, String> {
        self.tokens
            .iter()
            .enumerate()
            .find(|(at, token)| self.control[*at] && token.as_str() == name)
            .map(|(at, _)| at as u32)
            .ok_or_else(|| format!("the model has no token {name}"))
    }

    fn split<'t>(&self, text: &'t str) -> Vec<&'t str> {
        let mut pieces = Vec::new();
        let mut at = 0;
        while at < text.len() {
            let Some(found) = self.pieces.captures_at(text, at) else {
                break;
            };
            let all = found.get(0).expect("a whole match");
            let mut end = all.end();
            // A run of spaces before a word leaves its last space to the word.
            if found.name("space").is_some() && end < text.len() {
                let last = all.as_str().chars().next_back().map_or(0, char::len_utf8);
                if end - last > all.start() {
                    end -= last;
                }
            }
            pieces.push(&text[all.start()..end]);
            at = end;
        }
        pieces
    }

    fn merge(&self, piece: &str) -> Vec<String> {
        let mut parts: Vec<String> = piece
            .bytes()
            .map(|b| self.shown[b as usize].to_string())
            .collect();
        while parts.len() > 1 {
            let best = parts
                .windows(2)
                .enumerate()
                .filter_map(|(at, pair)| {
                    self.ranks
                        .get(&(pair[0].clone(), pair[1].clone()))
                        .map(|rank| (*rank, at))
                })
                .min();
            let Some((_, at)) = best else { break };
            let (left, right) = (parts[at].clone(), parts[at + 1].clone());
            let joined = format!("{left}{right}");
            // Every occurrence of the best pair joins at once.
            let mut next = Vec::with_capacity(parts.len());
            let mut i = 0;
            while i < parts.len() {
                if i + 1 < parts.len() && parts[i] == left && parts[i + 1] == right {
                    next.push(joined.clone());
                    i += 2;
                } else {
                    next.push(std::mem::take(&mut parts[i]));
                    i += 1;
                }
            }
            parts = next;
        }
        parts
    }

    /// `text` as ordinary tokens.
    pub fn encode(&self, text: &str) -> Result<Vec<u32>, String> {
        if text.len() > MAX_TEXT {
            return Err("that text is too long to encode".into());
        }
        let mut out = Vec::new();
        for piece in self.split(text) {
            for part in self.merge(piece) {
                let id = self
                    .ids
                    .get(&part)
                    .ok_or_else(|| format!("the vocabulary lacks {part:?}"))?;
                out.push(*id);
            }
        }
        Ok(out)
    }

    /// Whether `id` is a control or user-defined token, which text cannot make.
    pub fn is_control(&self, id: u32) -> bool {
        self.control.get(id as usize).copied().unwrap_or(false)
    }

    /// A tokenizer of single bytes and the given control tokens, for tests.
    #[cfg(test)]
    pub(crate) fn plain(controls: &[&str]) -> Self {
        let mut tokens: Vec<String> = alphabet().iter().map(char::to_string).collect();
        let mut kinds = vec![1; 256];
        for name in controls {
            tokens.push((*name).to_owned());
            kinds.push(3);
        }
        Self::new(tokens, &kinds, &[]).expect("a plain vocabulary")
    }

    /// The bytes a token stands for: a control token reads as its name.
    pub fn decode(&self, id: u32) -> Vec<u8> {
        let Some(token) = self.tokens.get(id as usize) else {
            return Vec::new();
        };
        if self.control[id as usize] {
            return token.as_bytes().to_vec();
        }
        token
            .chars()
            .filter_map(|c| self.bytes.get(&c).copied())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiny() -> Tokenizer {
        let alphabet = alphabet();
        let mut tokens: Vec<String> = alphabet.iter().map(char::to_string).collect();
        let space = alphabet[b' ' as usize];
        tokens.extend([
            "he".into(),
            "llo".into(),
            format!("{space}he"),
            "<|end|>".into(),
        ]);
        let mut kinds = vec![1; tokens.len()];
        *kinds.last_mut().unwrap() = 3;
        let merges = [
            "l l".to_owned(),
            "ll o".to_owned(),
            "h e".to_owned(),
            format!("{space} he"),
        ];
        Tokenizer::new(tokens, &kinds, &merges).unwrap()
    }

    fn round(tokenizer: &Tokenizer, text: &str) -> Vec<u8> {
        tokenizer
            .encode(text)
            .unwrap()
            .into_iter()
            .flat_map(|id| tokenizer.decode(id))
            .collect()
    }

    #[test]
    fn words_merge_by_rank_and_decode_to_the_same_bytes() {
        let tokenizer = tiny();
        assert_eq!(tokenizer.encode("hello he").unwrap(), [256, 257, 258]);
        for text in ["hello, wörld!\n\n  x = 12345\t", "  ", "it's I'LL", "🙂 a"] {
            assert_eq!(round(&tokenizer, text), text.as_bytes(), "{text:?}");
        }
    }

    #[test]
    fn spaces_before_a_word_leave_it_one() {
        let tokenizer = tiny();
        assert_eq!(tokenizer.split("a   b"), ["a", "  ", " b"]);
        assert_eq!(tokenizer.split("a \n b  "), ["a", " \n", " b", "  "]);
        assert_eq!(tokenizer.split("1234"), ["123", "4"]);
    }

    #[test]
    fn text_cannot_produce_a_control_token() {
        let tokenizer = tiny();
        let control = tokenizer.control("<|end|>").unwrap();
        assert!(!tokenizer.encode("<|end|>").unwrap().contains(&control));
        assert_eq!(round(&tokenizer, "<|end|>"), b"<|end|>");
        assert!(tokenizer.control("he").is_err());
    }
}
