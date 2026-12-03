//! Programs and buffers on any virtio-accel backend.

use std::fmt::Debug;
use std::time::{Duration, Instant};

use virtio_accel_core::{
    Accelerator, AccessMode, BackendError, BindingRef, BufferDesc, BufferRange, BufferUsage,
    ByteSink, ByteSource, ContextDesc, EventState, MemoryDomain, QueueDesc, SubmitFailure, Timeout,
};

use crate::graph::TARGET;

/// The longest one submission may take.
const DEADLINE: Duration = Duration::from_secs(120);

fn fail(error: impl Debug) -> String {
    format!("{error:?}")
}

/// Bytes of a length known only at run time, as the backend takes them.
#[derive(Debug)]
struct Source<'a>(&'a [u8]);

#[derive(Debug)]
struct Sink<'a>(&'a mut [u8]);

impl ByteSource for Source<'_> {
    fn len(&self) -> u64 {
        self.0.len() as u64
    }
    fn read_at(&self, offset: u64, target: &mut [u8]) -> Result<(), BackendError> {
        ByteSource::read_at(self.0, offset, target)
    }
    fn as_contiguous(&self) -> Option<&[u8]> {
        Some(self.0)
    }
}

impl ByteSink for Sink<'_> {
    fn len(&self) -> u64 {
        self.0.len() as u64
    }
    fn write_at(&mut self, offset: u64, source: &[u8]) -> Result<(), BackendError> {
        ByteSink::write_at(&mut *self.0, offset, source)
    }
    fn as_contiguous_mut(&mut self) -> Option<&mut [u8]> {
        Some(&mut *self.0)
    }
}

/// One context and queue on a backend. Dropping what it made releases the native
/// objects and memory; nothing here calls the backend's own unload and free,
/// which a runtime that reloads must.
pub struct Device<'a, A: Accelerator> {
    backend: &'a A,
    context: A::Context,
    queue: A::Queue,
}

/// A buffer of a fixed length, zeroed when made, that any program may read or
/// write, one submission at a time.
pub struct Buffer<A: Accelerator> {
    raw: A::Buffer,
    bytes: usize,
}

impl<A: Accelerator> Buffer<A> {
    pub fn len(&self) -> usize {
        self.bytes
    }

    pub fn is_empty(&self) -> bool {
        self.bytes == 0
    }
}

impl<'a, A: Accelerator> Device<'a, A> {
    pub fn new(backend: &'a A) -> Result<Self, String> {
        let context = backend
            .create_context(ContextDesc::default())
            .map_err(fail)?;
        let queue = backend
            .create_queue(&context, QueueDesc::default())
            .map_err(fail)?;
        Ok(Self {
            backend,
            context,
            queue,
        })
    }

    pub fn load(&self, graph: &[u8]) -> Result<A::Program, String> {
        let model = virtio_accel_tosa::parse(graph).map_err(fail)?;
        let artifact = model.artifact_ref(TARGET, u64::MAX).map_err(fail)?;
        self.backend
            .load_program(&self.context, artifact)
            .map_err(fail)
    }

    pub fn buffer(&self, bytes: usize) -> Result<Buffer<A>, String> {
        let usage = BufferUsage::TRANSFER_SOURCE
            | BufferUsage::TRANSFER_DESTINATION
            | BufferUsage::PROGRAM_INPUT
            | BufferUsage::PROGRAM_OUTPUT;
        let desc =
            BufferDesc::new(bytes as u64, 16 * 1024, MemoryDomain::Shared, usage).map_err(fail)?;
        let (raw, _) = self
            .backend
            .allocate_buffer(&self.context, desc)
            .map_err(fail)?
            .into_parts();
        Ok(Buffer { raw, bytes })
    }

    pub fn write(&self, buffer: &mut Buffer<A>, offset: usize, bytes: &[u8]) -> Result<(), String> {
        self.backend
            .write_buffer(&mut buffer.raw, offset as u64, &Source(bytes))
            .map_err(fail)
    }

    pub fn read(&self, buffer: &Buffer<A>, offset: usize, bytes: usize) -> Result<Vec<u8>, String> {
        let mut data = vec![0; bytes];
        self.backend
            .read_buffer(&buffer.raw, offset as u64, &mut Sink(&mut data))
            .map_err(fail)?;
        Ok(data)
    }

    /// Submit `program` once and wait for it. Each binding gives a slot the first
    /// bytes of a buffer; slots follow the order given, inputs first.
    pub fn run(
        &self,
        program: &A::Program,
        inputs: &[(&Buffer<A>, usize)],
        outputs: &[(&Buffer<A>, usize)],
    ) -> Result<(), String> {
        let bindings = inputs
            .iter()
            .map(|binding| (binding, AccessMode::Read))
            .chain(outputs.iter().map(|binding| (binding, AccessMode::Write)))
            .enumerate()
            .map(|(slot, ((buffer, bytes), access))| {
                Ok(BindingRef {
                    slot: slot as u32,
                    buffer: &buffer.raw,
                    range: BufferRange::new(0, *bytes as u64).map_err(fail)?,
                    access,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        let event = self
            .backend
            .submit(&self.queue, program, &bindings, Timeout::Infinite)
            .map_err(|failure| match failure {
                SubmitFailure::Rejected(error) | SubmitFailure::Indeterminate { error, .. } => {
                    fail(error)
                }
            })?;
        let began = Instant::now();
        let result = loop {
            match self.backend.poll_event(&event).map_err(fail)? {
                EventState::Complete => break Ok(()),
                EventState::Failed(error) => break Err(fail(error)),
                EventState::Cancelled => break Err("cancelled".into()),
                EventState::Pending if began.elapsed() < DEADLINE => std::hint::spin_loop(),
                EventState::Pending => break Err("the backend did not finish in time".into()),
            }
        };
        if self.backend.destroy_event(event).is_err() {
            return Err("the backend would not release an event".into());
        }
        result
    }
}
