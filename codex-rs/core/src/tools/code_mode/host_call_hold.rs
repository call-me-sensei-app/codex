//! Holds a yielded exec cell open while one of its host tool calls is unanswered.
//!
//! A dynamic tool the client marks as a wait (`code_mode_hold_dynamic_tools` in the config) is
//! answered by the app-server client after a wait of its own: a background job, a person. When
//! the code-mode host's yield timer fires while a cell is still waiting for such an answer, the
//! yield gives the model nothing new and costs it a `wait` request, so core keeps waiting on the
//! cell instead. Other dynamic tools yield as before, so the model keeps its chance to start
//! other work while they run. It returns once the cell finishes, a wait brings new output, the
//! cell yields with no host call outstanding, the step is preempted, a wait fails, or
//! `HOLD_CEILING` passes; output from every wait is returned together. A yield the script asked
//! for (`yield_control()`, which returns before the timer) is never held.
//!
//! A step steering cannot preempt (instant interrupt off: no preempt token) is held too. There a
//! steer is read only at the next model request, and a yield only spends that request on a
//! `wait` poll, from which a model may instead end its turn while the call is still unanswered
//! (Angelo 1.0.10: a script approval was cancelled 31 s after its card appeared). An interrupt
//! still ends a hold at once: it aborts the turn and terminates its cells.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use codex_code_mode::CellId;
use codex_code_mode::RuntimeResponse;
use codex_code_mode::WaitOutcome;
use codex_protocol::dynamic_tools::DynamicToolNamespaceTool;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_tools::ToolName;
use tokio_util::sync::CancellationToken;

/// Longest a yielded cell is held for its unanswered host tool calls; past it (checked before each
/// wait, so by up to one wait period more) the yield reaches the model as before. Core puts no
/// timeout on a dynamic tool call, so this is the backstop for a client that never answers. It sits
/// above the longest waits a listed tool is expected to hold a call for (up to half an hour), so
/// such a wait never costs a poll; a steer or an interrupt still ends a hold at once.
pub(super) const HOLD_CEILING: Duration = Duration::from_secs(35 * 60);

/// Shortest period of each wait while holding, so a cell asking to yield at once is not polled in
/// a loop.
pub(super) const MIN_HOLD_WAIT: Duration = Duration::from_secs(1);

/// A yield this much earlier than its yield time was asked for by the script, not by the timer.
const EARLY_YIELD_MARGIN: Duration = Duration::from_millis(250);

/// Host tool calls still awaiting their client's answer, per cell.
#[derive(Clone, Default)]
pub(super) struct PendingHostCalls {
    calls: Arc<Mutex<HashMap<CellId, usize>>>,
}

impl PendingHostCalls {
    /// Counts a host call of `cell_id` as pending until the returned guard drops.
    pub(super) fn start(&self, cell_id: &CellId) -> PendingHostCall {
        *self.lock().entry(cell_id.clone()).or_default() += 1;
        PendingHostCall {
            calls: self.clone(),
            cell_id: cell_id.clone(),
        }
    }

