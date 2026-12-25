//! Windows: the system language model through the Windows App SDK
//! `LanguageModel` API (Phi Silica, being replaced by Aion Instruct).
//!
//! Microsoft gates this API at runtime: it needs a Copilot+ PC (NPU) or a
//! supported GPU, a current Windows 11 build, and a process with package
//! identity that declares the `systemAIModels` capability. Windows App SDK
//! 2.6.4 and later no longer need a Limited Access Feature unlock. Every gate
//! is reported through [`Availability`]; nothing here assumes readiness from
//! the OS version.
//!
//! `LanguageModel` is stateless per call, so the session keeps the transcript
//! and replays it, like flutter_local_ai's Windows host. Streaming uses the
//! operation's progress callback; structured output uses
//! `GenerateStructuredJsonResponseAsync` (Windows App SDK 2.3+).

#[allow(clippy::all, unused_qualifications, missing_docs)]
#[rustfmt::skip]
mod bindings;

use std::{
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    task::{Context, Poll},
    thread,
    time::Duration,
};

use async_trait::async_trait;
use futures_core::Stream;
use tokio::sync::mpsc;
use windows_core::{RuntimeType, HRESULT, HSTRING};

use self::bindings::{
    Microsoft::Windows::AI::{
        AIFeatureReadyResultState, AIFeatureReadyState,
        Text::{
            GenerateStructuredJsonResponseStatus, LanguageModel, LanguageModelOptions,
            LanguageModelResponseStatus,
        },
    },
    Windows::Foundation::{
        AsyncOperationProgressHandler, AsyncStatus, IAsyncOperation, IAsyncOperationWithProgress,
    },
};
use super::{worker, Backend, BackendSession, ResponseStream};
use crate::{
    AiResponse, Availability, AvailabilityReason, BackendInfo, BackendKind, Capabilities,
    GenerationConfig, LocalAiError, ResponseFormat, Result,
};

const KIND: BackendKind = BackendKind::WindowsAi;
const REGDB_E_CLASSNOTREG: HRESULT = HRESULT(0x8004_0154_u32 as i32);
const E_NOINTERFACE: HRESULT = HRESULT(0x8000_4002_u32 as i32);
/// Used for `ResponseFormat::Json`, which asks for any JSON object.
const ANY_OBJECT_SCHEMA: &str = r#"{"type":"object"}"#;

pub(crate) fn platform_backend() -> Arc<dyn Backend> {
    Arc::new(WindowsAiBackend {
        model_name: Arc::new(Mutex::new(None)),
    })
}

struct WindowsAiBackend {
    /// `ModelName`/`ModelVersion` (Windows App SDK 2.7+), learned the first
    /// time a model is created, so `info()` can tell Phi Silica from its
    /// successor without loading the model eagerly.
    model_name: Arc<Mutex<Option<String>>>,
}

#[async_trait]
impl Backend for WindowsAiBackend {
    fn info(&self) -> BackendInfo {
        let name = match self.model_name.lock().expect("model name lock").as_deref() {
            Some(model) => format!("Windows AI ({model})"),
            None => "Windows AI language model".into(),
        };
        BackendInfo {
            kind: KIND,
            name,
            system_managed_model: true,
        }
    }

    async fn availability(&self) -> Availability {
        worker::run_blocking(KIND, || Ok(availability_now()))
            .await
            .unwrap_or_else(|error| {
                Availability::unavailable(AvailabilityReason::BackendFailure)
                    .with_detail(error.to_string())
            })
    }

    async fn capabilities(&self) -> Capabilities {
        Capabilities {
            text_generation: true,
            streaming: true,
            structured_output: true,
            cancellation: true,
            concurrent_sessions: true,
            system_managed_model: true,
            ..Capabilities::default()
        }
    }

    async fn prepare(&self) -> Result<Availability> {
        worker::run_blocking(KIND, || {
            let operation = LanguageModel::EnsureReadyAsync().map_err(win_error)?;
            let result = wait(&operation, &AtomicBool::new(false))?;
            match result.Status().map_err(win_error)? {
                AIFeatureReadyResultState::Success => Ok(()),
                _ => Err(backend_error(format!(
                    "Windows AI preparation failed: {} ({})",
                    result
                        .ErrorDisplayText()
                        .map(|t| t.to_string())
                        .unwrap_or_default(),
                    result
                        .ExtendedError()
                        .map(|code| format!("{:#010X}", code.0))
                        .unwrap_or_default()
                ))),
            }
        })
        .await?;
        Ok(self.availability().await)
    }

