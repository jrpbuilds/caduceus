//! Wire types for the buffered chat-completions client.
//! The client translates to/from provider JSON; callers never
//! see provider envelopes. Buffered only: no streaming, and
//! tool calls accumulate by `id`, never array `index`.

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

/// `content` is `None` only for assistant tool-call messages;
/// tool results carry the `tool_call_id` they answer.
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
    /// round trip so mid-loop replay never drops them.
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

    /// Tool-call turn carrying provider `extra` from the issuing response.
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

/// One function tool call, in wire shape. `arguments` stays
/// the raw JSON string; callers parse it.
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

/// Function tool offered to the model, with caller-supplied JSON Schema `parameters`.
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

/// Reasoning effort hint. An explicit value is always sent;
/// providers that reject the field answer 400 — the client
/// never silently drops it.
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
/// ladder, cached per model; callers ask for the strongest form.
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

#[derive(Clone, Debug, Serialize)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolDef>,
    /// Present only on tool-bearing sends so tool-less calls omit the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<bool>,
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
            parallel_tool_calls: None,
            reasoning_effort: Some(ReasoningEffort::Medium),
            response_format: None,
            tool_choice: None,
            max_tokens: None,
            temperature: None,
        }
    }
}

/// One buffered completion response (first choice only).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChatResponse {
    pub content: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    /// Provider-reported usage; `None` fields were omitted upstream.
    pub usage: Option<TokenUsage>,
    pub model: String,
    pub finish_reason: Option<String>,
    /// Provider-unknown assistant-message fields, echoed verbatim
    /// next turn; `None` when the provider sent none.
    pub raw_message: Option<Value>,
    /// HTTP sends for this one `complete()` call, retries and
    /// ladder resends included. `0` = unstamped (non-wire clients);
    /// consumption sites copy it onto the response's usage row.
    pub http_attempts: u32,
    /// Cumulative backoff slept in this `complete()` call (ms).
    /// `0` = no retry slept.
    pub retry_sleep_ms: u64,
}

impl ChatResponse {
    /// Refusal reason from a non-empty `refusal` field or a
    /// content-filter finish reason. Unbounded and unscrubbed:
    /// surface only via [`Self::refusal_error`].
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

    /// Typed refusal error, hygienised like HTTP-layer error text:
    /// secret replaced, shared scrub applied, bounded to 512 chars.
    /// `None` when there is no refusal.
    pub fn refusal_error(&self, secret: Option<&str>) -> Option<CaduceusError> {
        let mut reason = self.refusal_reason()?;
        if let Some(secret) = secret.filter(|value| !value.is_empty()) {
            reason = reason.replace(secret, "[redacted]");
        }
        let reason: String = scrub(&reason).chars().take(512).collect();
        Some(CaduceusError::ModelRefusal { reason })
    }
}
