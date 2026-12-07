use std::future::Future;
use std::sync::Arc;

use teabloom_core::{RealtimeEvent, spawn_change_listener};
use tokio::sync::{mpsc, oneshot};

/// Dedicated multi-threaded Tokio runtime bridge.
///
/// GPUI's `cx.background_executor()` does not run a Tokio reactor, so calling `sqlx`
/// directly on GPUI's executor will panic at runtime. All PostgreSQL I/O and `PgListener`
/// tasks are dispatched onto this dedicated runtime and awaited from GPUI async tasks.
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

    /// Spawn a background `PgListener` task on the Tokio runtime and return its coalesced event stream.
    pub fn spawn_realtime(&self, database_url: String) -> mpsc::Receiver<RealtimeEvent> {
        let _guard = self.rt.enter();
        spawn_change_listener(database_url)
    }
}
