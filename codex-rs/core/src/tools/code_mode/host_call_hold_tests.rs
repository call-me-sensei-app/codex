//! Checks which tools count as host tools, the pending-call count, and when a yielded cell is
//! held, released and merged.

use super::*;
use codex_code_mode::FunctionCallOutputContentItem;
use codex_protocol::dynamic_tools::DynamicToolFunctionSpec;
use codex_protocol::dynamic_tools::DynamicToolNamespaceSpec;
use pretty_assertions::assert_eq;
use std::cell::RefCell;
use std::collections::VecDeque;

/// The yield time the scripted cells ask for; a timer yield takes at least this long.
const YIELD: Duration = Duration::from_millis(2000);

fn function(name: &str) -> DynamicToolFunctionSpec {
    DynamicToolFunctionSpec {
        output_schema: None,
        name: name.to_string(),
        description: String::new(),
        input_schema: serde_json::json!({"type": "object"}),
        defer_loading: false,
    }
}

fn cell() -> CellId {
    CellId::new("cell-1".to_string())
}

fn text(value: &str) -> FunctionCallOutputContentItem {
    FunctionCallOutputContentItem::InputText {
        text: value.to_string(),
    }
}

fn yielded(items: &[&str], millis: u64) -> RuntimeResponse {
    RuntimeResponse::Yielded {
        cell_id: cell(),
        content_items: items.iter().map(|item| text(item)).collect(),
        code_mode_host_duration: Some(Duration::from_millis(millis)),
    }
}

fn result(items: &[&str], millis: u64) -> RuntimeResponse {
    RuntimeResponse::Result {
        cell_id: cell(),
        content_items: items.iter().map(|item| text(item)).collect(),
        error_text: None,
        result_buffered_for: Duration::ZERO,
        code_mode_host_duration: Some(Duration::from_millis(millis)),
    }
}

/// One scripted wait: its outcome, and the host call it answers first, if any.
type ScriptedWait = (Result<WaitOutcome, String>, Option<PendingHostCall>);

/// A scripted host: each wait returns the next outcome and may first answer a host call.
struct ScriptedWaits {
    outcomes: RefCell<VecDeque<ScriptedWait>>,
    periods: RefCell<Vec<Duration>>,
}

impl ScriptedWaits {
    fn new(outcomes: Vec<ScriptedWait>) -> Self {
        Self {
            outcomes: RefCell::new(outcomes.into()),
            periods: RefCell::new(Vec::new()),
        }
    }

    async fn wait(&self, cell_id: CellId, period: Duration) -> Result<WaitOutcome, String> {
        assert_eq!(cell_id, cell());
        self.periods.borrow_mut().push(period);
        let (outcome, answered) = self
            .outcomes
            .borrow_mut()
            .pop_front()
            .expect("an unexpected wait");
        drop(answered); // The host call answers during this wait.
        outcome
    }

    fn count(&self) -> usize {
        self.periods.borrow().len()
    }
}

/// `hold_open` with the step preemptible (a fresh token) unless `preempt` says otherwise.
async fn hold(
    response: RuntimeResponse,
    yield_time: Duration,
    pending: &PendingHostCalls,
    preempt: Option<&CancellationToken>,
    ceiling: Duration,
    waits: &ScriptedWaits,
) -> RuntimeResponse {
    hold_open(
        response,
        Duration::ZERO,
        yield_time,
        pending,
        preempt,
        ceiling,
        |id, period| waits.wait(id, period),
    )
    .await
}

