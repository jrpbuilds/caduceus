//! Tool execution seam and batched dispatch.
//!
//! [`ToolExecutor`] abstracts the four finder tools so the
//! reply-batch scheduler below can run independent calls
//! behind one run-owned semaphore of width [`TOOL_BATCH_WIDTH`].
//! With `review.tool_batching` off the finder loop never
//! spawns, never dedupes, and serves byte-identical messages
//! through the same post-processing. Batching is
//! execution-only — prompts, schemas, and budgets are
//! unchanged — and rollback is flipping the flag off.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

use serde_json::Value;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

use super::tools::{RepoTools, ToolResult, DEFAULT_SEARCH_CONTEXT_LINES, MAX_SEARCH_CONTEXT_LINES};
use crate::llm::types::ToolCall;

/// Concurrent tool executions across all lanes of one run.
///
/// Pins pass explicit widths to the scheduler directly; this
/// constant is the production semaphore size.
pub const TOOL_BATCH_WIDTH: usize = 6;

/// Read-only tool allowlist (v1: exactly the four finder
/// tools). Allowlist, never denylist: a future tool is serial
/// by default until classified here, and classification lands
/// with a pin keeping this set equal to
/// `RepoTools::tool_defs()` names.
pub fn is_read_only_tool(name: &str) -> bool {
    matches!(name, "read_file" | "list_files" | "search" | "file_diff")
}

/// Monotonic elapsed in ms, saturated at `u64::MAX`.
pub(super) fn elapsed_ms(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

pub(super) fn invalid_args(call: &ToolCall, detail: &str) -> String {
    format!(
        "error: invalid arguments for {} ({}): arguments rejected",
        call.name, detail
    )
}

pub(super) fn string_arg(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(str::to_string)
}

/// Strict optional u32: rejects floats, negatives, strings, and
/// values above `u32::MAX`. Missing keys stay `None`.
fn optional_u32_arg(call: &ToolCall, args: &Value, key: &str) -> Result<Option<u32>, String> {
    match args.get(key) {
        None => Ok(None),
        Some(value) => {
            let as_u64 = value.as_u64().ok_or_else(|| {
                invalid_args(call, &format!("{key} must be a non-negative integer"))
            })?;
            u32::try_from(as_u64)
                .map(Some)
                .map_err(|_| invalid_args(call, &format!("{key} exceeds u32")))
        }
    }
}

/// Canonical JSON rendering for pair identity: object keys
/// sorted recursively, no insignificant whitespace — the same
/// call re-emitted with reordered keys or different spacing
/// is the same pair. Unparseable arguments fall back to the
/// raw string (they already became per-call errors at
/// execution).
pub(super) fn canonical_arguments(raw: &str) -> String {
    match serde_json::from_str::<Value>(raw) {
        Ok(value) => canonical_value(&value),
        Err(_) => raw.to_string(),
    }
}

fn canonical_value(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => serde_json::to_string(text).unwrap_or_default(),
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(canonical_value).collect();
            format!("[{}]", inner.join(","))
        }
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            let inner: Vec<String> = entries
                .iter()
                .map(|(key, val)| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(key).unwrap_or_default(),
                        canonical_value(val)
                    )
                })
                .collect();
            format!("{{{}}}", inner.join(","))
        }
    }
}

/// One tool execution, by name. Implementations are `&self`
/// (shared across lanes and spawned tasks); the pin-box shape
/// mirrors `ChatClient` and keeps the trait dyn-compatible.
pub trait ToolExecutor: Send + Sync {
    fn execute<'a>(
        &'a self,
        call: &'a ToolCall,
        args: &'a Value,
    ) -> Pin<Box<dyn Future<Output = Result<ToolResult, String>> + Send + 'a>>;
}

/// Production executor over the pinned mirror tools. The
/// match body is the finder loop's original `execute_tool`,
/// moved verbatim (arm order and error strings preserved).
#[derive(Debug)]
pub struct RepoToolExecutor {
    pub tools: RepoTools,
}

