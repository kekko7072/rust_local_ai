# rust_local_ai

`rust_local_ai` is a unified Rust interface to AI capabilities provided or
managed by the operating system.

It is **not primarily another model runner or model-download framework**. The
library prefers OS-native AI, then distribution-managed AI, then an explicitly
configured installed provider. It never silently downloads a model, installs a
provider, or starts a heavyweight inference service.

> This crate is early `0.x` software. The portable API, the fake backend and
> the OpenAI-compatible adapter are implemented and tested. Adapters exist for
> Apple Foundation Models (macOS), the Windows AI language model (Phi Silica,
> being replaced by Aion Instruct) and Ubuntu inference snaps or Ollama
> (Linux). The Apple adapter is tested against the real system model; the
> Windows adapter has not yet been run on hardware that has a model.

## Installation

```toml
[dependencies]
rust_local_ai = "0.4"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
futures-util = "0.3"
```

## Apple on-device model identity

On macOS, `LocalAiModel::model_metadata().await` reports the system-selected
variant and its display name separately from `availability()`. Builds with the
macOS 27 SDK report the runtime Core 3, Core Advanced 3, or an unknown future
variant. Older SDK builds running on macOS 27 report unknown, not a guessed
version. On macOS 26, the ready model is inferred from the OS version: AFM 2
Core on 26.0–26.3, AFM 2.1 Core on 26.4 and later. No model selection, download,
or cloud fallback happens as a result of a metadata query.

Run the opt-in prompt test for each matching device, not both on one Mac:

```sh
cargo test --test apple_integration apple_afm_core3_prompt_regression -- --ignored
cargo test --test apple_integration apple_afm_core_advanced3_prompt_regression -- --ignored
```

## Basic usage

```no_run
use rust_local_ai::{detect, GenerationConfig};

#[tokio::main]
async fn main() -> rust_local_ai::Result<()> {
    let model = detect().await?;
    let availability = model.availability().await;
    if !availability.available {
        eprintln!("Local AI unavailable: {:?}", availability.reason);
        return Ok(());
    }

    let session = model.open_session(Some("You are a helpful assistant.")).await?;
    session.add_query_chunk("Explain reinforcement learning simply.").await?;
    let response = session.generate(GenerationConfig::default()).await?;
    println!("{}", response.text);
    session.close().await?;
    Ok(())
}
```

See [`examples/basic.rs`](examples/basic.rs),
[`examples/streaming.rs`](examples/streaming.rs), and
[`examples/capabilities.rs`](examples/capabilities.rs).

## Capabilities and errors

Call `model.capabilities().await` before depending on optional functionality.
Calls are checked again and return `LocalAiError::UnsupportedCapability` when a
capability is absent. Other stable variants include `Unavailable`,
`SessionBusy`, `SessionClosed`, `ModelClosed`, `InvalidConfig`, `Cancelled`, and
`Backend`.

Only one generation may run on a session. Independent sessions can run in
parallel when `concurrent_sessions` is reported. A successful `close()` is
terminal and idempotent. If backend teardown fails, close returns that error and
the session remains open so teardown can be retried.

Structured JSON and JSON-schema requests use `ResponseFormat`. They are only
accepted when `structured_output` is advertised. Tool calling types are not yet
public because no shipping adapter implements them; the crate will not claim a
capability merely because an API shape exists.

## Support matrix

This table describes functionality in this repository today, not upstream OS
potential.

| Capability | Apple | Windows | Ubuntu (snaps / Ollama) | `openai_compatible` / `ollama` | Fake/test backend |
|---|---:|---:|---:|---:|---:|
| Availability detection | ✓ | ✓ | ✓ | ✓ | ✓ |
| Text generation | ✓ | beta | ✓ | ✓ | ✓ |
| Streaming | ✓ | beta | ✓ | ✓ | ✓ |
| Structured output | — | beta (SDK 2.3+) | — | — | ✓ |
| Tool calling | — | — | — | — | — |
| Generative UI (`genui`) | ✓ | beta | ✓ | ✓ | ✓ |
| Token counting | ✓ (26.4+) | — | — | — | ✓ |
| Cancellation | ✓ | beta | ✓ | ✓ | ✓ |
| Concurrent sessions | ✓ | beta | ✓ | ✓ | ✓ |
| Explicit `prepare()` download | — (system) | ✓ | — (snap) | — | — |
| System-managed model | ✓ | ✓ | ✓ (snaps) | no | no |

"beta" means the code is built and type-checked on CI but hasn't run against a
real model on that platform yet.

### Apple

The Apple adapter is a thin Swift C-ABI bridge to `FoundationModels`; it does
not bundle a model. It compiles to an unavailable fallback with older Apple
SDKs, and runtime availability distinguishes old OS versions, ineligible
hardware, disabled Apple Intelligence, and a model that is still preparing.
Streaming forwards Foundation Models' snapshots as text deltas.

