//! Wire types for the buffered chat-completions client (Phase 1
//! §1.2). These types are the daemon's own vocabulary: the client
//! translates to and from the provider's JSON shape, and callers
//! (the engine) never see provider-specific envelopes.
//!
//! Buffered by design (preflight spike S1 default): no streaming.
//! Tool calls accumulate by `id`, never by array `index`.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::infra::error::{scrub, CaduceusError};
use crate::review::TokenUsage;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

/// One message in a chat request. `content` is `None` only for
/// assistant messages carrying tool calls; tool results carry the
/// `tool_call_id` they answer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    /// Provider-specific fields preserved verbatim across the
    /// round trip (e.g. Anthropic `thinking_blocks`echoed by
    /// LiteLLM) so mid-loop replay never drops them (M5).
    #[serde(flatten, default, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: Some(content.into()),
            tool_call_id: None,
            tool_calls: None,
            extra: Map::new(),
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: Some(content.into()),
            tool_call_id: None,
            tool_calls: None,
            extra: Map::new(),
        }
    }

    pub fn tool_result(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: Some(content.into()),
            tool_call_id: Some(tool_call_id.into()),
            tool_calls: None,
            extra: Map::new(),
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: Some(content.into()),
            tool_call_id: None,
            tool_calls: None,
            extra: Map::new(),
        }
    }

    pub fn assistant_tool_calls(calls: Vec<ToolCall>) -> Self {
        Self {
            role: Role::Assistant,
            content: None,
            tool_call_id: None,
            tool_calls: Some(calls),
            extra: Map::new(),
        }
    }

    /// Assistant tool-call turn carrying provider `extra` fields
    /// captured from the response that issued the calls (M5).
    pub fn assistant_tool_calls_with_extra(
        calls: Vec<ToolCall>,
        extra: Map<String, Value>,
    ) -> Self {
        Self {
            role: Role::Assistant,
            content: None,
            tool_call_id: None,
            tool_calls: Some(calls),
            extra,
        }
    }
}

/// One function tool call, in wire shape
/// (`{id, type: "function", function: {name, arguments}}`).
/// `arguments` stays the raw JSON string; callers parse it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

impl Serialize for ToolCall {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap;
        let mut function = serde_json::Map::new();
        function.insert("name".to_string(), Value::String(self.name.clone()));
        function.insert(
            "arguments".to_string(),
            Value::String(self.arguments.clone()),
        );
        let mut map = serializer.serialize_map(Some(3))?;
        map.serialize_entry("id", &self.id)?;
        map.serialize_entry("type", "function")?;
        map.serialize_entry("function", &Value::Object(function))?;
        map.end()
    }
}

impl<'de> Deserialize<'de> for ToolCall {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct WireFunction {
            name: String,
            #[serde(default)]
            arguments: String,
        }
        #[derive(Deserialize)]
        struct WireCall {
            id: String,
            function: WireFunction,
        }
        let wire = WireCall::deserialize(deserializer)?;
        Ok(ToolCall {
            id: wire.id,
            name: wire.function.name,
            arguments: wire.function.arguments,
        })
    }
}

/// A function tool offered to the model. `parameters` is a JSON
/// Schema object supplied by the caller (the engine's RepoTools).
#[derive(Clone, Debug, PartialEq)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

impl Serialize for ToolDef {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap;
        let mut function = serde_json::Map::new();
        function.insert("name".to_string(), Value::String(self.name.clone()));
        function.insert(
            "description".to_string(),
            Value::String(self.description.clone()),
        );
        function.insert("parameters".to_string(), self.parameters.clone());
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry("type", "function")?;
        map.serialize_entry("function", &Value::Object(function))?;
        map.end()
    }
}

/// Reasoning effort hint. Phase 1 always sends an explicit value
/// (the engine uses `Medium`); providers that reject the field
/// answer 400 and the caller's request shape is the operator's to
/// fix — the client never silently drops it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    None,
    Low,
    #[default]
    Medium,
    High,
}

/// Structured-output request. The client owns the downgrade
/// ladder (strict json_schema → json_schema → json_object) cached
/// per model; callers always ask for the strongest form.
#[derive(Clone, Debug, PartialEq)]
pub enum ResponseFormat {
    JsonSchemaStrict { name: String, schema: Value },
    JsonSchema { name: String, schema: Value },
    JsonObject,
    Text,
}

