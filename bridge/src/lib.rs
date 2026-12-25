#![deny(unsafe_op_in_unsafe_fn)]
#![doc = include_str!("../README.md")]

use std::{
    collections::HashMap,
    future::Future,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, MutexGuard, OnceLock, PoisonError,
    },
    time::Duration,
};

use rust_local_ai::{LocalAiModel, LocalAiSession, ResponseStream};
use serde_json::{json, Value};
use tokio::{runtime::Runtime, sync::Notify};

mod ffi;
mod protocol;

pub use ffi::{ula_abi_version, ula_call, ula_string_free, UlaCallback, ABI_VERSION};
pub use protocol::BridgeError;
use protocol::{snake, Backend, Config, Request};

/// What a request sends back: any number of `Chunk`s (only for `stream`),
/// then exactly one `Done` or `Error`.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Chunk(String),
    Done(Value),
    Error(BridgeError),
}

type Outcome = Result<Value, BridgeError>;
type Emit = Arc<dyn Fn(Event) + Send + Sync>;

/// Models, sessions and the runtime that drives them. Bindings share the
/// process-wide [`Bridge::global`].
pub struct Bridge {
    runtime: Runtime,
    state: Arc<State>,
}

#[derive(Default)]
struct State {
    next_id: AtomicU64,
    models: Mutex<HashMap<u64, LocalAiModel>>,
    sessions: Mutex<HashMap<u64, Arc<Session>>>,
}

struct Session {
    inner: LocalAiSession,
    defaults: Config,
    /// The running turn's stop signal. Set before the request returns to the
    /// caller, so a `cancel` sent right after `generate` cannot miss it.
    turn: Mutex<Option<Arc<Notify>>>,
    idle: Notify,
}

/// Marks the session busy until dropped.
struct Turn {
    session: Arc<Session>,
    stop: Arc<Notify>,
}

impl Drop for Turn {
    fn drop(&mut self) {
        *lock(&self.session.turn) = None;
        self.session.idle.notify_waiters();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Bridge {
    pub fn new() -> std::io::Result<Self> {
        Ok(Self {
            runtime: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("rust_local_ai-bridge")
                .enable_time()
                .build()?,
            state: Arc::default(),
        })
    }

    /// The process-wide bridge, started on first use.
    pub fn global() -> Result<&'static Bridge, BridgeError> {
        static GLOBAL: OnceLock<Result<Bridge, String>> = OnceLock::new();
        GLOBAL
            .get_or_init(|| Bridge::new().map_err(|error| error.to_string()))
            .as_ref()
            .map_err(|error| BridgeError::new("backend", format!("no async runtime: {error}")))
    }

    /// Starts `request` and returns immediately. `emit` is called from other
    /// threads, one event at a time and in order.
    pub fn call(&self, request: &str, emit: impl Fn(Event) + Send + Sync + 'static) {
        let emit: Emit = Arc::new(emit);
        let request = match serde_json::from_str(request) {
            Ok(request) => request,
            Err(error) => {
                return self.run(emit, async move {
                    Err(BridgeError::new("invalid_config", error.to_string()))
                })
            }
        };
        let state = self.state.clone();
        match request {
            // These touch the turn state now, in the caller's order.
            Request::Generate {
                session,
                prompt,
                config,
            } => {
                let turn = state.begin(session);
                self.run(emit, async move { generate(turn?, prompt, config).await })
            }
            Request::Stream {
                session,
                prompt,
                config,
            } => {
                let turn = state.begin(session);
                let chunks = emit.clone();
                self.run(
                    emit,
                    async move { stream(turn?, prompt, config, &chunks).await },
                )
            }
            Request::Cancel { session } => {
                let result = state.session(session).map(|session| {
                    let turn = lock(&session.turn);
                    if let Some(stop) = turn.as_ref() {
                        stop.notify_one();
                    }
                    json!({ "cancelled": turn.is_some() })
                });
                self.run(emit, async move { result })
            }
            Request::CloseSession { session } => {
                // Unregistered now, so nothing can start on it any more.
                let session = lock(&state.sessions).remove(&session);
                self.run(emit, async move {
                    match session {
                        Some(session) => close(&session).await,
                        None => Ok(Value::Null),
                    }
                })
            }
            other => self.run(emit, async move { state.handle(other).await }),
        }
    }

    fn run(&self, emit: Emit, work: impl Future<Output = Outcome> + Send + 'static) {
        let work = self.runtime.spawn(work);
        self.runtime.spawn(async move {
            // A panic must still finish the request, or the caller hangs.
            emit(match work.await {
                Ok(Ok(value)) => Event::Done(value),
                Ok(Err(error)) => Event::Error(error),
                Err(error) => Event::Error(BridgeError::new("backend", error.to_string())),
            })
        });
    }
}

impl State {
    fn id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn model(&self, id: u64) -> Result<LocalAiModel, BridgeError> {
        lock(&self.models)
            .get(&id)
            .cloned()
            .ok_or_else(|| rust_local_ai::LocalAiError::ModelClosed.into())
    }