The bridge links the OS Swift runtime. When a downstream crate builds a
library (for example a Python extension) for a macOS deployment target below
12, the Swift concurrency runtime is linked weakly through `@rpath`, and this
crate's rpath does not reach that library: add
`println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");` to its build
script on macOS, or the first generation aborts. The hardware
integration tests (generation and streaming) are ignored in ordinary CI and
can be run with `cargo test --test apple_integration -- --ignored` on a
configured Mac.

### Windows

The Windows adapter calls the system language model through the Windows App
SDK's `Microsoft.Windows.AI.Text.LanguageModel`, the same API
flutter_local_ai uses. The bindings are generated from Microsoft's metadata
(Windows App SDK AI 2.7.2, see `tools/windows-bindings`) and committed, so
building needs only the `windows-core` crate. No C++ toolchain or NuGet step
is needed.

[Microsoft is replacing Phi Silica with Aion Instruct](https://learn.microsoft.com/en-us/windows/ai/apis/phi-silica)
behind the same API (Windows Insider devices from December 2026, retail from
January 2027). The adapter does not depend on the model: `backend().name`
reports the model Windows uses (`ModelName`, Windows App SDK 2.7+) once a
session has run.

Microsoft gates the model at runtime, and each gate is reported through
`availability()`:

- a Copilot+ PC (NPU), or a supported NVIDIA (RTX 30 series+) or AMD (RX 9060
  series+) GPU with 6 GB+ of video memory and the vendor's current driver;
- a current Windows 11 build;
- an app with **package identity** that declares the `systemAIModels`
  capability. An unpackaged process reports `ProviderNotInstalled`. Windows
  App SDK 2.6.4 and newer no longer require a Limited Access Feature unlock;
  apps on older SDKs keep their unlock call.

When the model isn't installed yet (it is preinstalled on Copilot+ PCs, but
downloaded on demand for GPUs), `availability()` reports `ModelNotReady`. Call
`model.prepare().await` to let Windows download it, after obtaining the user's
consent: it is several GB, comes through Windows Update, and can be removed
in Settings > System > AI Components. Nothing else ever triggers a download.

Streaming uses the operation's progress callback. `ResponseFormat::JsonSchema`
uses `GenerateStructuredJsonResponseAsync` (Windows App SDK 2.3+), and
`ResponseFormat::Json` asks for any JSON object. Low video memory and Game
Mode are reported as backend errors with an explanation. The API is
stateless, so the session replays the conversation. `LanguageModelOptions`
has no output-token limit or seed, so `max_output_tokens` and `seed` are not
applied on Windows.

### Ubuntu (inference snaps and Ollama)

