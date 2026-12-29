//! In-process review scripts. Lane queues follow the trusted focus section so concurrent
//! completion order cannot select a reply. Single-queue scripts accept arbitrary messages.
//! Repair, retry and decoding remain the engine's responsibility.

// Module-level allow retained: shared fixture compiled into
// multiple test binaries; items unused in a given binary are
// normal. See `tests/fixtures/mod.rs` for the standing policy.
#![allow(dead_code)]

use caduceus::infra::error::{CaduceusError, CaduceusResult};
use caduceus::llm::client::ChatClient;
use caduceus::llm::types::{ChatRequest, ChatResponse, ResponseFormat, Role, ToolCall};
use caduceus::review::engine::{lanes::LANES, synth::SYNTH_INSTRUCTION};
use caduceus::review::packs::CORE_PACK;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// One scripted step in a lane queue.
#[derive(Debug)]
pub enum FakeStep {
    Ok(ChatResponse),
    Fail(CaduceusError),
    SleepOk(u64, ChatResponse),
}

fn step_of(response: ChatResponse) -> FakeStep {
    FakeStep::Ok(response)
}

fn empty_finder(model: &str) -> ChatResponse {
    ChatResponse {
        content: Some("{\"findings\":[]}".to_string()),
        tool_calls: Vec::new(),
        raw_message: None,
        usage: None,
        model: model.to_string(),
        finish_reason: Some("stop".to_string()),
        http_attempts: 0,
        retry_sleep_ms: 0,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Correctness,
    Security,
    Performance,
    Verifier,
    Synth,
}

impl Route {
    pub fn finder_index(self) -> Option<usize> {
        match self {
            Self::Correctness => Some(0),
            Self::Security => Some(1),
            Self::Performance => Some(2),
            Self::Verifier | Self::Synth => None,
        }
    }

    pub fn is_synth(self) -> bool {
        self == Self::Synth
    }

    pub fn is_verifier(self) -> bool {
        self == Self::Verifier
    }
}

#[derive(Debug)]
pub struct FakeClient {
    pub correctness: Mutex<VecDeque<FakeStep>>,
    pub security: Mutex<VecDeque<FakeStep>>,
    pub performance: Mutex<VecDeque<FakeStep>>,
    pub verifier: Mutex<VecDeque<FakeStep>>,
    pub requests: Mutex<Vec<ChatRequest>>,
    pub in_flight: AtomicUsize,
    pub peak: AtomicUsize,
    delay: Duration,
    simple: bool,
    empty: ChatResponse,
    scripted_served: AtomicUsize,
    routing_error: OnceLock<&'static str>,
}

impl FakeClient {
    fn build(
        correctness: Vec<FakeStep>,
        security: Vec<FakeStep>,
        performance: Vec<FakeStep>,
        verifier: Vec<FakeStep>,
        delay: Duration,
        simple: bool,
        empty: ChatResponse,
    ) -> Self {
        Self {
            correctness: Mutex::new(correctness.into()),
            security: Mutex::new(security.into()),
            performance: Mutex::new(performance.into()),
            verifier: Mutex::new(verifier.into()),
            requests: Mutex::new(Vec::new()),
            in_flight: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            delay,
            simple,
            empty,
            scripted_served: AtomicUsize::new(0),
            routing_error: OnceLock::new(),
        }
    }

    /// Lane queues of plain responses; exhausted finder
    /// lanes yield an empty findings response with no usage
    /// (the loop/lanes homes' template).
    pub fn laned(
        correctness: Vec<ChatResponse>,
        security: Vec<ChatResponse>,
        performance: Vec<ChatResponse>,
        verifier: Vec<ChatResponse>,
    ) -> Self {
        Self::build(
            correctness.into_iter().map(step_of).collect(),
            security.into_iter().map(step_of).collect(),
            performance.into_iter().map(step_of).collect(),
            verifier.into_iter().map(step_of).collect(),
            Duration::ZERO,
            false,
            empty_finder("fake-model"),
        )
    }

    /// `laned` with a caller-supplied exhausted-finder
    /// template (the slice home's template carries usage).
    pub fn laned_with_empty_finder(
        correctness: Vec<ChatResponse>,
        security: Vec<ChatResponse>,
        performance: Vec<ChatResponse>,
        verifier: Vec<ChatResponse>,
        empty: ChatResponse,
    ) -> Self {
        Self::build(
            correctness.into_iter().map(step_of).collect(),
            security.into_iter().map(step_of).collect(),
            performance.into_iter().map(step_of).collect(),
            verifier.into_iter().map(step_of).collect(),
            Duration::ZERO,
            false,
            empty,
        )
    }

    /// Lane queues of scripted steps (the wiring home's
    /// shape, including failures and sleeps); exhausted
    /// finder lanes yield the wiring home's empty template.
    pub fn laned_steps(
        correctness: Vec<FakeStep>,
        security: Vec<FakeStep>,
        performance: Vec<FakeStep>,
        verifier: Vec<FakeStep>,
    ) -> Self {
        Self::build(
            correctness,
            security,
            performance,
            verifier,
            Duration::ZERO,
            false,
            empty_finder("finder-model"),
        )
    }

    /// `laned` with a per-finder-call delay so concurrent
    /// in-flight finder calls are observable via `peak`.
    pub fn laned_with_delay(
        correctness: Vec<ChatResponse>,
        security: Vec<ChatResponse>,
        performance: Vec<ChatResponse>,
        verifier: Vec<ChatResponse>,
        delay: Duration,
    ) -> Self {
        Self::build(
            correctness.into_iter().map(step_of).collect(),
            security.into_iter().map(step_of).collect(),
            performance.into_iter().map(step_of).collect(),
            verifier.into_iter().map(step_of).collect(),
            delay,
            false,
            empty_finder("fake-model"),
        )
    }

    /// `laned_with_delay` with no delay.
    pub fn no_delay(
        correctness: Vec<ChatResponse>,
        security: Vec<ChatResponse>,
        performance: Vec<ChatResponse>,
        verifier: Vec<ChatResponse>,
    ) -> Self {
        Self::laned_with_delay(correctness, security, performance, verifier, Duration::ZERO)
    }

    /// Accept arbitrary requests in order. Synthesis still uses the empty fallback.
    /// Exhausting the single queue panics.
    pub fn new(responses: Vec<CaduceusResult<ChatResponse>>) -> Self {
        let steps = responses
            .into_iter()
            .map(|r| match r {
                Ok(response) => FakeStep::Ok(response),
                Err(err) => FakeStep::Fail(err),
            })
            .collect();
        Self::build(
            Vec::new(),
            Vec::new(),
            Vec::new(),
            steps,
            Duration::ZERO,
            true,
            empty_finder("fake-model"),
        )
    }

    /// Append one scripted response to the verifier/simple
    /// queue (extend a script mid-test).
    pub fn push(&self, response: ChatResponse) {
        self.verifier
            .lock()
            .expect("lock")
            .push_back(FakeStep::Ok(response));
    }

    /// Every request received, verbatim, in arrival order.
    pub fn captured(&self) -> Vec<ChatRequest> {
        self.requests.lock().expect("lock").clone()
    }

    /// Total `complete()` calls received.
    pub fn request_count(&self) -> usize {
        self.requests.lock().expect("lock").len()
    }

    /// Scripted steps actually served. Synth-empty finder
    /// replies do not count: this counter equalling the
    /// number of scripted replies consumed is the
    /// zero-live-send evidence for a fully scripted run
    /// (every call was served by this in-process fake).
    pub fn scripted_served_count(&self) -> usize {
        self.scripted_served.load(Ordering::SeqCst)
    }

    /// Panics if any scripted step remains unserved
    /// (under-scripting guard for tests that script every
    /// lane exactly).
    pub fn assert_exhausted(&self) {
        let remaining = self.correctness.lock().expect("lock").len()
            + self.security.lock().expect("lock").len()
            + self.performance.lock().expect("lock").len()
            + self.verifier.lock().expect("lock").len();
        assert_eq!(remaining, 0, "FakeClient scripted steps remain unserved");
    }

    pub fn classify(request: &ChatRequest) -> Result<Route, &'static str> {
        let system = request
            .messages
            .first()
            .filter(|m| m.role == Role::System)
            .and_then(|m| m.content.as_deref())
            .ok_or("missing system message")?;
        if request
            .messages
            .iter()
            .skip(1)
            .any(|m| m.role == Role::System)
        {
            return Err("multiple system messages");
        }
        if system == SYNTH_INSTRUCTION && request.response_format.is_none() {
            return Ok(Route::Synth);
        }
        // Single-shot and forced-final finders also carry a strict response format.
        if matches!(
            &request.response_format,
            Some(ResponseFormat::JsonSchemaStrict { name, .. }) if name == "caduceus_verifier_reply"
        ) {
            return if system.starts_with(CORE_PACK.verifier_markdown)
                && !system.contains("\n## Lane focus\n")
            {
                Ok(Route::Verifier)
            } else {
                Err("conflicting verifier prompt")
            };
        }
        // The pack lists every category. An operator instruction may itself quote a focus heading.
        let body = system
            .strip_prefix(CORE_PACK.finder_markdown)
            .and_then(|rest| rest.strip_prefix("\n\n## Lane focus\n"))
            .ok_or("missing finder lane focus")?;
        let (focus, next) = body
            .split_once("\n\n## ")
            .ok_or("unterminated finder lane focus")?;
        let schema = match next.strip_prefix("Operator instruction\n```\n") {
            // Embedded backtick runs are escaped. A later fence cannot repair a bad separator.
            Some(operator) => operator
                .split_once("```")
                .filter(|(body, _)| body.ends_with('\n'))
                .and_then(|(_, rest)| rest.strip_prefix("\n\n## "))
                .ok_or("invalid operator instruction boundary")?,
            None => next,
        };
        if !schema.starts_with("Output schema (trusted)\n") || schema.contains("\n## Lane focus\n")
        {
            return Err("unexpected or duplicate finder section");
        }
        let mut matches = LANES.iter().filter(|lane| lane.focus_markdown == focus);
        let lane = matches.next().ok_or("unknown finder lane focus")?;
        if matches.next().is_some() {
            return Err("ambiguous finder lane focus");
        }
        match lane.id {
            "core/correctness" => Ok(Route::Correctness),
            "core/security" => Ok(Route::Security),
            "core/performance" => Ok(Route::Performance),
            _ => Err("unscripted finder lane id"),
        }
    }

    pub fn route(&self, request: &ChatRequest) -> Route {
        match Self::classify(request) {
            Ok(Route::Synth) => Route::Synth,
            _ if self.simple => Route::Verifier,
            Ok(route) => route,
            Err(reason) => {
                self.routing_error.get_or_init(|| reason);
                panic!("invalid scripted request: {reason}");
            }
        }
    }
}