impl ToolExecutor for RepoToolExecutor {
    fn execute<'a>(
        &'a self,
        call: &'a ToolCall,
        args: &'a Value,
    ) -> Pin<Box<dyn Future<Output = Result<ToolResult, String>> + Send + 'a>> {
        Box::pin(execute_tool(&self.tools, call, args))
    }
}

async fn execute_tool(
    tools: &RepoTools,
    call: &ToolCall,
    args: &Value,
) -> Result<ToolResult, String> {
    match call.name.as_str() {
        "read_file" => {
            let path = string_arg(args, "path")
                .ok_or_else(|| invalid_args(call, "missing string path"))?;
            let start_line = optional_u32_arg(call, args, "start_line")?;
            let end_line = optional_u32_arg(call, args, "end_line")?;
            if start_line == Some(0) {
                return Err(invalid_args(call, "start_line must be >= 1"));
            }
            if let Some(end) = end_line {
                if end < start_line.unwrap_or(1) {
                    return Err(invalid_args(call, "end_line must be >= start_line"));
                }
            }
            tools
                .read_file_range(&path, start_line, end_line)
                .await
                .map_err(|e| e.to_string())
        }
        "list_files" => {
            // Missing prefix widens to a full listing; a
            // present-but-non-string prefix is a per-call error,
            // never a silent widen.
            let prefix = match args.get("prefix") {
                None => None,
                Some(Value::String(text)) => Some(text.clone()),
                Some(_) => return Err(invalid_args(call, "prefix must be a string")),
            };
            tools
                .list_files(prefix.as_deref())
                .map_err(|e| e.to_string())
        }
        "search" => {
            let pattern = string_arg(args, "pattern")
                .ok_or_else(|| invalid_args(call, "missing string pattern"))?;
            let path = match args.get("path") {
                None => None,
                Some(Value::String(text)) => Some(text.clone()),
                Some(_) => return Err(invalid_args(call, "path must be a string")),
            };
            let context_lines = optional_u32_arg(call, args, "context_lines")?
                .unwrap_or(DEFAULT_SEARCH_CONTEXT_LINES);
            if context_lines > MAX_SEARCH_CONTEXT_LINES {
                return Err(invalid_args(call, "context_lines exceeds maximum 5"));
            }
            tools
                .search_scoped(&pattern, path.as_deref(), context_lines)
                .await
                .map_err(|e| e.to_string())
        }
        "file_diff" => {
            let path = string_arg(args, "path")
                .ok_or_else(|| invalid_args(call, "missing string path"))?;
            tools.file_diff(&path).await.map_err(|e| e.to_string())
        }
        other => Err(invalid_args(call, &format!("unknown tool {other}"))),
    }
}

/// Shared batched-execution context for one engine run: the
/// run-owned executor and the run-owned execution semaphore.
/// Cloned per lane; never shared across runs.
pub struct BatchContext<E> {
    pub executor: Arc<E>,
    pub sema: Arc<Semaphore>,
}

impl<E> Clone for BatchContext<E> {
    fn clone(&self) -> Self {
        Self {
            executor: Arc::clone(&self.executor),
            sema: Arc::clone(&self.sema),
        }
    }
}

impl<E> std::fmt::Debug for BatchContext<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BatchContext").finish_non_exhaustive()
    }
}

/// Why a launch froze: the call budget ran out, or the lane
/// deadline passed. The caller records the same reason for
/// its stub disposition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FreezeKind {
    Calls,
    Deadline,
}

/// Per-launch gate verdict from the caller's budget/cancel
/// predicates, evaluated in the serial loop's order (cancel,
/// then call budget, then deadline) at each launch instant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchGate {
    Proceed,
    Freeze(FreezeKind),
    Abort,
}

/// The lane was cancelled during launch; in-flight handles
/// were dropped (detached) and their results discarded,
/// exactly as a serial lane's unserved remainder.
#[derive(Debug)]
pub struct BatchCancelled;

