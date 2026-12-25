# rust_local_ai_bridge

The one native boundary every Universal Local AI binding shares. It exposes
[`rust_local_ai`](https://github.com/kekko7072/rust_local_ai) as JSON requests,
so a feature added to the core becomes a new method or field here instead of a
new native function in each language.

- **C ABI** (`cdylib`, `staticlib`): `ula_call`, `ula_string_free` and
  `ula_abi_version`, in [`include/rust_local_ai.h`](include/rust_local_ai.h).
  Used by Dart and any language with a C FFI.
- **Rust API**: `Bridge::call`, used by the Node addon.

Python binds the core directly with PyO3 and does not need this crate.

## Requests

Send `{"method": ..., ...}`. Each request ends with one result or one error;
`stream` sends text chunks first. Unknown methods and fields are errors.

| Method | Fields | Result |
|---|---|---|
| `open_model` | `backend`: `auto` (default), `openai_compatible` + `base_url`, `ollama`, `inference_snap` + `snap`; `model` for the two servers | `{"model": id}` |
| `status` | `model` | `backend`, `availability`, `capabilities` |
| `prepare` | `model` | availability. The only method that may download a model |
| `close_model` | `model` | `null` |
| `open_session` | `model`, `instructions`, `config` (defaults for each turn) | `{"session": id, "capabilities"}` |
| `add` | `session`, `text` | `null` |
| `generate` | `session`, `prompt`, `config` | `text`, `input_tokens`, `output_tokens`, `finish_reason` |
| `stream` | `session`, `prompt`, `config` | chunks, then `null` |
| `cancel` | `session` | `{"cancelled": bool}`. The turn itself ends with the error `cancelled` |
| `count_tokens` | `session`, `text` | `{"tokens": n}` |
| `close_session` | `session` | `null`, after stopping a running turn |

A `prompt` sent with a turn that fails or is cancelled is forgotten, along with
any text added before it: send it again to retry. Text sent only with `add` is
kept by backends that support retrying, and `generate` without a `prompt` tries
it again.

`config` takes `max_output_tokens`, `temperature`, `top_p`, `seed`, `json` and
`json_schema`.

## Errors

`{"code", "message"}`, with `reason` for `unavailable`. Codes: `unavailable`,
`session_busy`, `session_closed`, `model_closed`, `unsupported_capability`,
`invalid_config`, `cancelled`, `invalid_model_output`, `backend`.

## Building

```sh
cargo build --release -p rust_local_ai_bridge
```

The `testing` feature adds a deterministic `fake` backend for binding tests.
Do not enable it in a release.