    pub(super) fn any(&self, cell_id: &CellId) -> bool {
        self.lock().contains_key(cell_id)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<CellId, usize>> {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

pub(super) struct PendingHostCall {
    calls: PendingHostCalls,
    cell_id: CellId,
}

impl Drop for PendingHostCall {
    fn drop(&mut self) {
        let mut calls = self.calls.lock();
        if let Some(count) = calls.get_mut(&self.cell_id) {
            *count -= 1;
            if *count == 0 {
                calls.remove(&self.cell_id);
            }
        }
    }
}

/// Whether `tool_name` is one of the turn's dynamic tools (which the app-server client answers)
/// that the client listed in `listed` (the config's `code_mode_hold_dynamic_tools` for a hold,
/// `code_mode_forward_dynamic_tool_images` for image delivery) by the name it declared the tool
/// with (`render`, in whatever namespace, deferred or not), by the name code mode gives it
/// (`scene__render`), or by the identifier the model calls (`tools.render_preview` for a tool
/// named `render-preview`). A call to a listed tool for the hold holds its cell; one listed in
/// `serial_dynamic_tools` runs one at a time (`ToolCallRuntime::handle_tool_call_with_source`).
pub(crate) fn is_listed_dynamic_tool(
    dynamic_tools: &[DynamicToolSpec],
    listed: &[String],
    tool_name: &ToolName,
) -> bool {
    if listed.is_empty() {
        return false;
    }
    let tool_name = tool_name.clone().with_default_namespace();
    let named = codex_tools::code_mode_name_for_tool_name(&tool_name);
    let called = codex_code_mode::normalize_code_mode_identifier(&named);
    listed
        .iter()
        .any(|name| *name == tool_name.name || *name == named || *name == called)
        && is_dynamic_tool(dynamic_tools, &tool_name)
}

fn is_dynamic_tool(dynamic_tools: &[DynamicToolSpec], tool_name: &ToolName) -> bool {
    dynamic_tools.iter().any(|spec| match spec {
        DynamicToolSpec::Function(function) => {
            ToolName::new(None, function.name.clone()).with_default_namespace() == *tool_name
        }
        DynamicToolSpec::Namespace(namespace) => {
            tool_name.namespace.as_deref() == Some(namespace.name.as_str())
                && namespace.tools.iter().any(|tool| match tool {
                    DynamicToolNamespaceTool::Function(function) => function.name == tool_name.name,
                })
        }
    })
}

/// Keeps waiting on a yielded cell while it has pending host calls (module docs). `observed` is
/// how long the request that produced `response` took, used when the host reports no duration;
/// `yield_time` is the yield time that request asked for.
#[allow(clippy::too_many_arguments)]
pub(super) async fn hold_open<W, F>(
    mut response: RuntimeResponse,
    observed: Duration,
    yield_time: Duration,
    pending: &PendingHostCalls,
    preempt: Option<&CancellationToken>,
    ceiling: Duration,
    mut wait: W,
) -> RuntimeResponse
where
    W: FnMut(CellId, Duration) -> F,
    F: Future<Output = Result<WaitOutcome, String>>,
{
    // Without a preempt token nothing preempts the step: steering waits for the next model
    // request either way (module docs), so the hold only ends on its own conditions.
    let unpreemptible = CancellationToken::new();
    let preempt = preempt.unwrap_or(&unpreemptible);
    let started = Instant::now();
    let period = yield_time.max(MIN_HOLD_WAIT);
    let mut took = response.code_mode_host_duration().unwrap_or(observed);
    let mut asked = yield_time;
    loop {
        let RuntimeResponse::Yielded { cell_id, .. } = &response else {
            return response;
        };
        if !pending.any(cell_id)
            || preempt.is_cancelled()
            || started.elapsed() >= ceiling
            || took.saturating_add(EARLY_YIELD_MARGIN) < asked
        {
            return response;
        }
        let wait_started = Instant::now();
        match wait(cell_id.clone(), period).await {
            Ok(WaitOutcome::LiveCell(next)) => {
                let new_output = matches!(
                    &next,
                    RuntimeResponse::Yielded { content_items, .. } if !content_items.is_empty()
                );
                took = next
                    .code_mode_host_duration()
                    .unwrap_or_else(|| wait_started.elapsed());
                asked = period;
                response = merge(response, next);
                // New output is news for the model: hand it over rather than let it pile up.
                if new_output {
                    return response;
                }
            }
            // The model sees the yield; its own `wait` then reports what happened.
            Ok(WaitOutcome::MissingCell(_)) | Err(_) => return response,
        }
    }
}

/// `next` with the output and host time of the `held` yield before it.
fn merge(held: RuntimeResponse, next: RuntimeResponse) -> RuntimeResponse {
    let (mut items, held_duration) = match held {
        RuntimeResponse::Yielded {
            content_items,
            code_mode_host_duration,
            ..
        }
        | RuntimeResponse::Terminated {
            content_items,
            code_mode_host_duration,
            ..
        }
        | RuntimeResponse::Result {
            content_items,
            code_mode_host_duration,
            ..
        } => (content_items, code_mode_host_duration),
    };
    let total = |next: Option<Duration>| match (held_duration, next) {
        (Some(held), Some(next)) => Some(held.saturating_add(next)),
        (held, next) => next.or(held),
    };
    match next {
        RuntimeResponse::Yielded {
            cell_id,
            content_items,
            code_mode_host_duration,
        } => {
            items.extend(content_items);
            RuntimeResponse::Yielded {
                cell_id,
                content_items: items,
                code_mode_host_duration: total(code_mode_host_duration),
            }
        }
        RuntimeResponse::Terminated {
            cell_id,
            content_items,
            code_mode_host_duration,
        } => {
            items.extend(content_items);
            RuntimeResponse::Terminated {
                cell_id,
                content_items: items,
                code_mode_host_duration: total(code_mode_host_duration),
            }
        }
        RuntimeResponse::Result {
            cell_id,
            content_items,
            error_text,
            result_buffered_for,
            code_mode_host_duration,
        } => {
            items.extend(content_items);
            RuntimeResponse::Result {
                cell_id,
                content_items: items,
                error_text,
                result_buffered_for,
                code_mode_host_duration: total(code_mode_host_duration),
            }
        }
    }
}

#[cfg(test)]
#[path = "host_call_hold_tests.rs"]
mod tests;
