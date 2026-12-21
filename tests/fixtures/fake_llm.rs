//! Shared scripted `ChatClient` for the review-engine test
//! homes (Eval Slice A, cell C1/F1/F2).
//!
//! One in-process fake absorbs the five previously local
//! fakes (`engine_loop_test`, `engine_slice_test`,
//! `engine_wiring_test`, `lanes_test`, `verifier_test`):
//! lane-routed queues keyed by the `## Lane focus` section
//! of the system message, an optional per-finder-call delay
//! with in-flight/peak tracking, scripted failure and sleep
//! steps, and a simple single-queue mode for verifier-only
//! suites. Every test builds its own instance; there is no
//! process-global or static state, so completion order
//! across lanes cannot misroute a scripted reply and no
//! reply can bleed from one test into the next.
//!
//! The fake serves a queue and records requests verbatim —
//! it implements no repair, decode, or retry logic of its
//! own (the engine owns those; per-candidate decode
//! isolation post-#507 is scripted by queueing consecutive
//! responses, one per `complete()` call). It has no
//! transport: no socket, HTTP client, model endpoint, or
//! provider-key read exists in this file.

// Module-level allow retained per #623 item-3 decision
// (2026-12-18): shared fixture compiled into multiple test
// binaries; items unused in a given binary are normal. See
// `tests/fixtures/mod.rs` for the standing policy.
#![allow(dead_code)]

use caduceus::infra::error::{CaduceusError, CaduceusResult};
use caduceus::llm::client::ChatClient;
use caduceus::llm::types::{ChatRequest, ChatResponse, ToolCall};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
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

/// Lane-keyed scripted fake. Finder requests are routed by
/// the lane-focus section of the system message to per-lane
/// queues; requests without a lane-focus section are
/// verifier calls. An exhausted finder-lane queue yields
/// the instance's empty-finder template (the lane found
/// nothing); an exhausted verifier queue panics, as every
/// migrated home required.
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

    /// Simple single-queue mode (the verifier home's
    /// shape): every request pops the one queue in order,
    /// whatever its prompt shape. Exhaustion panics.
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

    fn lane_queue(&self, request: &ChatRequest) -> (&Mutex<VecDeque<FakeStep>>, bool) {
        if self.simple {
            return (&self.verifier, false);
        }
        let first = request
            .messages
            .first()
            .and_then(|m| m.content.as_deref())
            .unwrap_or("");
        let focus = first
            .split("## Lane focus")
            .nth(1)
            .unwrap_or("")
            .split("\n\n## ")
            .next()
            .unwrap_or("");
        if focus.contains("wrong behaviour, crashes") {
            (&self.correctness, true)
        } else if focus.contains("injection, auth bypass") {
            (&self.security, true)
        } else if focus.contains("unbounded work, resource leaks") {
            (&self.performance, true)
        } else {
            (&self.verifier, false)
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
        // 2.3 synth call (detected deployment): answer with an
        // empty reply (F2 template fallback) without consuming
        // a lane/verifier queue slot; recorded like every call.
        let is_synth = request
            .messages
            .first()
            .and_then(|m| m.content.as_deref())
            .is_some_and(|c| c.starts_with(caduceus::review::engine::synth::SYNTH_INSTRUCTION));
        if is_synth {
            self.requests.lock().expect("lock").push(request);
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
        let (queue, is_finder_lane) = self.lane_queue(&request);
        self.requests.lock().expect("lock").push(request);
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
