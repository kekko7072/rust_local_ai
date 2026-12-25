# Changelog

## 0.4.0

### Added
- `LocalAiSession::discard_pending()` forgets a question the model has not
  answered. After a cancelled or failed generation, some backends keep the
  turn so it can be retried; without this it was sent along with the next one.
- `bridge/`: one JSON bridge over this crate with a three-function C ABI, for
  the bindings in other languages. Built from this repository, not published.

## 0.3.0

### Added
- **Apple:** streaming. The Swift bridge forwards Foundation Models'
  snapshots as text deltas; dropping the stream cancels the generation.
  Verified against the system model on macOS.
- **Windows:** bindings regenerated from Windows App SDK AI 2.7.2.
  - Streaming through the `LanguageModel` progress callback.
  - Structured output: `ResponseFormat::JsonSchema` (and `Json`, as any
    object) uses `GenerateStructuredJsonResponseAsync` (Windows App SDK 2.3+).
  - `BackendInfo::name` reports the system model (`ModelName` and
    `ModelVersion`, Windows App SDK 2.7+) once a session has used it, as
    Microsoft replaces Phi Silica with Aion Instruct.
  - Clear errors for the new `InsufficientVideoRam` and `BlockedByGameMode`
    statuses and for output that does not match the JSON schema.
- **Ubuntu:** when no inference snap is usable, `detect()` falls back to a
  local Ollama server (the `ollama` snap or any install), honouring
  `OLLAMA_HOST`. It is reported as `BackendKind::LinuxProvider`.
- `rust_local_ai::ollama(model)`: a local Ollama server on any OS.

### Changed
- Availability details explain that Ubuntu does not preinstall a model yet,
  with the commands to install one, and describe the Windows model download
  (several GB through Windows Update, removable in Settings > System > AI
  Components). Windows App SDK 2.6.4+ needs no Limited Access Feature unlock.

## 0.2.1

### Fixed
- Fix `cancel()` not stopping a generation on Windows for the
  OpenAI-compatible and inference-snap backends. Shutting a socket down from
  another thread does not wake a blocked read on Windows, so the HTTP client
  now reads in short intervals, checks an abort flag in between, and still
  honours the full idle timeout.

## 0.2.0

### Added
- **Windows:** Phi Silica through the Windows App SDK `LanguageModel` API, with
  generated bindings. The only new dependency is `windows-core`, and only on
  Windows. Ready states map to availability reasons.
- **Ubuntu:** Canonical inference snaps, discovered with
  `<snap> status --format=json`. `rust_local_ai::inference_snap(name)` and the
  `RUST_LOCAL_AI_INFERENCE_SNAP` variable select one.
- `rust_local_ai::openai_compatible(url, model)` for local llama.cpp, Ollama,
  LM Studio or Foundry Local servers, on any OS. It uses a built-in HTTP/1.1
  client limited to loopback addresses, with streaming and cancellation.
- `LocalAiModel::prepare()`, the only call that may trigger a model download.
- `genui` feature: a port of flutter_local_ai's generative UI
  (`LocalAiUiGenerator`, `GenUiModuleSpec`, `parse_model_output`).
- `a2ui` feature: modules as A2UI v0.9 messages via `a2ui-types`.
- `LocalAiError::InvalidModelOutput` and `BackendKind::OpenAiCompatible`.
- The crate no longer needs a tokio runtime and works with any async executor.

### Fixed
- Apple: a use-after-free when a generation future was dropped while Swift
  was still running. Dropping the future now also cancels the generation.
- macOS never built on the declared 1.75 MSRV (`unsafe extern` needs 1.82).

### Changed
- Fewer dependencies: `thiserror`, `pin-project-lite` and `futures-util` were
  removed from normal dependencies, and tokio now uses only `sync`.

## 0.1.0

- Initial release: portable session API, fake test backend, and the Apple
  Foundation Models adapter.