#[test]
fn only_listed_dynamic_tools_hold_their_cell() {
    let tools = vec![
        DynamicToolSpec::Function(function("workers_status")),
        DynamicToolSpec::Function(function("move_object")),
        DynamicToolSpec::Function(function("render-preview")),
        DynamicToolSpec::Namespace(DynamicToolNamespaceSpec {
            name: "scene".to_string(),
            description: String::new(),
            tools: vec![DynamicToolNamespaceTool::Function(function("render"))],
        }),
        DynamicToolSpec::Namespace(DynamicToolNamespaceSpec {
            name: "jobs_".to_string(),
            description: String::new(),
            tools: vec![DynamicToolNamespaceTool::Function(function("wait"))],
        }),
        // A namespace a client defers tools into: listed by the tool's own name.
        DynamicToolSpec::Namespace(DynamicToolNamespaceSpec {
            name: "more".to_string(),
            description: String::new(),
            tools: vec![
                DynamicToolNamespaceTool::Function(function("job_status")),
                DynamicToolNamespaceTool::Function(function("move_light")),
            ],
        }),
    ];
    // Code-mode names: `scene__render` (namespace joined with `__`), `jobs_wait` (a namespace that
    // ends in `_` is joined directly), `render_preview` (the identifier the model calls).
    let held = vec![
        "workers_status".to_string(),
        "scene__render".to_string(),
        "jobs_wait".to_string(),
        "render_preview".to_string(),
        "job_status".to_string(),
        "shell".to_string(),
    ];
    let cases = [
        (ToolName::plain("workers_status"), true),
        (ToolName::namespaced("functions", "workers_status"), true),
        (ToolName::namespaced("scene", "render"), true),
        (ToolName::namespaced("jobs_", "wait"), true),
        (ToolName::plain("render-preview"), true),
        (ToolName::namespaced("more", "job_status"), true),
        // A dynamic tool the client did not list, and listed names that are not dynamic tools.
        (ToolName::plain("move_object"), false),
        (ToolName::plain("render"), false),
        (ToolName::namespaced("scene", "workers_status"), false),
        (ToolName::namespaced("more", "move_light"), false),
        (ToolName::plain("shell"), false),
    ];
    for (tool_name, expected) in cases {
        assert_eq!(
            is_listed_dynamic_tool(&tools, &held, &tool_name),
            expected,
            "{tool_name}"
        );
    }
    assert!(!is_listed_dynamic_tool(
        &tools,
        &[],
        &ToolName::plain("workers_status")
    ));
}

#[test]
fn a_cell_has_pending_host_calls_until_every_guard_drops() {
    let pending = PendingHostCalls::default();
    let first = pending.start(&cell());
    let second = pending.start(&cell());
    drop(first);
    assert!(pending.any(&cell()));
    drop(second);
    assert!(!pending.any(&cell()));
}

#[tokio::test]
async fn a_yield_without_pending_host_calls_reaches_the_model() {
    let pending = PendingHostCalls::default();
    let preempt = CancellationToken::new();
    let waits = ScriptedWaits::new(Vec::new());
    let response = hold(
        yielded(&["a"], 2000),
        YIELD,
        &pending,
        Some(&preempt),
        HOLD_CEILING,
        &waits,
    )
    .await;
    assert_eq!((response, waits.count()), (yielded(&["a"], 2000), 0));
}

#[tokio::test]
async fn a_held_cell_returns_its_result_with_all_output() {
    let pending = PendingHostCalls::default();
    let preempt = CancellationToken::new();
    let call = pending.start(&cell());
    let waits = ScriptedWaits::new(vec![
        (Ok(WaitOutcome::LiveCell(yielded(&[], 2000))), None),
        (Ok(WaitOutcome::LiveCell(result(&["b"], 7))), Some(call)),
    ]);
    let response = hold(
        yielded(&["a"], 2000),
        YIELD,
        &pending,
        Some(&preempt),
        HOLD_CEILING,
        &waits,
    )
    .await;
    assert_eq!(response, result(&["a", "b"], 4007));
    assert_eq!(*waits.periods.borrow(), vec![YIELD, YIELD]);
}

#[tokio::test]
async fn a_cell_still_running_after_the_answer_yields_to_the_model() {
    let pending = PendingHostCalls::default();
    let preempt = CancellationToken::new();
    let call = pending.start(&cell());
    let waits = ScriptedWaits::new(vec![(
        Ok(WaitOutcome::LiveCell(yielded(&[], 2000))),
        Some(call),
    )]);
    let response = hold(
        yielded(&["a"], 2000),
        YIELD,
        &pending,
        Some(&preempt),
        HOLD_CEILING,
        &waits,
    )
    .await;
    assert_eq!(response, yielded(&["a"], 4000));
}