    async fn open_session(&self, instructions: Option<&str>) -> Result<Arc<dyn BackendSession>> {
        let transcript = match instructions.filter(|i| !i.is_empty()) {
            Some(instructions) => format!("{instructions}\n\n"),
            None => String::new(),
        };
        Ok(Arc::new(WindowsAiSession {
            shared: Arc::new(Shared {
                transcript: Mutex::new(Transcript {
                    answered: transcript.len(),
                    text: transcript,
                }),
                cancelled: AtomicBool::new(false),
                model_name: self.model_name.clone(),
            }),
        }))
    }
}

const NOT_INSTALLED: &str = "the Windows language model is not installed yet. Call \
    LocalAiModel::prepare() only with the user's consent: Windows downloads it (several GB on \
    GPU devices) through Windows Update. Users can remove it later in Settings > System > \
    AI Components.";

fn availability_now() -> Availability {
    match LanguageModel::GetReadyState() {
        Ok(AIFeatureReadyState::Ready) => Availability::available(),
        Ok(AIFeatureReadyState::NotReady) => {
            Availability::unavailable(AvailabilityReason::ModelNotReady).with_detail(NOT_INSTALLED)
        }
        Ok(AIFeatureReadyState::NotSupportedOnCurrentSystem)
        | Ok(AIFeatureReadyState::NotCompatibleWithSystemHardware) => {
            Availability::unavailable(AvailabilityReason::UnsupportedHardware).with_detail(
                "the Windows language model needs a Copilot+ PC (NPU) or a supported GPU (NVIDIA \
             RTX 30 series or AMD RX 9060 series and newer, 6 GB+ VRAM, current vendor driver)",
            )
        }
        Ok(AIFeatureReadyState::DisabledByUser) => {
            Availability::unavailable(AvailabilityReason::SystemFeatureDisabled)
                .with_detail("generative AI is turned off in Windows settings or by policy")
        }
        Ok(AIFeatureReadyState::CapabilityMissing) => {
            Availability::unavailable(AvailabilityReason::SystemFeatureDisabled)
                .with_detail("the app package must declare the systemAIModels capability")
        }
        Ok(AIFeatureReadyState::OSUpdateNeeded) => {
            Availability::unavailable(AvailabilityReason::UnsupportedOsVersion)
                .with_detail("Windows needs an update before its language model can run")
        }
        Ok(other) => Availability::unavailable(AvailabilityReason::BackendFailure)
            .with_detail(format!("unknown Windows AI ready state {}", other.0)),
        Err(error) if error.code() == REGDB_E_CLASSNOTREG => {
            Availability::unavailable(AvailabilityReason::ProviderNotInstalled).with_detail(
                "the Windows App SDK AI runtime is not available to this process; it must \
                 run with package identity and the Windows App Runtime installed",
            )
        }
        Err(error) => Availability::unavailable(AvailabilityReason::BackendFailure)
            .with_detail(describe(&error)),
    }
}

struct WindowsAiSession {
    shared: Arc<Shared>,
}

struct Transcript {
    text: String,
    /// How much of `text` is settled: instructions and answered turns.
    answered: usize,
}

struct Shared {
    transcript: Mutex<Transcript>,
    cancelled: AtomicBool,
    model_name: Arc<Mutex<Option<String>>>,
}

/// Receives text as it is generated. Returns `false` once nobody listens.
type Sink = Box<dyn Fn(&str) -> bool + Send + Sync>;

