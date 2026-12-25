//! Small safe wrapper around the Swift Foundation Models bridge.
//!
//! All unsafe Rust in the crate is confined to this module. The C ABI owns
//! returned strings until `rla_string_free`, and session handles are retained
//! by Swift from create until exactly one destroy call in `Drop`.

use std::{
    ffi::{c_char, c_void, CStr, CString},
    pin::Pin,
    ptr,
    sync::Arc,
    task::{Context, Poll},
    thread,
};

use async_trait::async_trait;
use futures_core::Stream;
use tokio::sync::mpsc;

use super::{worker, Backend, BackendSession, ResponseStream};
use crate::{
    AiResponse, Availability, AvailabilityReason, BackendInfo, BackendKind, Capabilities,
    GenerationConfig, LocalAiError, Result,
};

extern "C" {
    fn rla_apple_availability(detail: *mut *mut c_char) -> i32;
    fn rla_apple_capabilities() -> u32;
    fn rla_apple_model_metadata(name: *mut *mut c_char) -> i32;
    fn rla_apple_session_create(
        instructions: *const c_char,
        error: *mut *mut c_char,
    ) -> *mut c_void;
    fn rla_apple_session_add(session: *mut c_void, text: *const c_char) -> i32;
    fn rla_apple_session_generate(
        session: *mut c_void,
        temperature: f64,
        top_p: f64,
        maximum_tokens: i32,
        output: *mut *mut c_char,
        error: *mut *mut c_char,
    ) -> i32;
    fn rla_apple_session_stream(
        session: *mut c_void,
        temperature: f64,
        top_p: f64,
        maximum_tokens: i32,
        context: *mut c_void,
        callback: extern "C" fn(*mut c_void, *const c_char) -> i32,
        error: *mut *mut c_char,
    ) -> i32;
    fn rla_apple_session_discard(opaque: *mut c_void);
    fn rla_apple_session_cancel(session: *mut c_void);
    fn rla_apple_session_destroy(session: *mut c_void);
    fn rla_apple_count_tokens(
        text: *const c_char,
        output: *mut u64,
        error: *mut *mut c_char,
    ) -> i32;
    fn rla_string_free(value: *mut c_char);
}

pub(crate) fn platform_backend() -> Arc<dyn Backend> {
    Arc::new(AppleBackend)
}

struct AppleBackend;

#[async_trait]
impl Backend for AppleBackend {
    fn info(&self) -> BackendInfo {
        BackendInfo {
            kind: BackendKind::AppleFoundationModels,
            name: "Apple Foundation Models".into(),
            system_managed_model: true,
        }
    }

    async fn availability(&self) -> Availability {
        let mut detail = ptr::null_mut();
        // SAFETY: Swift writes either null or one owned C string to `detail`.
        let code = unsafe { rla_apple_availability(&mut detail) };
        let detail = take_string(detail);
        if code == 0 {
            Availability::available().with_detail(detail.unwrap_or_else(|| "ready".into()))
        } else {
            Availability::unavailable(match code {
                1 => AvailabilityReason::UnsupportedOsVersion,
                2 => AvailabilityReason::UnsupportedHardware,
                3 => AvailabilityReason::SystemFeatureDisabled,
                4 => AvailabilityReason::ModelNotReady,
                _ => AvailabilityReason::BackendFailure,
            })
            .with_detail(detail.unwrap_or_else(|| "Apple Foundation Models is unavailable".into()))
        }
    }

    async fn capabilities(&self) -> Capabilities {
        // SAFETY: Pure Swift function with no arguments or borrowed memory.
        let bits = unsafe { rla_apple_capabilities() };
        Capabilities {
            text_generation: bits & (1 << 0) != 0,
            streaming: bits & (1 << 1) != 0,
            structured_output: bits & (1 << 2) != 0,
            tool_calling: bits & (1 << 3) != 0,
            token_counting: bits & (1 << 4) != 0,
            cancellation: bits & (1 << 5) != 0,
            concurrent_sessions: bits & (1 << 6) != 0,
            system_managed_model: bits & (1 << 7) != 0,
            vision: false,
        }
    }

    async fn model_metadata(&self) -> Option<crate::ModelMetadata> {
        let mut name = ptr::null_mut();
        // SAFETY: Swift writes null or one owned C string to the live out-pointer.
        let code = unsafe { rla_apple_model_metadata(&mut name) };
        let display_name = take_string(name)?;
        use crate::{AppleModelVariant as Variant, ModelMetadataSource as Source};
        let (variant, source) = match code {
            1 => (Variant::Core2, Some(Source::OsVersion)),
            2 => (Variant::Core21, Some(Source::OsVersion)),
            3 => (Variant::Core3, Some(Source::Runtime)),
            4 => (Variant::CoreAdvanced3, Some(Source::Runtime)),
            5 => (Variant::Unknown, Some(Source::Runtime)),
            6 => (Variant::Unknown, None),
            _ => return None,
        };
        Some(crate::ModelMetadata {
            variant,
            display_name,
            source,
        })
    }