#[tokio::test]
async fn new_output_while_held_is_handed_to_the_model() {
    let pending = PendingHostCalls::default();
    let preempt = CancellationToken::new();
    let _call = pending.start(&cell());
    let waits = ScriptedWaits::new(vec![
        (Ok(WaitOutcome::LiveCell(yielded(&[], 2000))), None),
        (
            Ok(WaitOutcome::LiveCell(yielded(&["progress"], 2000))),
            None,
        ),
    ]);
    let response = hold(
        yielded(&["a"], 2000),
        YIELD,
        &pending,
        Some(&preempt),
        HOLD_CEILING,
        &waits,
    )
    .await;
    assert_eq!(
        (response, waits.count()),
        (yielded(&["a", "progress"], 6000), 2)
    );
}

#[tokio::test]
async fn a_yield_the_script_asked_for_is_not_held() {
    // `yield_control()` returns well before the yield time, unlike the timer; so does a held wait.
    let pending = PendingHostCalls::default();
    let preempt = CancellationToken::new();
    let _call = pending.start(&cell());
    let none = ScriptedWaits::new(Vec::new());
    let early = hold(
        yielded(&["started"], 30),
        YIELD,
        &pending,
        Some(&preempt),
        HOLD_CEILING,
        &none,
    )
    .await;
    let later = ScriptedWaits::new(vec![(Ok(WaitOutcome::LiveCell(yielded(&[], 40))), None)]);
    let held_then_early = hold(
        yielded(&["a"], 2000),
        YIELD,
        &pending,
        Some(&preempt),
        HOLD_CEILING,
        &later,
    )
    .await;
    assert_eq!(
        (early, held_then_early, none.count(), later.count()),
        (yielded(&["started"], 30), yielded(&["a"], 2040), 0, 1)
    );
}

#[tokio::test]
async fn a_zero_yield_time_waits_at_least_the_floor() {
    let pending = PendingHostCalls::default();
    let preempt = CancellationToken::new();
    let call = pending.start(&cell());
    let waits = ScriptedWaits::new(vec![(
        Ok(WaitOutcome::LiveCell(result(&[], 900))),
        Some(call),
    )]);
    let response = hold(
        yielded(&[], 1),
        Duration::ZERO,
        &pending,
        Some(&preempt),
        HOLD_CEILING,
        &waits,
    )
    .await;
    assert_eq!(
        (response, waits.periods.borrow().clone()),
        (result(&[], 901), vec![MIN_HOLD_WAIT])
    );
}

#[tokio::test]
async fn a_step_steering_cannot_preempt_is_held_too() {
    // Instant interrupt off (no preempt token): Angelo's launch. The yield is held until the
    // answer, so the model never gets a "still running" result to end its turn on.
    let pending = PendingHostCalls::default();
    let call = pending.start(&cell());
    let waits = ScriptedWaits::new(vec![
        (Ok(WaitOutcome::LiveCell(yielded(&[], 2000))), None),
        (Ok(WaitOutcome::LiveCell(result(&["done"], 50))), Some(call)),
    ]);
    let response = hold(
        yielded(&[], 2000),
        YIELD,
        &pending,
        None,
        HOLD_CEILING,
        &waits,
    )
    .await;
    assert_eq!((response, waits.count()), (result(&["done"], 4050), 2));
}

#[tokio::test]
async fn preemption_the_ceiling_and_failed_waits_release_the_yield() {
    let pending = PendingHostCalls::default();
    let _call = pending.start(&cell());
    let none = ScriptedWaits::new(Vec::new());
    let preempted_token = CancellationToken::new();
    preempted_token.cancel();
    let preempted = hold(
        yielded(&["a"], 2000),
        YIELD,
        &pending,
        Some(&preempted_token),
        HOLD_CEILING,
        &none,
    )
    .await;
    let preempt = CancellationToken::new();
    let past_ceiling = hold(
        yielded(&["a"], 2000),
        YIELD,
        &pending,
        Some(&preempt),
        Duration::ZERO,
        &none,
    )
    .await;
    assert_eq!(
        (preempted, past_ceiling, none.count()),
        (yielded(&["a"], 2000), yielded(&["a"], 2000), 0)
    );

    let failures = ScriptedWaits::new(vec![
        (Err("host gone".to_string()), None),
        (Ok(WaitOutcome::MissingCell(result(&[], 0))), None),
    ]);
    for _ in 0..2 {
        let response = hold(
            yielded(&["a"], 2000),
            YIELD,
            &pending,
            Some(&preempt),
            HOLD_CEILING,
            &failures,
        )
        .await;
        assert_eq!(response, yielded(&["a"], 2000));
    }
}