impl Shared {
    /// Runs one generation, sending text deltas to `sink` when streaming.
    fn generate_blocking(&self, config: GenerationConfig, sink: Option<Sink>) -> Result<String> {
        let prompt = HSTRING::from(&self.transcript.lock().expect("transcript lock").text);

        let model = wait(
            &LanguageModel::CreateAsync().map_err(win_error)?,
            &self.cancelled,
        )?;
        self.remember_model_name(&model);
        let result = (|| {
            let options = LanguageModelOptions::new().map_err(win_error)?;
            if let Some(temperature) = config.temperature {
                options.SetTemperature(temperature).map_err(win_error)?;
            }
            if let Some(top_p) = config.top_p {
                options.SetTopP(top_p).map_err(win_error)?;
            }
            // `LanguageModelOptions` has no output-token limit or seed, so
            // `max_output_tokens` and `seed` cannot be applied here.
            let sink = sink.map(|sink| Arc::new(DeltaSink::new(sink)));
            let schema = match &config.response_format {
                ResponseFormat::Text => None,
                ResponseFormat::Json => Some(ANY_OBJECT_SCHEMA.to_owned()),
                ResponseFormat::JsonSchema(schema) => Some(schema.to_string()),
            };
            let text = match schema {
                None => {
                    let operation = model
                        .GenerateResponseAsync2(&prompt, &options)
                        .map_err(win_error)?;
                    // Text progress reports each new piece of text.
                    self.attach(&operation, sink.as_ref(), false)?;
                    let response = wait(&operation, &self.cancelled)?;
                    if let Some(error) = status_error(response.Status().map_err(win_error)?) {
                        return Err(error);
                    }
                    response.Text().map_err(win_error)?.to_string()
                }
                Some(schema) => {
                    let operation = model
                        .GenerateStructuredJsonResponseAsync2(
                            &prompt,
                            &HSTRING::from(schema),
                            &options,
                        )
                        .map_err(win_error)?;
                    // Structured progress reports the cumulative output.
                    self.attach(&operation, sink.as_ref(), true)?;
                    let response = wait(&operation, &self.cancelled)?;
                    if let Some(error) =
                        structured_status_error(response.Status().map_err(win_error)?)
                    {
                        return Err(error);
                    }
                    response.Text().map_err(win_error)?.to_string()
                }
            };
            if let Some(sink) = &sink {
                // Progress callbacks can race completion: send what is missing.
                sink.finish(&text);
            }
            Ok(text)
        })();
        let _ = model.Close();

        let text = result?;
        let mut transcript = self.transcript.lock().expect("transcript lock");
        transcript.text.push_str(&format!("\n\n{text}\n\n"));
        transcript.answered = transcript.text.len();
        drop(transcript);
        Ok(text)
    }

    fn attach<R: RuntimeType + 'static>(
        &self,
        operation: &IAsyncOperationWithProgress<R, HSTRING>,
        sink: Option<&Arc<DeltaSink>>,
        cumulative: bool,
    ) -> Result<()> {
        let Some(sink) = sink.cloned() else {
            return Ok(());
        };
        let handler = AsyncOperationProgressHandler::<R, HSTRING>::new(
            move |operation: windows_core::Ref<'_, IAsyncOperationWithProgress<R, HSTRING>>,
                  progress: windows_core::Ref<'_, HSTRING>| {
                let progress = progress.to_string();
                let listening = if cumulative {
                    sink.cumulative(&progress)
                } else {
                    sink.delta(&progress)
                };
                if !listening {
                    if let Some(operation) = operation.as_ref() {
                        let _ = operation.Cancel();
                    }
                }
                Ok(())
            },
        );
        operation.SetProgress(&handler).map_err(win_error)
    }

    fn remember_model_name(&self, model: &LanguageModel) {
        // Absent before Windows App SDK 2.7; the name is informational only.
        let Ok(name) = model.ModelName() else { return };
        let name = name.to_string();
        if name.is_empty() {
            return;
        }
        let version = model
            .ModelVersion()
            .map(|v| v.to_string())
            .unwrap_or_default();
        let label = if version.is_empty() {
            name
        } else {
            format!("{name} {version}")
        };
        *self.model_name.lock().expect("model name lock") = Some(label);
    }
}

/// Turns progress reports into text deltas, whatever form they arrive in.
struct DeltaSink {
    sink: Sink,
    sent: Mutex<String>,
    /// Set once the final text was reconciled: late callbacks are ignored.
    done: AtomicBool,
}

impl DeltaSink {
    fn new(sink: Sink) -> Self {
        Self {
            sink,
            sent: Mutex::new(String::new()),
            done: AtomicBool::new(false),
        }
    }

    fn delta(&self, delta: &str) -> bool {
        if delta.is_empty() || self.done.load(Ordering::Acquire) {
            return true;
        }
        self.sent.lock().expect("sent lock").push_str(delta);
        (self.sink)(delta)
    }