    async fn open_session(&self, instructions: Option<&str>) -> Result<Arc<dyn BackendSession>> {
        let instructions = optional_c_string(instructions)?;
        let mut error = ptr::null_mut();
        // SAFETY: pointers remain valid for the call; Swift retains the handle.
        let handle = unsafe {
            rla_apple_session_create(
                instructions.as_ref().map_or(ptr::null(), |v| v.as_ptr()),
                &mut error,
            )
        };
        if handle.is_null() {
            return Err(backend_error(take_string(error)));
        }
        Ok(Arc::new(AppleSession {
            handle: Arc::new(SessionHandle(handle)),
        }))
    }
}

struct AppleSession {
    handle: Arc<SessionHandle>,
}

/// Owns one retained Swift session. Blocking native calls hold a clone of the
/// `Arc`, so the session cannot be destroyed while Swift is still using it,
/// even if the Rust future awaiting the call is dropped.
struct SessionHandle(*mut c_void);

// SAFETY: the Swift object serializes mutable prompt/task state with NSLock and
// is released with thread-safe reference counting. Foundation Models sessions
// are Sendable and reject overlapping requests with an error. The Rust session
// lease normally prevents those; an abandoned generation can still be winding
// down when the next one starts, which Swift reports as a backend error.
unsafe impl Send for SessionHandle {}
// SAFETY: same synchronization and generation-lease invariant as above.
unsafe impl Sync for SessionHandle {}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        // SAFETY: this is the sole destroy call for the retained handle, and
        // no native call can be running: each one holds an `Arc` clone.
        unsafe { rla_apple_session_destroy(self.0) };
    }
}

/// Cancels the native generation if the awaiting future is dropped before it
/// completes, so an abandoned request does not keep the model busy.
struct CancelOnDrop {
    handle: Arc<SessionHandle>,
    armed: bool,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            // SAFETY: the session handle is kept live by `self.handle`.
            unsafe { rla_apple_session_cancel(self.handle.0) };
        }
    }
}

async fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    worker::run_blocking(BackendKind::AppleFoundationModels, work).await
}

#[async_trait]
impl BackendSession for AppleSession {
    async fn add_query_chunk(&self, chunk: &str) -> Result<()> {
        let chunk = CString::new(chunk)
            .map_err(|_| LocalAiError::InvalidConfig("query contains a NUL byte".into()))?;
        // SAFETY: the session is live and the string is valid for this call.
        if unsafe { rla_apple_session_add(self.handle.0, chunk.as_ptr()) } == 0 {
            Ok(())
        } else {
            Err(backend_error(None))
        }
    }

    async fn discard_pending(&self) -> Result<()> {
        // SAFETY: session handle remains live through `&self`.
        unsafe { rla_apple_session_discard(self.handle.0) };
        Ok(())
    }

    async fn generate(&self, config: GenerationConfig) -> Result<AiResponse> {
        let (temperature, top_p, maximum_tokens) = native_options(&config);
        let handle = self.handle.clone();
        let mut guard = CancelOnDrop {
            handle: self.handle.clone(),
            armed: true,
        };
        let result = run_blocking(move || {
            let mut output = ptr::null_mut();
            let mut error = ptr::null_mut();
            // SAFETY: `handle` keeps the session alive for the whole call, and
            // the out-pointers are valid locals.
            let code = unsafe {
                rla_apple_session_generate(
                    handle.0,
                    temperature,
                    top_p,
                    maximum_tokens,
                    &mut output,
                    &mut error,
                )
            };
            if code == 0 {
                Ok(AiResponse::text(take_string(output).unwrap_or_default()))
            } else {
                Err(native_error(take_string(error)))
            }
        })
        .await;
        guard.armed = false;
        result
    }