impl Serialize for ResponseFormat {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let value = match self {
            ResponseFormat::JsonSchemaStrict { name, schema } => serde_json::json!({
                "type": "json_schema",
                "json_schema": {"name": name, "strict": true, "schema": schema},
            }),
            ResponseFormat::JsonSchema { name, schema } => serde_json::json!({
                "type": "json_schema",
                "json_schema": {"name": name, "strict": false, "schema": schema},
            }),
            ResponseFormat::JsonObject => serde_json::json!({"type": "json_object"}),
            ResponseFormat::Text => serde_json::json!({"type": "text"}),
        };
        value.serialize(serializer)
    }
}

/// One buffered completion request.
#[derive(Clone, Debug, Serialize)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolDef>,
    /// Always serialised. Phase 1 runs tools sequentially
    /// (`false`); parallel calls are a later tuning decision.
    #[serde(default)]
    pub parallel_tool_calls: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_format: Option<ResponseFormat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
}

impl ChatRequest {
    pub fn new(model: impl Into<String>, messages: Vec<ChatMessage>) -> Self {
        Self {
            model: model.into(),
            messages,
            tools: Vec::new(),
            parallel_tool_calls: false,
            reasoning_effort: Some(ReasoningEffort::Medium),
            response_format: None,
            tool_choice: None,
            max_tokens: None,
            temperature: None,
        }
    }
}

/// One buffered completion response (first choice only — the
/// engine never asks for `n > 1`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChatResponse {
    pub content: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    /// Provider-reported usage; fields stay `None` when the
    /// provider omitted them.
    pub usage: Option<TokenUsage>,
    pub model: String,
    pub finish_reason: Option<String>,
    /// Provider-unknown fields of the assistant message, for
    /// verbatim echo on the next loop turn (M5). `None` when the
    /// provider sent none.
    pub raw_message: Option<Value>,
    /// HTTP sends attributable to this one `complete()` call
    /// (1 = first-try success; in-client retries and ladder
    /// downgrade resends included; H0-ECHO transport echo).
    /// `0` = unstamped (non-wire clients that never set it).
    /// Consumption sites copy it onto the response's
    /// `TokenUsage` row, mirroring the `tool_calls` precedent.
    pub http_attempts: u32,
    /// Cumulative backoff sleep actually slept inside this
    /// `complete()` call (ms; H0-ECHO transport echo). `0` =
    /// no retry slept (the overwhelmingly common case).
    pub retry_sleep_ms: u64,
}

impl ChatResponse {
    /// The refusal reason when this response is model-shaped as a
    /// refusal: a non-empty `refusal` field on the assistant
    /// message, or a content-filter finish reason. The returned
    /// text is unbounded and unscrubbed — callers that surface it
    /// must go through [`Self::refusal_error`].
    pub fn refusal_reason(&self) -> Option<String> {
        if let Some(reason) = self
            .raw_message
            .as_ref()
            .and_then(|message| message.get("refusal"))
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
        {
            return Some(reason.to_string());
        }
        self.finish_reason.as_deref().and_then(|finish| {
            if finish.eq_ignore_ascii_case("content_filter")
                || finish.eq_ignore_ascii_case("refusal")
            {
                Some(finish.to_string())
            } else {
                None
            }
        })
    }

    /// Typed refusal error preserving the reason, hygienised
    /// like the HTTP-layer `error_message`: the configured
    /// secret value is replaced, the text passes the shared
    /// `scrub` pass (registered values, PEM/env-file shapes),
    /// and the result is bounded to 512 chars. `None` when the
    /// response carries no refusal.
    pub fn refusal_error(&self, secret: Option<&str>) -> Option<CaduceusError> {
        let mut reason = self.refusal_reason()?;
        if let Some(secret) = secret.filter(|value| !value.is_empty()) {
            reason = reason.replace(secret, "[redacted]");
        }
        let reason: String = scrub(&reason).chars().take(512).collect();
        Some(CaduceusError::ModelRefusal { reason })
    }
}
