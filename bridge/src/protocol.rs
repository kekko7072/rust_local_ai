//! The JSON requests a binding can send, and the errors it can get back.

use rust_local_ai::{GenerationConfig, LocalAiError, ResponseFormat};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// One request. Unknown methods and fields are errors rather than ignored, so
/// a binding never believes an unsupported option was applied.
#[derive(Debug, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    OpenModel {
        #[serde(default)]
        backend: Backend,
        /// Model name, for `openai_compatible` and `ollama`.
        model: Option<String>,
        /// API root, for `openai_compatible`.
        base_url: Option<String>,
        /// Snap name, for `inference_snap`.
        snap: Option<String>,
    },
    /// Backend identity, availability and capabilities in one round trip.
    Status {
        model: u64,
    },
    /// The only request that may make the OS download a model.
    Prepare {
        model: u64,
    },
    CloseModel {
        model: u64,
    },
    OpenSession {
        model: u64,
        instructions: Option<String>,
        /// Defaults for every turn of this session.
        #[serde(default)]
        config: Config,
    },
    Add {
        session: u64,
        text: String,
    },
    Generate {
        session: u64,
        prompt: Option<String>,
        #[serde(default)]
        config: Config,
    },
    Stream {
        session: u64,
        prompt: Option<String>,
        #[serde(default)]
        config: Config,
    },
    Cancel {
        session: u64,
    },
    CountTokens {
        session: u64,
        text: String,
    },
    CloseSession {
        session: u64,
    },
}

#[derive(Debug, Default, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Backend {
    #[default]
    Auto,
    OpenaiCompatible,
    Ollama,
    InferenceSnap,
    Fake,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    max_output_tokens: Option<u32>,
    temperature: Option<f32>,
    top_p: Option<f32>,
    seed: Option<u64>,
    /// Asks for any JSON object.
    json: Option<bool>,
    /// Constrains the output to this JSON Schema; wins over `json`.
    json_schema: Option<Value>,
}

impl Config {
    /// This turn's settings, falling back to the session's.
    pub(crate) fn resolve(self, defaults: &Config) -> GenerationConfig {
        let schema = self.json_schema.or_else(|| match self.json {
            // An explicit choice for this turn beats the session's schema.
            Some(_) => None,
            None => defaults.json_schema.clone(),
        });
        GenerationConfig {
            max_output_tokens: self.max_output_tokens.or(defaults.max_output_tokens),
            temperature: self.temperature.or(defaults.temperature),
            top_p: self.top_p.or(defaults.top_p),
            seed: self.seed.or(defaults.seed),
            response_format: match schema {
                Some(schema) => ResponseFormat::JsonSchema(schema),
                None if self.json.or(defaults.json) == Some(true) => ResponseFormat::Json,
                None => ResponseFormat::Text,
            },
        }
    }
}

/// A failure, as bindings see it. `code` is stable; `message` is for people.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BridgeError {
    pub code: &'static str,
    pub message: String,
    /// The availability reason, for `unavailable`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<Value>,
}

impl BridgeError {
    pub(crate) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            reason: None,
        }
    }
}

impl From<LocalAiError> for BridgeError {
    fn from(error: LocalAiError) -> Self {
        use LocalAiError as E;
        let code = match &error {
            E::Unavailable { .. } => "unavailable",
            E::SessionBusy => "session_busy",
            E::SessionClosed => "session_closed",
            E::ModelClosed => "model_closed",
            E::UnsupportedCapability { .. } => "unsupported_capability",
            E::InvalidConfig(_) => "invalid_config",
            E::Cancelled => "cancelled",
            E::InvalidModelOutput(_) => "invalid_model_output",
            _ => "backend",
        };
        let reason = match &error {
            E::Unavailable { reason } => Some(snake(reason)),
            _ => None,
        };
        Self {
            code,
            message: error.to_string(),
            reason,
        }
    }
}

/// The snake_case spelling of a core enum variant, matching python_local_ai.
///
/// Derived from the variant's serialized name so a variant added to the core
/// needs no change here.
pub(crate) fn snake(value: &impl Serialize) -> Value {
    let Ok(Value::String(name)) = serde_json::to_value(value) else {
        return Value::Null;
    };
    if name == "OpenAiCompatible" {
        return json!("openai_compatible");
    }
    let mut out = String::new();
    for (index, c) in name.chars().enumerate() {
        if c.is_ascii_uppercase() && index > 0 {
            out.push('_');
        }
        out.push(c.to_ascii_lowercase());
    }
    json!(out)
}