/// Per-call disposition after [`execute_reply_batch`], one
/// slot per emitted call in reply order. Served count always
/// equals emitted count; nothing is silently dropped.
#[derive(Debug)]
pub enum CallOutcome {
    /// Executed (unique leader). Carries the result and the
    /// in-task execution duration in ms (permit queue wait
    /// excluded). A spawned-task panic lands here as
    /// `Err("batched call failed internally")` with `0` ms —
    /// the panic payload is never surfaced.
    Launched(Result<ToolResult, String>, u64),
    /// Single-flight duplicate of the leader at this index:
    /// never launched, never held a permit. The caller serves
    /// the leader's result through the same post-processing.
    DuplicateOf(usize),
    /// Resolved inline without launching: malformed arguments
    /// or a non-read-only (v1: unknown) tool name, carrying
    /// the exact serial error string.
    InlineError(String),
    /// Launched but unfinished when a deadline freeze
    /// collected: the caller serves the deadline error row.
    DeadlineUnfinished,
    /// Never launched (frozen prefix): the caller serves the
    /// synthetic budget stub.
    NotLaunched,
}

/// Spawned leader handle: (result, in-task execution ms).
type BatchHandle = JoinHandle<(Result<ToolResult, String>, u64)>;

/// Execute one reply's tool calls under the batching rules,
/// returning one [`CallOutcome`] per call in reply order.
///
/// Launches are a prefix of the reply's launchable calls in
/// reply order: the launcher (running in the caller's task)
/// consults `gate` before every call (leaders, single-flight
/// duplicates, and inline resolutions alike, preserving
/// serial `max_calls`/cancel/deadline parity), acquires the
/// semaphore permit for unique leaders, re-verifies
/// `launch_ok` at the launch moment (the permit wait may have
/// crossed the deadline), then spawns the execution task
/// owning the permit — so launch starts are in reply order by
/// construction and completion order is unconstrained.
/// Malformed-argument calls and calls whose tool is not in
/// the read-only allowlist resolve inline at their position
/// (exact serial error strings; v1 has no known non-read-only
/// tools, so inline means the unknown-tool error) and never
/// acquire permits, but they do consult `gate` like every
/// other served call. Duplicate `(name, canonical arguments)`
/// calls within the reply are single-flighted to their first
/// launchable occurrence.
///
/// On a deadline freeze the collect phase polls finished
/// handles instead of awaiting: finished leaders serve real
/// results, unfinished ones become
/// [`CallOutcome::DeadlineUnfinished`] and their handles are
/// aborted so the tasks release their permits promptly. On
/// any other freeze (or no freeze) leaders
/// are awaited in call order. `Abort` drops every handle and
/// returns [`BatchCancelled`]. The scheduler knows nothing
/// about budgets, evidence, or messages — the caller owns all
/// post-processing and stub text.
pub async fn execute_reply_batch<E, F, G>(
    executor: Arc<E>,
    calls: &[ToolCall],
    parsed: &[Option<Value>],
    sema: Arc<Semaphore>,
    gate: &mut F,
    launch_ok: &mut G,
) -> Result<Vec<CallOutcome>, BatchCancelled>
where
    E: ToolExecutor + 'static,
    F: FnMut(usize) -> LaunchGate,
    G: FnMut() -> LaunchGate,
{
    let mut slots: Vec<Option<CallOutcome>> = (0..calls.len()).map(|_| None).collect();
    let mut handles: HashMap<usize, BatchHandle> = HashMap::new();
    let mut leaders: HashMap<(String, String), usize> = HashMap::new();
    let mut frozen: Option<FreezeKind> = None;

    for (idx, call) in calls.iter().enumerate() {
        if frozen.is_some() {
            slots[idx] = Some(CallOutcome::NotLaunched);
            continue;
        }
        // Inline resolutions still consult the gate (and count
        // against the caller's budget on Proceed): serial
        // checks cancel/budget/deadline before serving every
        // call, inline errors included, so an all-malformed
        // reply freezes at the budget exactly like serial.
        let inline_error = if parsed[idx].is_none() {
            Some(invalid_args(call, "arguments are not a JSON object"))
        } else if !is_read_only_tool(&call.name) {
            Some(invalid_args(call, &format!("unknown tool {}", call.name)))
        } else {
            None
        };
        if let Some(error) = inline_error {
            match gate(idx) {
                LaunchGate::Abort => return Err(BatchCancelled),
                LaunchGate::Freeze(kind) => {
                    frozen = Some(kind);
                    slots[idx] = Some(CallOutcome::NotLaunched);
                }
                LaunchGate::Proceed => {
                    slots[idx] = Some(CallOutcome::InlineError(error));
                }
            }
            continue;
        }
        let Some(args) = &parsed[idx] else {
            // Malformed calls resolved inline above.
            continue;
        };
        // Consult the gate before deduplicating so single-flight
        // duplicates count against `max_calls`, cancel, and
        // deadline identically to the serial dispatch.
        match gate(idx) {
            LaunchGate::Abort => return Err(BatchCancelled),
            LaunchGate::Freeze(kind) => {
                frozen = Some(kind);
                slots[idx] = Some(CallOutcome::NotLaunched);
                continue;
            }
            LaunchGate::Proceed => {}
        }
        let key = (call.name.clone(), canonical_arguments(&call.arguments));
        if let Some(&leader) = leaders.get(&key) {
            slots[idx] = Some(CallOutcome::DuplicateOf(leader));
            continue;
        }
        // The launcher acquires in reply order before
        // spawning, so launch order needs no semaphore
        // fairness. A closed semaphore is unreachable under
        // run ownership (the Arc outlives every lane); freeze
        // as the least-wrong disposition so served count still
        // equals emitted count.
        let permit = match Arc::clone(&sema).acquire_owned().await {
            Ok(permit) => permit,
            Err(_) => {
                frozen = Some(FreezeKind::Deadline);
                slots[idx] = Some(CallOutcome::NotLaunched);
                continue;
            }
        };
        // Re-verify at the launch moment: the permit wait may
        // have carried this launch past the deadline (or into
        // cancellation), which the pre-acquire gate could not
        // observe. `launch_ok` is the caller's non-counting
        // deadline/cancel predicate; the budget was already
        // counted by `gate` above.
        match launch_ok() {
            LaunchGate::Abort => {
                drop(permit);
                return Err(BatchCancelled);
            }
            LaunchGate::Freeze(kind) => {
                drop(permit);
                frozen = Some(kind);
                slots[idx] = Some(CallOutcome::NotLaunched);
                continue;
            }
            LaunchGate::Proceed => {}
        }
        leaders.insert(key, idx);
        let task_executor = Arc::clone(&executor);
        let task_call = call.clone();
        let task_args = args.clone();
        let handle = tokio::spawn(async move {
            let _permit = permit;
            let started = Instant::now();
            let result = task_executor.execute(&task_call, &task_args).await;
            (result, elapsed_ms(started))
        });
        handles.insert(idx, handle);
    }

    // Collect leaders in call order. A deadline freeze polls
    // instead of awaiting (see fn docs); every other path
    // awaits each leader's real result.
    let deadline_freeze = frozen == Some(FreezeKind::Deadline);
    for (idx, slot) in slots.iter_mut().enumerate() {
        if slot.is_some() {
            continue;
        }
        let Some(handle) = handles.remove(&idx) else {
            continue;
        };
        let outcome = if deadline_freeze && !handle.is_finished() {
            // Abort so the detached task releases its
            // run-owned permit promptly instead of holding it
            // to natural completion while other lanes block
            // on acquire.
            handle.abort();
            CallOutcome::DeadlineUnfinished
        } else {
            match handle.await {
                Ok((result, ms)) => CallOutcome::Launched(result, ms),
                Err(_) => {
                    CallOutcome::Launched(Err("batched call failed internally".to_string()), 0)
                }
            }
        };
        *slot = Some(outcome);
    }

    let mut outcomes = Vec::with_capacity(slots.len());
    for slot in slots {
        outcomes.push(slot.unwrap_or(CallOutcome::NotLaunched));
    }
    Ok(outcomes)
}