    fn session(&self, id: u64) -> Result<Arc<Session>, BridgeError> {
        lock(&self.sessions)
            .get(&id)
            .cloned()
            .ok_or_else(|| rust_local_ai::LocalAiError::SessionClosed.into())
    }

    fn begin(&self, id: u64) -> Result<Turn, BridgeError> {
        let session = self.session(id)?;
        let stop = Arc::new(Notify::new());
        {
            let mut turn = lock(&session.turn);
            if turn.is_some() {
                return Err(rust_local_ai::LocalAiError::SessionBusy.into());
            }
            *turn = Some(stop.clone());
        }
        Ok(Turn { session, stop })
    }

    async fn handle(&self, request: Request) -> Outcome {
        match request {
            Request::OpenModel {
                backend,
                model,
                base_url,
                snap,
            } => {
                let model = open_model(backend, model, base_url, snap).await?;
                let id = self.id();
                lock(&self.models).insert(id, model);
                Ok(json!({ "model": id }))
            }
            Request::Status { model } => {
                let model = self.model(model)?;
                let availability = model.availability().await;
                let capabilities = model.capabilities().await;
                let backend = model.backend();
                Ok(json!({
                    "backend": {
                        "kind": snake(&backend.kind),
                        "name": backend.name,
                        "system_managed_model": backend.system_managed_model,
                    },
                    "availability": availability_json(&availability),
                    "capabilities": capabilities,
                }))
            }
            Request::Prepare { model } => {
                Ok(availability_json(&self.model(model)?.prepare().await?))
            }
            Request::CloseModel { model } => {
                if let Some(model) = lock(&self.models).remove(&model) {
                    model.close();
                }
                Ok(Value::Null)
            }
            Request::OpenSession {
                model,
                instructions,
                config,
            } => {
                let inner = self
                    .model(model)?
                    .open_session(instructions.as_deref())
                    .await?;
                let capabilities = inner.capabilities();
                let id = self.id();
                lock(&self.sessions).insert(
                    id,
                    Arc::new(Session {
                        inner,
                        defaults: config,
                        turn: Mutex::new(None),
                        idle: Notify::new(),
                    }),
                );
                Ok(json!({ "session": id, "capabilities": capabilities }))
            }
            Request::Add { session, text } => {
                self.session(session)?.inner.add_query_chunk(&text).await?;
                Ok(Value::Null)
            }
            Request::CountTokens { session, text } => {
                let tokens = self.session(session)?.inner.count_tokens(&text).await?;
                Ok(json!({ "tokens": tokens }))
            }
            Request::Generate { .. }
            | Request::Stream { .. }
            | Request::Cancel { .. }
            | Request::CloseSession { .. } => unreachable!("handled in Bridge::call"),
        }
    }
}

fn availability_json(availability: &rust_local_ai::Availability) -> Value {
    json!({
        "available": availability.available,
        "reason": availability.reason.as_ref().map(snake),
        "detail": availability.detail,
    })
}

async fn open_model(
    backend: Backend,
    model: Option<String>,
    base_url: Option<String>,
    snap: Option<String>,
) -> Result<LocalAiModel, BridgeError> {
    let invalid = |message: &str| BridgeError::new("invalid_config", message);
    // An option the chosen backend would ignore is a mistake worth reporting.
    let takes_model = matches!(backend, Backend::OpenaiCompatible | Backend::Ollama);
    if model.is_some() && !takes_model {
        return Err(invalid("model applies to openai_compatible and ollama"));
    }
    if base_url.is_some() != matches!(backend, Backend::OpenaiCompatible) {
        return Err(invalid("base_url is for openai_compatible, which needs it"));
    }
    if snap.is_some() != matches!(backend, Backend::InferenceSnap) {
        return Err(invalid("snap is for inference_snap, which needs it"));
    }
    match backend {
        Backend::Auto => Ok(rust_local_ai::detect().await?),
        Backend::Ollama => Ok(rust_local_ai::ollama(model.as_deref())?),
        Backend::OpenaiCompatible => Ok(rust_local_ai::openai_compatible(
            base_url.as_deref().unwrap_or_default(),
            model.as_deref(),
        )?),
        #[cfg(target_os = "linux")]
        Backend::InferenceSnap => Ok(rust_local_ai::inference_snap(
            snap.as_deref().unwrap_or_default(),
        )),
        #[cfg(not(target_os = "linux"))]
        Backend::InferenceSnap => Err(invalid("inference snaps exist only on Linux")),
        #[cfg(feature = "testing")]
        Backend::Fake => Ok(rust_local_ai::testing::FakeBackend::default().model()),
        #[cfg(not(feature = "testing"))]
        Backend::Fake => Err(invalid("this build has no fake backend")),
    }
}

/// How often a stopping turn repeats its cancel. A backend that had not
/// started yet when the first one arrived would otherwise miss it.
const CANCEL_RETRY: Duration = Duration::from_millis(50);

/// Runs `work` to its end, asking the backend to cancel once `turn` is told to
/// stop. Waiting for the end means the session is free when this returns.
async fn until_stopped<T>(turn: &Turn, work: impl Future<Output = T>) -> Result<T, BridgeError> {
    tokio::pin!(work);
    tokio::select! {
        biased;
        _ = turn.stop.notified() => {}
        value = &mut work => return Ok(value),
    }
    let session = &turn.session.inner;
    if session.capabilities().cancellation {
        loop {
            let _ = session.cancel().await;
            tokio::select! {
                _ = &mut work => break,
                _ = tokio::time::sleep(CANCEL_RETRY) => {}
            }
        }
    }
    Err(rust_local_ai::LocalAiError::Cancelled.into())
}

async fn generate(turn: Turn, prompt: Option<String>, config: Config) -> Outcome {
    let session = &turn.session;
    let config = config.resolve(&session.defaults);
    let inline = prompt.is_some();
    let result = until_stopped(&turn, async {
        if let Some(prompt) = prompt {
            session.inner.add_query_chunk(&prompt).await?;
        }
        session.inner.generate(config).await
    });
    Ok(json!(settle(&turn, inline, result.await).await?))
}

async fn stream(turn: Turn, prompt: Option<String>, config: Config, emit: &Emit) -> Outcome {
    let session = &turn.session;
    let config = config.resolve(&session.defaults);
    let inline = prompt.is_some();
    let result = until_stopped(&turn, async {
        if let Some(prompt) = prompt {
            session.inner.add_query_chunk(&prompt).await?;
        }
        let mut chunks = session.inner.generate_stream(config).await?;
        while let Some(chunk) = next(&mut chunks).await {
            emit(Event::Chunk(chunk?));
        }
        Ok::<_, rust_local_ai::LocalAiError>(())
    });
    settle(&turn, inline, result.await).await?;
    Ok(Value::Null)
}

/// Forgets a failed turn whose prompt came with the request: the caller still
/// has it, and sending it again must not ask twice. Text sent with `add`
/// stays, so `generate` without a prompt can retry it.
async fn settle<T>(
    turn: &Turn,
    inline: bool,
    result: Result<rust_local_ai::Result<T>, BridgeError>,
) -> Result<T, BridgeError> {
    let result = result.and_then(|result| result.map_err(BridgeError::from));
    if inline && result.is_err() {
        // The turn's own error is the one worth reporting.
        let _ = turn.session.inner.discard_pending().await;
    }
    result
}

async fn next(stream: &mut ResponseStream) -> Option<rust_local_ai::Result<String>> {
    std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await
}

/// Stops a running turn, waits for it, then closes the session.
async fn close(session: &Session) -> Outcome {
    loop {
        let idle = session.idle.notified();
        tokio::pin!(idle);
        idle.as_mut().enable();
        let running = lock(&session.turn).clone();
        match running {
            Some(stop) => stop.notify_one(),
            None => break,
        }
        idle.await;
    }
    session.inner.close().await?;
    Ok(Value::Null)
}