Ubuntu does not preinstall an AI model yet ([AI on Ubuntu](https://wiki.ubuntu.com/AI_on_Ubuntu)),
so the user installs one once. That is the only reason an install step is
needed; nothing else has to be set up. Either an inference snap:

```sh
sudo snap install gemma4    # or qwen3, deepseek-r1, ...
```

or Ollama:

```sh
sudo snap install ollama
ollama pull qwen3:0.6b
```

On Linux, `detect()` uses [Canonical inference snaps](https://documentation.ubuntu.com/inference-snaps/)
first. Each one packages a model with an engine optimized for the machine,
and serves an OpenAI-compatible API on localhost.

Discovery finds installed inference snaps, then reads each one's API URL from
`<snap> status --format=json`, the documented way to find it. It uses the first
snap whose service is running, or the one named by `rust_local_ai::inference_snap("qwen3")` or the
`RUST_LOCAL_AI_INFERENCE_SNAP` environment variable. It never installs a snap,
starts a service, switches an engine or downloads anything. A stopped service
is reported as `ModelNotReady`, with the `sudo snap start` command to run.

When no inference snap is usable and none was named, `detect()` falls back to
a local Ollama server at `OLLAMA_HOST` (default `127.0.0.1:11434`; remote
hosts are ignored), reported as `BackendKind::LinuxProvider`. An Ollama with
no model pulled is reported as `ModelNotReady` with the `ollama pull` command.
With nothing installed, `availability()` reports `ProviderNotInstalled` and
says what to install.

### Other local providers

`rust_local_ai::openai_compatible(url, model)` uses any local server that
speaks the OpenAI chat-completions API, such as llama.cpp's `llama-server`,
Ollama, LM Studio or Foundry Local:

```rust,ignore
let model = rust_local_ai::openai_compatible("http://localhost:11434/v1", Some("llama3.2"))?;
let model = rust_local_ai::ollama(Some("qwen3:0.6b"))?; // Ollama at OLLAMA_HOST, any OS
```

Only plain `http://` URLs on this machine are accepted (`localhost`,
`127.0.0.0/8`, `::1`), so prompts never leave it. The client is a small
built-in HTTP/1.1 implementation with no dependencies. It supports blocking
and SSE-streamed generation, and keeps the transcript client-side.
`cancel()`, or dropping the future or stream, aborts the request on the
socket.

## Dependencies and runtimes

The crate keeps its dependency tree small. At runtime it uses only `serde`,
`serde_json`, `futures-core`, `tokio` (with only its `sync` feature) and the
`async-trait` macro. On Windows, `windows-core` is added for the Windows AI
bindings. The `a2ui` feature adds `a2ui-types`. Local HTTP uses a built-in
client, not an HTTP crate.

It doesn't need a tokio runtime and works under any async executor. Native
calls run on their own threads rather than a runtime's blocking pool. Dropping
a generation future cancels the native generation, and the native session
stays alive until that call returns.

## Testing adapters

Enable the `testing` feature to use `rust_local_ai::testing::FakeBackend` in
downstream contract tests. It supports deterministic responses, streams,
failures, cancellation, and close-retry testing without OS AI hardware.

## Generative UI

Enable the `genui` feature to turn a natural-language goal into a small,
renderable UI module on-device. It is a port of the genUI engine in
[`flutter_local_ai`](https://pub.dev/packages/flutter_local_ai), with the same
typed-block schema, system instructions and tolerant parser. A module made by
either package renders the same way in both.

```toml
[dependencies]
rust_local_ai = { version = "0.4", features = ["genui"] }  # or "a2ui"
```

```rust,ignore
use rust_local_ai::{detect, genui::{GenUiOptions, LocalAiUiGenerator}};

let generator = LocalAiUiGenerator::new(detect().await?);
let module = generator
    .generate_module(
        "Save $500 for a weekend trip",
        &GenUiOptions {
            principles: Some("Keep it simple and low-pressure".into()),
            language: Some("Italian".into()),
            ..GenUiOptions::default()
        },
    )
    .await?; // LocalAiError::InvalidModelOutput lets you fall back to a fixed UI

println!("{}", module.title);            // e.g. "Weekend trip fund"
let json = module.to_module_json();      // flutter_local_ai module shape
let tree = module.to_component_maps();   // renderer-neutral component tree
```

A `GenUiModuleSpec` is a stack of typed blocks (`amount`, `progress`,
`checklist`, `week`, `stat`, `list`, `lessons`, `reminder`, `calc`, `docs`,
`note`). Each module runs in its own short-lived session, so it does not touch
ongoing chats. Generation uses a 900-token budget, and its output is checked in
several ways before it is returned:

- The parser handles code fences, surrounding prose, trailing commas, stray
  braces and wrapper objects. It repairs output cut off by the token budget,
  so a partial module still renders. It never panics and runs in linear time
  (both are covered by fuzz-style tests).
- Numbers written as strings (`"$1,200"`) are converted to JSON numbers.
  Unknown blocks are dropped, and missing fields get defaults.
- When the output can't be used, generation is retried once with a stricter
  compact prompt (`GenUiOptions::max_attempts`, default 2). Backend errors and
  cancellation are returned immediately and never retried.
- Backends that support structured output are constrained to the module's JSON
  Schema.

`generate_module_with_progress` streams the raw text as it decodes, for live
previews.

To drive the same generation with any other model, send
`genui::GENUI_INSTRUCTIONS` as its system prompt and pass its raw text to
`genui::parse_model_output`.

### A2UI interoperability

The `a2ui` feature (it also enables `genui`) turns a module into
[A2UI](https://a2ui.org) v0.9 protocol messages, typed with the
[`a2ui-types`](https://crates.io/crates/a2ui-types) crate. Any A2UI renderer
can display them, including Flutter's `genui`, the web renderers, or Rust
renderers such as the [`a2ui`](https://crates.io/crates/a2ui) crate
(ratatui, egui, Iced, Bevy, and more):

```rust,ignore
use rust_local_ai::genui::A2UI_V09_BASIC_CATALOG_ID;

// createSurface, updateComponents, updateDataModel (the full module)
for message in module.to_a2ui_v09_messages("trip", A2UI_V09_BASIC_CATALOG_ID) {
    println!("{}", serde_json::to_string(&message)?); // JSONL stream
}
```

See [`examples/genui.rs`](examples/genui.rs)
(`cargo run --example genui --features a2ui`).

The inference core has no UI-framework dependency. A future N-API crate can
wrap this same core for Electron without reimplementing native adapters in
TypeScript.

## License

Licensed under either Apache-2.0 or MIT, at your option.

Created by [Francesco Vezzani](https://vezz.io).