    fn cumulative(&self, so_far: &str) -> bool {
        if self.done.load(Ordering::Acquire) {
            return true;
        }
        let delta = {
            let mut sent = self.sent.lock().expect("sent lock");
            match so_far.strip_prefix(sent.as_str()) {
                Some(delta) if !delta.is_empty() => {
                    let delta = delta.to_owned();
                    *sent = so_far.to_owned();
                    delta
                }
                _ => return true,
            }
        };
        (self.sink)(&delta)
    }

    fn finish(&self, text: &str) {
        self.cumulative(text);
        self.done.store(true, Ordering::Release);
    }
}

#[async_trait]
impl BackendSession for WindowsAiSession {
    async fn add_query_chunk(&self, chunk: &str) -> Result<()> {
        self.shared
            .transcript
            .lock()
            .expect("transcript lock")
            .text
            .push_str(chunk);
        Ok(())
    }

    async fn discard_pending(&self) -> Result<()> {
        let mut transcript = self.shared.transcript.lock().expect("transcript lock");
        let answered = transcript.answered;
        transcript.text.truncate(answered);
        Ok(())
    }

    async fn generate(&self, config: GenerationConfig) -> Result<AiResponse> {
        self.shared.cancelled.store(false, Ordering::Release);
        let shared = self.shared.clone();
        let guard = CancelOnDrop(Some(self.shared.clone()));
        let result =
            worker::run_blocking(KIND, move || shared.generate_blocking(config, None)).await;
        guard.disarm();
        result.map(AiResponse::text)
    }

    async fn generate_stream(&self, config: GenerationConfig) -> Result<ResponseStream> {
        self.shared.cancelled.store(false, Ordering::Release);
        let (sender, receiver) = mpsc::channel(64);
        let shared = self.shared.clone();
        let deltas = sender.clone();
        let sink: Sink = Box::new(move |delta| deltas.blocking_send(Ok(delta.to_owned())).is_ok());
        thread::Builder::new()
            .name("rust_local_ai-windows-stream".into())
            .spawn(move || {
                if let Err(error) = shared.generate_blocking(config, Some(sink)) {
                    let _ = sender.blocking_send(Err(error));
                }
            })
            .map_err(|e| backend_error(format!("failed to start stream thread: {e}")))?;
        Ok(Box::pin(ReceiverStream {
            receiver,
            cancel: CancelOnDrop(Some(self.shared.clone())),
        }))
    }

    async fn cancel(&self) -> Result<()> {
        self.shared.cancelled.store(true, Ordering::Release);
        Ok(())
    }

    async fn count_tokens(&self, _: &str) -> Result<u64> {
        Err(LocalAiError::UnsupportedCapability {
            capability: "token_counting",
        })
    }

    async fn close(&self) -> Result<()> {
        Ok(())
    }
}

/// Streams deltas from the generation thread; cancels it if dropped early.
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
            self.cancel.0 = None;
        }
        item
    }
}

/// Cancels the generation if the awaiting future is dropped early.
struct CancelOnDrop(Option<Arc<Shared>>);

impl CancelOnDrop {
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(shared) = self.0.take() {
            shared.cancelled.store(true, Ordering::Release);
        }
    }
}

/// The parts of `IAsyncOperation` / `IAsyncOperationWithProgress` needed to
/// wait for a result.
trait AsyncOperation {
    type Output;
    fn status(&self) -> windows_core::Result<AsyncStatus>;
    fn error_code(&self) -> windows_core::Result<HRESULT>;
    fn cancel(&self) -> windows_core::Result<()>;
    fn results(&self) -> windows_core::Result<Self::Output>;
}

impl<T: RuntimeType + 'static> AsyncOperation for IAsyncOperation<T> {
    type Output = T;
    fn status(&self) -> windows_core::Result<AsyncStatus> {
        self.Status()
    }
    fn error_code(&self) -> windows_core::Result<HRESULT> {
        self.ErrorCode()
    }
    fn cancel(&self) -> windows_core::Result<()> {
        self.Cancel()
    }
    fn results(&self) -> windows_core::Result<T> {
        self.GetResults()
    }
}

impl<T: RuntimeType + 'static, P: RuntimeType + 'static> AsyncOperation
    for IAsyncOperationWithProgress<T, P>
{
    type Output = T;
    fn status(&self) -> windows_core::Result<AsyncStatus> {
        self.Status()
    }
    fn error_code(&self) -> windows_core::Result<HRESULT> {
        self.ErrorCode()
    }
    fn cancel(&self) -> windows_core::Result<()> {
        self.Cancel()
    }
    fn results(&self) -> windows_core::Result<T> {
        self.GetResults()
    }
}

