//! LLM access: buffered chat-completions types and the
//! reqwest client with bounded retry + structured-output ladder.
//! The engine depends on the [`ChatClient`] trait;
//! production constructs [`ReqwestChatClient`] from the
//! `LlmConfig` env seam.

pub mod capabilities;
pub mod client;
pub mod pricing;
pub mod probe;
pub mod registry;
pub mod types;

pub use capabilities::ThinkingClass;
pub use client::{redact_secret_value, ChatClient, ReqwestChatClient};
pub use types::{
    ChatMessage, ChatRequest, ChatResponse, ReasoningEffort, ResponseFormat, Role, ToolCall,
    ToolDef,
};
