//! Angelo fork: a turn numbers its model requests, and a dynamic tool call names the one that
//! wrote it (ANGELO.md, "which model request wrote a tool call").

use super::*;
use crate::session::tests::make_session_and_context;
use pretty_assertions::assert_eq;

fn step(written_in: u64, current: u64, exec_cell_id: Option<&str>) -> Option<DynamicToolCallStep> {
    Some(DynamicToolCallStep {
        written_in,
        current,
        exec_cell_id: exec_cell_id.map(str::to_string),
    })
}

#[tokio::test]
async fn requests_are_numbered_in_order_and_a_retry_keeps_its_number() {
    let (_session, turn) = make_session_and_context().await;
    let turn = Arc::new(turn);
    let first = StepContext::for_test(Arc::clone(&turn));
    let second = StepContext::for_test(Arc::clone(&turn));

    assert_eq!(first.begin_model_request(), (0, true));
    // The same step again (a retried request) keeps its number, counts nothing and is not new.
    assert_eq!(first.begin_model_request(), (0, false));
    assert_eq!(second.begin_model_request(), (1, true));
    assert_eq!(turn.model_requests.load(Ordering::Acquire), 2);
}

#[tokio::test]
async fn a_call_names_the_request_that_wrote_it_and_the_latest() {
    let (_session, turn) = make_session_and_context().await;
    let turn = Arc::new(turn);
    let cell_step = StepContext::for_test(Arc::clone(&turn));
    cell_step.begin_model_request();
    // While its own request is the latest, a direct call and a cell's call both name it.
    assert_eq!(cell_step.dynamic_tool_call_step(None), step(0, 0, None));
    assert_eq!(
        cell_step.dynamic_tool_call_step(Some("7".to_string())),
        step(0, 0, Some("7"))
    );

    // The cell yielded and the turn sent two more requests: a call the cell makes now still
    // names request 0, and the latest is request 2.
    StepContext::for_test(Arc::clone(&turn)).begin_model_request();
    let latest = StepContext::for_test(Arc::clone(&turn));
    latest.begin_model_request();
    assert_eq!(
        cell_step.dynamic_tool_call_step(Some("7".to_string())),
        step(0, 2, Some("7"))
    );
    assert_eq!(latest.dynamic_tool_call_step(None), step(2, 2, None));
}

#[tokio::test]
async fn a_step_no_request_ran_with_names_none() {
    let (_session, turn) = make_session_and_context().await;
    let turn = Arc::new(turn);
    StepContext::for_test(Arc::clone(&turn)).begin_model_request();
    let unsent = StepContext::for_test(Arc::clone(&turn));
    assert_eq!(unsent.dynamic_tool_call_step(None), None);
}

#[tokio::test]
async fn each_turn_numbers_its_own_requests() {
    let (_session, first_turn) = make_session_and_context().await;
    let (_session, second_turn) = make_session_and_context().await;
    let first_turn = Arc::new(first_turn);
    StepContext::for_test(Arc::clone(&first_turn)).begin_model_request();
    StepContext::for_test(Arc::clone(&first_turn)).begin_model_request();
    let second = StepContext::for_test(Arc::new(second_turn));
    assert_eq!(second.begin_model_request(), (0, true));
}