/// Blocks the worker thread until `operation` finishes, cancelling it when
/// `cancelled` is set. Polling keeps this free of hand-written COM delegates.
fn wait<O: AsyncOperation>(operation: &O, cancelled: &AtomicBool) -> Result<O::Output> {
    let mut delay = Duration::from_millis(2);
    let mut cancel_sent = false;
    loop {
        match operation.status().map_err(win_error)? {
            AsyncStatus::Completed => return operation.results().map_err(win_error),
            AsyncStatus::Canceled => return Err(LocalAiError::Cancelled),
            AsyncStatus::Error => {
                let code = operation.error_code().map_err(win_error)?;
                return Err(win_error(windows_core::Error::from_hresult(code)));
            }
            _ => {
                if cancelled.load(Ordering::Acquire) && !cancel_sent {
                    // Best effort: the status loop observes the outcome.
                    let _ = operation.cancel();
                    cancel_sent = true;
                }
                thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_millis(25));
            }
        }
    }
}

fn status_error(status: LanguageModelResponseStatus) -> Option<LocalAiError> {
    let message = match status {
        LanguageModelResponseStatus::Complete => return None,
        LanguageModelResponseStatus::BlockedByPolicy => {
            "generative AI is blocked by system or user policy on this device"
        }
        LanguageModelResponseStatus::PromptLargerThanContext => {
            "the conversation no longer fits the Windows AI context window; \
             close the session and start a new one"
        }
        LanguageModelResponseStatus::PromptBlockedByContentModeration => {
            "the prompt was blocked by Windows content moderation"
        }
        LanguageModelResponseStatus::ResponseBlockedByContentModeration => {
            "the response was blocked by Windows content moderation"
        }
        LanguageModelResponseStatus::UnsupportedLanguage
        | LanguageModelResponseStatus::LanguageMismatch => {
            "Windows AI does not support the prompt's language"
        }
        LanguageModelResponseStatus::InsufficientVideoRam => {
            "the GPU does not have enough free video memory; close other GPU-heavy apps \
             and try again"
        }
        LanguageModelResponseStatus::BlockedByGameMode => {
            "Windows paused on-device AI because Game Mode is active; try again later"
        }
        other => {
            return Some(backend_error(format!(
                "Windows AI did not complete the response (status {})",
                other.0
            )))
        }
    };
    Some(backend_error(message))
}

fn structured_status_error(status: GenerateStructuredJsonResponseStatus) -> Option<LocalAiError> {
    let message = match status {
        GenerateStructuredJsonResponseStatus::Complete => return None,
        GenerateStructuredJsonResponseStatus::CompleteWithInvalidStructure => {
            "Windows AI finished, but its output does not match the JSON schema"
        }
        GenerateStructuredJsonResponseStatus::BlockedByPolicy => {
            "generative AI is blocked by system or user policy on this device"
        }
        GenerateStructuredJsonResponseStatus::PromptLargerThanContext => {
            "the conversation no longer fits the Windows AI context window; \
             close the session and start a new one"
        }
        GenerateStructuredJsonResponseStatus::PromptBlockedByContentModeration => {
            "the prompt was blocked by Windows content moderation"
        }
        GenerateStructuredJsonResponseStatus::ResponseBlockedByContentModeration => {
            "the response was blocked by Windows content moderation"
        }
        other => {
            return Some(backend_error(format!(
                "Windows AI did not complete the structured response (status {})",
                other.0
            )))
        }
    };
    Some(backend_error(message))
}

fn describe(error: &windows_core::Error) -> String {
    format!("{} ({:#010X})", error.message(), error.code().0)
}

fn win_error(error: windows_core::Error) -> LocalAiError {
    if error.code() == E_NOINTERFACE {
        return backend_error(
            "the installed Windows App Runtime is older than this crate's Windows AI API; \
             deploy Windows App SDK 2.0 or newer (2.3 or newer for structured output)",
        );
    }
    backend_error(describe(&error))
}

fn backend_error(message: impl Into<String>) -> LocalAiError {
    LocalAiError::Backend {
        backend: KIND,
        message: message.into(),
    }
}