    async fn generate_stream(&self, config: GenerationConfig) -> Result<ResponseStream> {
        let (temperature, top_p, maximum_tokens) = native_options(&config);
        let (sender, receiver) = mpsc::channel(64);
        let handle = self.handle.clone();
        thread::Builder::new()
            .name("rust_local_ai-apple-stream".into())
            .spawn(move || {
                let deltas = sender.clone();
                let mut error = ptr::null_mut();
                // SAFETY: `handle` keeps the session alive for the whole call.
                // `context` points at `deltas`, which outlives the call, and
                // Swift only uses it synchronously inside `deliver_delta`.
                let code = unsafe {
                    rla_apple_session_stream(
                        handle.0,
                        temperature,
                        top_p,
                        maximum_tokens,
                        &deltas as *const DeltaSender as *mut c_void,
                        deliver_delta,
                        &mut error,
                    )
                };
                if code != 0 {
                    let error = native_error(take_string(error));
                    // A receiver that is gone stopped the stream on purpose.
                    if !(matches!(error, LocalAiError::Cancelled) && sender.is_closed()) {
                        let _ = sender.blocking_send(Err(error));
                    }
                }
            })
            .map_err(|e| backend_error(Some(format!("failed to start stream thread: {e}"))))?;
        Ok(Box::pin(ReceiverStream {
            receiver,
            cancel: CancelOnDrop {
                handle: self.handle.clone(),
                armed: true,
            },
        }))
    }

    async fn cancel(&self) -> Result<()> {
        // SAFETY: session handle remains live through `&self`.
        unsafe { rla_apple_session_cancel(self.handle.0) };
        Ok(())
    }

    async fn count_tokens(&self, text: &str) -> Result<u64> {
        let text = CString::new(text)
            .map_err(|_| LocalAiError::InvalidConfig("text contains a NUL byte".into()))?;
        run_blocking(move || {
            let mut output = 0;
            let mut error = ptr::null_mut();
            // SAFETY: input/output pointers are valid for the duration of the call.
            let code = unsafe { rla_apple_count_tokens(text.as_ptr(), &mut output, &mut error) };
            if code == 0 {
                Ok(output)
            } else {
                Err(backend_error(take_string(error)))
            }
        })
        .await
    }

    async fn close(&self) -> Result<()> {
        // Native ownership ends in Drop after the safe session becomes terminal.
        Ok(())
    }
}

type DeltaSender = mpsc::Sender<Result<String>>;

/// Called by Swift, synchronously, for each streamed text delta.
extern "C" fn deliver_delta(context: *mut c_void, delta: *const c_char) -> i32 {
    if context.is_null() || delta.is_null() {
        return 1;
    }
    // SAFETY: `context` is the `DeltaSender` borrowed by the stream thread for
    // the duration of `rla_apple_session_stream`; `delta` is a NUL-terminated
    // string Swift keeps alive for this call.
    let (sender, delta) = unsafe {
        (
            &*(context as *const DeltaSender),
            CStr::from_ptr(delta).to_string_lossy().into_owned(),
        )
    };
    match sender.blocking_send(Ok(delta)) {
        Ok(()) => 0,
        Err(_) => 1,
    }
}

/// Streams deltas from the native thread; cancels Swift if dropped early.
struct ReceiverStream {
    receiver: mpsc::Receiver<Result<String>>,
    cancel: CancelOnDrop,
}

impl Stream for ReceiverStream {
    type Item = Result<String>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let item = self.receiver.poll_recv(cx);
        if matches!(item, Poll::Ready(None)) {
            // Fully consumed: dropping the stream must not cancel anything.
            self.cancel.armed = false;
        }
        item
    }
}

fn native_options(config: &GenerationConfig) -> (f64, f64, i32) {
    (
        config.temperature.map_or(-1.0, f64::from),
        config.top_p.map_or(-1.0, f64::from),
        config
            .max_output_tokens
            .map_or(-1, |value| i32::try_from(value).unwrap_or(i32::MAX)),
    )
}

fn native_error(message: Option<String>) -> LocalAiError {
    if message.as_deref() == Some("CANCELLED") {
        LocalAiError::Cancelled
    } else {
        backend_error(message)
    }
}

fn optional_c_string(value: Option<&str>) -> Result<Option<CString>> {
    value
        .map(|value| {
            CString::new(value)
                .map_err(|_| LocalAiError::InvalidConfig("instructions contain a NUL byte".into()))
        })
        .transpose()
}

fn take_string(value: *mut c_char) -> Option<String> {
    if value.is_null() {
        return None;
    }
    // SAFETY: bridge strings are NUL-terminated allocations from `strdup`.
    let result = unsafe { CStr::from_ptr(value) }
        .to_string_lossy()
        .into_owned();
    // SAFETY: each bridge allocation is released exactly once here.
    unsafe { rla_string_free(value) };
    Some(result)
}

fn backend_error(message: Option<String>) -> LocalAiError {
    LocalAiError::Backend {
        backend: BackendKind::AppleFoundationModels,
        message: message.unwrap_or_else(|| "Apple Foundation Models call failed".into()),
    }
}