impl Drop for FakeClient {
    fn drop(&mut self) {
        // run_engine catches finder panics and may still publish a partial review.
        if let (false, Some(reason)) = (std::thread::panicking(), self.routing_error.get()) {
            panic!("invalid scripted request: {reason}");
        }
    }
}

impl ChatClient for FakeClient {
    fn complete(
        &self,
        request: ChatRequest,
        _cancel: Option<tokio_util::sync::CancellationToken>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = CaduceusResult<ChatResponse>> + Send + '_>,
    > {
        let route = self.route(&request);
        self.requests.lock().expect("lock").push(request);
        let queue = match route {
            Route::Correctness => &self.correctness,
            Route::Security => &self.security,
            Route::Performance => &self.performance,
            Route::Verifier => &self.verifier,
            Route::Synth => {
                return Box::pin(async move {
                    Ok(ChatResponse {
                        content: Some(String::new()),
                        tool_calls: Vec::new(),
                        raw_message: None,
                        usage: None,
                        model: String::new(),
                        finish_reason: Some("stop".to_string()),
                        http_attempts: 0,
                        retry_sleep_ms: 0,
                    })
                });
            }
        };
        let is_finder_lane = route.finder_index().is_some();
        let step = match queue.lock().expect("lock").pop_front() {
            Some(step) => {
                self.scripted_served.fetch_add(1, Ordering::SeqCst);
                step
            }
            None if is_finder_lane => FakeStep::Ok(self.empty.clone()),
            None => panic!("FakeClient queue exhausted: test under-queued its responses"),
        };
        let delay = if is_finder_lane {
            self.delay
        } else {
            Duration::ZERO
        };
        Box::pin(async move {
            if delay > Duration::ZERO {
                let current = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak.fetch_max(current, Ordering::SeqCst);
                tokio::time::sleep(delay).await;
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
            }
            match step {
                FakeStep::Ok(response) => Ok(response),
                FakeStep::Fail(err) => Err(err),
                FakeStep::SleepOk(millis, response) => {
                    std::thread::sleep(Duration::from_millis(millis));
                    Ok(response)
                }
            }
        })
    }
}

/// Plain text response with no usage (the loop home's
/// local helper shape).
pub fn json_response(body: &str) -> ChatResponse {
    ChatResponse {
        content: Some(body.to_string()),
        tool_calls: Vec::new(),
        raw_message: None,
        usage: None,
        model: "fake-model".to_string(),
        finish_reason: Some("stop".to_string()),
        http_attempts: 0,
        retry_sleep_ms: 0,
    }
}

/// Provider refusal-shaped response: no content, no tool
/// calls, `finish_reason` set to `content_filter` and the
/// refusal reason in the provider-unknown `refusal` message
/// field (raw_message), as OpenAI-style gateways emit it.
pub fn refusal_response(reason: &str) -> ChatResponse {
    ChatResponse {
        content: None,
        tool_calls: Vec::new(),
        raw_message: Some(serde_json::json!({ "refusal": reason })),
        usage: None,
        model: "fake-model".to_string(),
        finish_reason: Some("content_filter".to_string()),
        http_attempts: 0,
        retry_sleep_ms: 0,
    }
}

/// One tool-call response (the loop home's local helper
/// shape).
pub fn tool_response(id: &str, name: &str, arguments: &str) -> ChatResponse {
    ChatResponse {
        content: None,
        tool_calls: vec![ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: arguments.to_string(),
        }],
        raw_message: None,
        usage: None,
        model: "fake-model".to_string(),
        finish_reason: Some("stop".to_string()),
        http_attempts: 0,
        retry_sleep_ms: 0,
    }
}
