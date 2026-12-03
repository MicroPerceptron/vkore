//! The model on Core ML, on a thread of its own.
//!
//! A loaded model borrows its accelerator, so it cannot be handed around. The
//! thread loads it, then answers one request at a time, and callers hold a
//! handle that is cheap to share. A request that is dropped is cancelled
//! between tokens; at most one more waits its turn.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::thread::JoinHandle;

use virtio_accel_coreml::{CoreMlAccelerator, CoreMlComputeUnits};

use crate::load;
use crate::model::{LAYOUT, Model};
use crate::run::Device;
use crate::session::{Failure, Generated, Request, Session};
use crate::tokenizer::Tokenizer;

/// The name the model is served under.
pub const NAME: &str = "lfm3-1.7b";

/// Which of the machine's processors Core ML may use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compute {
    /// The CPU and GPU: quicker to load, and what the measurements used.
    Gpu,
    /// The CPU and Neural Engine: lower memory, slower to load.
    NeuralEngine,
}

/// Where loading is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Loading { done: usize, all: usize },
    WarmingUp,
}

type Text = Box<dyn FnMut(&str) + Send>;
type Done = Box<dyn FnOnce(Result<Generated, Failure>) + Send>;

struct Work {
    request: Request,
    cancel: Arc<AtomicBool>,
    text: Text,
    done: Done,
}

/// Two requests are already in hand: one running and one waiting.
#[derive(Debug, PartialEq, Eq)]
pub struct Busy;

pub struct Engine {
    work: Option<SyncSender<Work>>,
    stopping: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

fn serve(
    path: PathBuf,
    compute: Compute,
    mut progress: impl FnMut(Stage),
    ready: &std::sync::mpsc::Sender<Result<(), String>>,
    queue: Receiver<Work>,
    stopping: &AtomicBool,
) -> Result<(), String> {
    let file = load::File::open(&path)?;
    let tokenizer = Tokenizer::from_gguf(file.gguf())?;
    let units = match compute {
        Compute::Gpu => CoreMlComputeUnits::CpuAndGpu,
        Compute::NeuralEngine => CoreMlComputeUnits::CpuAndNeuralEngine,
    };
    let backend = CoreMlAccelerator::new_tosa_with_compute_units(units)
        .map_err(|error| format!("{error:?}"))?;
    let device = Device::new(&backend)?;
    let mut model = Model::load(&device, file, LAYOUT, |done, all| {
        progress(Stage::Loading { done, all });
    })?;
    progress(Stage::WarmingUp);
    model.warm_up()?;
    let mut session = Session::new(model, tokenizer, LAYOUT.context, LAYOUT.chunk)?;
    let _ = ready.send(Ok(()));
    while let Ok(mut work) = queue.recv() {
        let cancel = work.cancel.clone();
        let check = move || cancel.load(Ordering::Relaxed) || stopping.load(Ordering::Relaxed);
        let result = if check() {
            Err(Failure::Cancelled)
        } else {
            session.run(&work.request, &check, &mut *work.text)
        };
        (work.done)(result);
    }
    Ok(())
}

impl Engine {
    /// Load the model at `path` and warm it up. This takes tens of seconds, and
    /// `progress` is told how far it is, from the model's own thread.
    pub fn start(
        path: PathBuf,
        compute: Compute,
        progress: impl FnMut(Stage) + Send + 'static,
    ) -> Result<Self, String> {
        let (work, queue) = sync_channel(1);
        let (ready, loaded) = std::sync::mpsc::channel();
        let stopping = Arc::new(AtomicBool::new(false));
        let flag = stopping.clone();
        let failed = ready.clone();
        let worker = std::thread::Builder::new()
            .name("vkore-lfm".into())
            .spawn(move || {
                if let Err(error) = serve(path, compute, progress, &ready, queue, &flag) {
                    let _ = failed.send(Err(error));
                }
            })
            .map_err(|error| error.to_string())?;
        match loaded.recv() {
            Ok(Ok(())) => Ok(Self {
                work: Some(work),
                stopping,
                worker: Some(worker),
            }),
            Ok(Err(error)) => {
                let _ = worker.join();
                Err(error)
            }
            Err(_) => {
                let _ = worker.join();
                Err("the model's thread stopped while loading".into())
            }
        }
    }

    /// Ask for a reply. `text` gets its words as they come and `done` its end,
    /// both on the model's thread, so neither may wait long. Setting `cancel`
    /// stops it between tokens; `done` is then told it was cancelled.
    pub fn submit(
        &self,
        request: Request,
        cancel: Arc<AtomicBool>,
        text: impl FnMut(&str) + Send + 'static,
        done: impl FnOnce(Result<Generated, Failure>) + Send + 'static,
    ) -> Result<(), Busy> {
        let Some(queue) = &self.work else {
            return Err(Busy);
        };
        queue
            .try_send(Work {
                request,
                cancel,
                text: Box::new(text),
                done: Box::new(done),
            })
            .map_err(|error| match error {
                TrySendError::Full(_) | TrySendError::Disconnected(_) => Busy,
            })
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Relaxed);
        self.work = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
