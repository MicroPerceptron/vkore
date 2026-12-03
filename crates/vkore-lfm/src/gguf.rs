//! A bounded reader of the GGUF files model weights are published in.
//!
//! The file is untrusted: every count, length and offset is checked against a
//! limit and the file's own size before anything is allocated or read.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read, Seek};
use std::os::unix::fs::FileExt;
use std::path::Path;

const MAX_ENTRIES: u64 = 4096;
const MAX_TENSORS: u64 = 4096;
const MAX_STRING: u64 = 1 << 20;
const MAX_ARRAY: u64 = 1 << 21;
/// All the metadata's strings and array elements together.
const MAX_METADATA: u64 = 64 << 20;
const MAX_DIMENSIONS: u32 = 4;

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Unsigned(u64),
    Signed(i64),
    Float(f64),
    Bool(bool),
    Text(String),
    Array(Vec<Value>),
}

impl Value {
    pub fn integer(&self) -> Option<u64> {
        match self {
            Value::Unsigned(v) => Some(*v),
            Value::Signed(v) => u64::try_from(*v).ok(),
            Value::Bool(v) => Some(u64::from(*v)),
            _ => None,
        }
    }

    pub fn float(&self) -> Option<f64> {
        match self {
            Value::Float(v) => Some(*v),
            _ => None,
        }
    }

    pub fn text(&self) -> Option<&str> {
        match self {
            Value::Text(v) => Some(v),
            _ => None,
        }
    }

    pub fn array(&self) -> Option<&[Value]> {
        match self {
            Value::Array(v) => Some(v),
            _ => None,
        }
    }
}

/// An element format the model uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    F32,
    F16,
    /// 32 four-bit weights to a binary16 scale, 18 bytes.
    Q4_0,
    /// 256 six-bit weights in 210 bytes, a scale to every 16.
    Q6K,
}

