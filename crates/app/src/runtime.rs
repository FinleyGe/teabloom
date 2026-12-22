use std::future::Future;

/// Cross-platform oneshot receiver returned by [`TokioBridge::spawn`].
#[cfg(not(target_family = "wasm"))]
pub type OneshotReceiver<T> = tokio::sync::oneshot::Receiver<T>;

/// Cross-platform oneshot receiver returned by [`TokioBridge::spawn`] on WASM.
#[cfg(target_family = "wasm")]
pub type OneshotReceiver<T> = futures::channel::oneshot::Receiver<T>;

/// Concurrently poll 2 futures on both native and WASM targets without depending on `tokio::join!`.
pub async fn join2<A, B>(a: impl Future<Output = A>, b: impl Future<Output = B>) -> (A, B) {
    futures::future::join(a, b).await
}

/// Concurrently poll 4 futures on both native and WASM targets without depending on `tokio::join!`.
pub async fn join4<A, B, C, D>(
    a: impl Future<Output = A>,
    b: impl Future<Output = B>,
    c: impl Future<Output = C>,
    d: impl Future<Output = D>,
) -> (A, B, C, D) {
    futures::future::join4(a, b, c, d).await
}

#[cfg(not(target_family = "wasm"))]
mod native_bridge {
    use std::future::Future;
    use std::sync::Arc;

    use teabloom_core::{ChangeReceiver, CoreService};
    use tokio::sync::oneshot;

    /// Dedicated multi-threaded Tokio runtime bridge.
    ///
    /// GPUI's `cx.background_executor()` does not run a Tokio reactor, so calling `sqlx`
    /// directly on GPUI's executor will panic at runtime. All async store I/O and realtime
    /// subscription tasks are dispatched onto this dedicated runtime and awaited from GPUI async tasks.
    #[derive(Clone)]
    pub struct TokioBridge {
        rt: Arc<tokio::runtime::Runtime>,
    }

    impl Default for TokioBridge {
        fn default() -> Self {
            Self::new()
        }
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
        ) -> teabloom_core::Result<Option<ChangeReceiver>> {
            let _guard = self.rt.enter();
            core.subscribe_changes()
        }
    }
}

#[cfg(target_family = "wasm")]
mod wasm_bridge {
    use std::future::Future;

    use futures::channel::oneshot;
    use teabloom_core::{ChangeReceiver, CoreService};

    /// Single-threaded browser async bridge backed by `wasm_bindgen_futures::spawn_local`.
    ///
    /// Keeps the same API surface as the native `TokioBridge` so `WorkspaceView` and panels
    /// dispatch `RemoteHttpStore` requests identically across desktop and web builds.
    #[derive(Clone, Default)]
    pub struct TokioBridge;

    impl TokioBridge {
        pub fn new() -> Self {
            Self
        }

        pub fn spawn<F, T>(&self, fut: F) -> oneshot::Receiver<T>
        where
            F: Future<Output = T> + 'static,
            T: 'static,
        {
            let (tx, rx) = oneshot::channel();
            wasm_bindgen_futures::spawn_local(async move {
                let result = fut.await;
                let _ = tx.send(result);
            });
            rx
        }

        /// Spawn a fire-and-forget async task on the browser microtask queue.
        pub fn spawn_detached<F>(&self, fut: F)
        where
            F: Future<Output = ()> + 'static,
        {
            wasm_bindgen_futures::spawn_local(fut);
        }

        /// Subscribe to realtime backend change events (`EventSource` SSE on WASM).
        pub fn subscribe_changes(
            &self,
            core: &CoreService,
        ) -> teabloom_core::Result<Option<ChangeReceiver>> {
            core.subscribe_changes()
        }
    }
}

#[cfg(not(target_family = "wasm"))]
pub use native_bridge::TokioBridge;

#[cfg(target_family = "wasm")]
pub use wasm_bridge::TokioBridge;
