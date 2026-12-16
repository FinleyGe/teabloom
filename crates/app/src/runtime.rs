use std::future::Future;
use std::sync::Arc;

use teabloom_core::{CoreService, RealtimeEvent};
use tokio::sync::{mpsc, oneshot};

/// Dedicated multi-threaded Tokio runtime bridge.
///
/// GPUI's `cx.background_executor()` does not run a Tokio reactor, so calling `sqlx`
/// directly on GPUI's executor will panic at runtime. All async store I/O and realtime
/// subscription tasks are dispatched onto this dedicated runtime and awaited from GPUI async tasks.
#[derive(Clone)]
pub struct TokioBridge {
    rt: Arc<tokio::runtime::Runtime>,
}

impl TokioBridge {
    pub fn new() -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("teabloom-tokio")
            .enable_all()
            .build()
            .expect("failed to start dedicated Tokio runtime");
        Self { rt: Arc::new(rt) }
    }

    pub fn spawn<F, T>(&self, fut: F) -> oneshot::Receiver<T>
    where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        self.rt.spawn(async move {
            let result = fut.await;
            let _ = tx.send(result);
        });
        rx
    }

    /// Spawn a fire-and-forget async task on the dedicated Tokio runtime.
    pub fn spawn_detached<F>(&self, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.rt.spawn(fut);
    }

    /// Execute a short future synchronously on the dedicated Tokio runtime (used for zero-I/O
    /// in-memory Demo cold start / fallback).
    pub fn block_on<F: Future>(&self, fut: F) -> F::Output {
        self.rt.block_on(fut)
    }

    /// Subscribe to realtime backend change events via [`CoreService::subscribe_changes`] on the
    /// dedicated Tokio runtime. Returns `Ok(None)` when the active backend does not push external
    /// change notifications (e.g. `InMemoryStore`).
    pub fn subscribe_changes(
        &self,
        core: &CoreService,
    ) -> teabloom_core::Result<Option<mpsc::Receiver<RealtimeEvent>>> {
        let _guard = self.rt.enter();
        core.subscribe_changes()
    }
}