impl Format {
    /// Elements and bytes of one block.
    pub fn block(self) -> (u64, u64) {
        match self {
            Format::F32 => (1, 4),
            Format::F16 => (1, 2),
            Format::Q4_0 => (32, 18),
            Format::Q6K => (256, 210),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Tensor {
    /// Innermost first: `[inputs, outputs]` for a projection.
    pub dims: Vec<u64>,
    pub kind: u32,
    offset: u64,
}

impl Tensor {
    pub fn format(&self) -> Option<Format> {
        match self.kind {
            0 => Some(Format::F32),
            1 => Some(Format::F16),
            2 => Some(Format::Q4_0),
            14 => Some(Format::Q6K),
            _ => None,
        }
    }
}

pub struct Gguf {
    file: File,
    length: u64,
    data: u64,
    metadata: HashMap<String, Value>,
    tensors: HashMap<String, Tensor>,
}

struct Cursor {
    reader: BufReader<File>,
    spent: u64,
}

impl Cursor {
    fn bytes<const N: usize>(&mut self) -> Result<[u8; N], String> {
        let mut bytes = [0; N];
        self.reader
            .read_exact(&mut bytes)
            .map_err(|e| format!("the file ends early: {e}"))?;
        Ok(bytes)
    }

    fn u32(&mut self) -> Result<u32, String> {
        self.bytes().map(u32::from_le_bytes)
    }

    fn u64(&mut self) -> Result<u64, String> {
        self.bytes().map(u64::from_le_bytes)
    }

    fn spend(&mut self, amount: u64) -> Result<(), String> {
        self.spent = self.spent.saturating_add(amount);
        if self.spent > MAX_METADATA {
            return Err("the file's metadata is too large".into());
        }
        Ok(())
    }

    fn text(&mut self) -> Result<String, String> {
        let length = self.u64()?;
        if length > MAX_STRING {
            return Err("a string in the file is too long".into());
        }
        self.spend(length + 32)?;
        let mut bytes = vec![0; length as usize];
        self.reader
            .read_exact(&mut bytes)
            .map_err(|e| format!("the file ends early: {e}"))?;
        // Token pieces may split a character.
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn value(&mut self, kind: u32, depth: u8) -> Result<Value, String> {
        use Value::{Array, Bool, Float, Signed, Unsigned};
        Ok(match kind {
            0 => Unsigned(self.bytes::<1>()?[0].into()),
            1 => Signed(i8::from_le_bytes(self.bytes()?).into()),
            2 => Unsigned(u16::from_le_bytes(self.bytes()?).into()),
            3 => Signed(i16::from_le_bytes(self.bytes()?).into()),
            4 => Unsigned(self.u32()?.into()),
            5 => Signed(i32::from_le_bytes(self.bytes()?).into()),
            6 => Float(f32::from_le_bytes(self.bytes()?).into()),
            7 => Bool(self.bytes::<1>()?[0] != 0),
            8 => Value::Text(self.text()?),
            9 if depth == 0 => {
                let element = self.u32()?;
                let count = self.u64()?;
                if count > MAX_ARRAY {
                    return Err("an array in the file is too long".into());
                }
                self.spend(count * 8)?;
                let mut values = Vec::new();
                for _ in 0..count {
                    values.push(self.value(element, depth + 1)?);
                }
                Array(values)
            }
            10 => Unsigned(self.u64()?),
            11 => Signed(i64::from_le_bytes(self.bytes()?)),
            12 => Float(f64::from_le_bytes(self.bytes()?)),
            _ => return Err(format!("the file holds a value of unknown type {kind}")),
        })
    }
}

impl Gguf {
    pub fn open(path: &Path) -> Result<Self, String> {
        let fail = |e: std::io::Error| format!("{}: {e}", path.display());
        let file = File::open(path).map_err(fail)?;
        let length = file.metadata().map_err(fail)?.len();
        let mut cursor = Cursor {
            reader: BufReader::new(file.try_clone().map_err(fail)?),
            spent: 0,
        };
        if &cursor.bytes::<4>()? != b"GGUF" {
            return Err("not a GGUF file".into());
        }
        let version = cursor.u32()?;
        if !(2..=3).contains(&version) {
            return Err(format!("GGUF version {version} is not supported"));
        }
        let (tensor_count, entry_count) = (cursor.u64()?, cursor.u64()?);
        if tensor_count > MAX_TENSORS || entry_count > MAX_ENTRIES {
            return Err("the file declares too many entries".into());
        }
        let mut metadata = HashMap::new();
        for _ in 0..entry_count {
            let key = cursor.text()?;
            let kind = cursor.u32()?;
            let value = cursor.value(kind, 0)?;
            metadata.insert(key, value);
        }
        let mut tensors = HashMap::new();
        for _ in 0..tensor_count {
            let name = cursor.text()?;
            let rank = cursor.u32()?;
            if rank == 0 || rank > MAX_DIMENSIONS {
                return Err(format!("tensor {name} has {rank} dimensions"));
            }
            let dims = (0..rank)
                .map(|_| cursor.u64())
                .collect::<Result<Vec<_>, _>>()?;
            let kind = cursor.u32()?;
            let offset = cursor.u64()?;
            tensors.insert(name, Tensor { dims, kind, offset });
        }
        let alignment = metadata
            .get("general.alignment")
            .and_then(Value::integer)
            .unwrap_or(32);
        if !alignment.is_power_of_two() || alignment > 1 << 20 {
            return Err("the file's alignment is not usable".into());
        }
        let end = cursor.reader.stream_position().map_err(fail)?;
        Ok(Self {
            file,
            length,
            data: end.next_multiple_of(alignment),
            metadata,
            tensors,
        })
    }

    pub fn get(&self, key: &str) -> Result<&Value, String> {
        self.metadata
            .get(key)
            .ok_or_else(|| format!("the file does not say {key}"))
    }

    pub fn integer(&self, key: &str) -> Result<u64, String> {
        self.get(key)?
            .integer()
            .ok_or_else(|| format!("{key} is not a number"))
    }

    pub fn tensor(&self, name: &str) -> Result<&Tensor, String> {
        self.tensors
            .get(name)
            .ok_or_else(|| format!("the file has no tensor {name}"))
    }

    /// `rows` rows of a tensor from `first`, which must have the format and inner
    /// length given.
    pub fn rows(
        &self,
        name: &str,
        format: Format,
        inner: u64,
        first: u64,
        rows: u64,
    ) -> Result<Vec<u8>, String> {
        let tensor = self.tensor(name)?;
        if tensor.format() != Some(format) {
            return Err(format!("tensor {name} is not stored as {format:?}"));
        }
        let outer = tensor.dims[1..]
            .iter()
            .try_fold(1u64, |a, b| a.checked_mul(*b));
        let (elements, bytes) = format.block();
        if tensor.dims[0] != inner || !inner.is_multiple_of(elements) {
            return Err(format!(
                "tensor {name} has an unexpected shape {:?}",
                tensor.dims
            ));
        }
        if outer.is_none_or(|outer| first.checked_add(rows).is_none_or(|end| end > outer)) {
            return Err(format!("tensor {name} has no such rows"));
        }
        let width = inner / elements * bytes;
        let start = first
            .checked_mul(width)
            .and_then(|skip| self.data.checked_add(tensor.offset)?.checked_add(skip));
        let size = rows.checked_mul(width);
        let (Some(start), Some(size)) = (start, size) else {
            return Err(format!("tensor {name} is larger than any file"));
        };
        if start.checked_add(size).is_none_or(|end| end > self.length) {
            return Err(format!("tensor {name} runs past the end of the file"));
        }
        let mut data = vec![0; usize::try_from(size).map_err(|_| "too large")?];
        self.file
            .read_exact_at(&mut data, start)
            .map_err(|e| format!("tensor {name}: {e}"))?;
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn text(out: &mut Vec<u8>, value: &str) {
        out.extend_from_slice(&(value.len() as u64).to_le_bytes());
        out.extend_from_slice(value.as_bytes());
    }

    /// One metadata entry and one `[2, 2]` binary32 tensor.
    fn sample() -> Vec<u8> {
        let mut out = b"GGUF".to_vec();
        out.extend_from_slice(&3u32.to_le_bytes());
        out.extend_from_slice(&1u64.to_le_bytes());
        out.extend_from_slice(&1u64.to_le_bytes());
        text(&mut out, "answer");
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&42u32.to_le_bytes());
        text(&mut out, "t");
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&2u64.to_le_bytes());
        out.extend_from_slice(&2u64.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes());
        out.resize(out.len().next_multiple_of(32), 0);
        out.extend((0..4).flat_map(|i| (i as f32).to_le_bytes()));
        out
    }

    fn open(bytes: &[u8], tag: &str) -> Result<Gguf, String> {
        let path = std::env::temp_dir().join(format!("vkore-gguf-{tag}-{}", std::process::id()));
        File::create(&path).unwrap().write_all(bytes).unwrap();
        let result = Gguf::open(&path);
        std::fs::remove_file(path).unwrap();
        result
    }

    #[test]
    fn rows_are_read_and_bounds_kept() {
        let file = open(&sample(), "ok").unwrap();
        assert_eq!(file.integer("answer").unwrap(), 42);
        let second = file.rows("t", Format::F32, 2, 1, 1).unwrap();
        assert_eq!(&second[..4], &2.0f32.to_le_bytes());
        assert!(file.rows("t", Format::F32, 2, 1, 2).is_err());
        assert!(file.rows("t", Format::F32, 4, 0, 1).is_err());
        assert!(file.rows("t", Format::Q4_0, 2, 0, 1).is_err());
        assert!(file.rows("u", Format::F32, 2, 0, 1).is_err());
    }

    #[test]
    fn hostile_counts_and_truncations_are_refused() {
        let good = sample();
        for end in 0..good.len() - 16 {
            // Cut anywhere in the header or tensor table: never a panic.
            if let Ok(file) = open(&good[..end], "cut") {
                assert!(file.rows("t", Format::F32, 2, 0, 2).is_err());
            }
        }
        let mut huge = good.clone();
        huge[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(open(&huge, "tensors").is_err());
        let mut long = good.clone();
        long[24..32].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(open(&long, "string").is_err());
    }
}
