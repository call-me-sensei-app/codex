//! A listed dynamic tool's images reach the model even when the script never forwards them
//! (`code_mode_forward_dynamic_tool_images`), proven by replaying recorded Angelo exec cells
//! through the real code-mode host.
//!
//! `code_mode_tool_images_replay.json` holds exec cells from recorded Angelo rollouts: the source
//! as the model wrote it and every dynamic tool call's recorded answer, with each distinct
//! recorded picture replaced by a small distinct PNG. A fake model sends the cell (and `wait`s
//! while it runs) and a fake client answers each tool call with its recording. Each cell runs with
//! the image tools listed and without any list (upstream behaviour), and the outputs the model got
//! are compared:
//! * `lost`: every recorded cell whose script dropped a tool's picture (`forEach(image)` throwing,
//!   `text(view)`, JSON-only reads). Unlisted, the replay loses the same pictures as the recording;
//!   listed, every picture arrives exactly once, the script's error stays, and the text differs
//!   only where a delivered picture's data URL became `[image delivered]`. A list that does not
//!   name the tool changes nothing.
//! * `wait`: the recorded cells that forwarded their pictures on a later `wait`; with slow answers
//!   and short yields, each picture arrives exactly once, on the first response after the answer.
//! * `forwards`: a fixed-rule sample of cells that already forward: listed, the output is the same
//!   item for item (apart from the wall time), with no duplicate.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use anyhow::Result;
use codex_core::StartThreadOptions;
use codex_core::TurnInputRequest;
use codex_features::Feature;
use codex_protocol::config_types::CollaborationMode;
use codex_protocol::config_types::ModeKind;
use codex_protocol::config_types::Settings;
use codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem;
use codex_protocol::dynamic_tools::DynamicToolFunctionSpec;
use codex_protocol::dynamic_tools::DynamicToolNamespaceSpec;
use codex_protocol::dynamic_tools::DynamicToolNamespaceTool;
use codex_protocol::dynamic_tools::DynamicToolResponse;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_protocol::models::PermissionProfile;
use codex_protocol::openai_models::InputModality;
use codex_protocol::openai_models::ToolMode;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::user_input::UserInput;
use core_test_support::responses;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_custom_tool_call;
use core_test_support::responses::ev_function_call;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::sse;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::test_codex;
use core_test_support::test_codex::turn_permission_fields;
use core_test_support::wait_for_event_match;
use core_test_support::wait_for_event_with_timeout;
use futures::StreamExt;
use pretty_assertions::assert_eq;
use serde::Deserialize;
use serde_json::Value;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::Respond;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path_regex;

const FIXTURE: &str = include_str!("code_mode_tool_images_replay.json");
const PLACEHOLDER: &str = "[image delivered]";
/// Cells replayed at once.
const PARALLEL_CELLS: usize = 4;

#[derive(Deserialize)]
struct Fixture {
    images: Vec<String>,
    cases: Vec<Case>,
}

#[derive(Clone, Debug, Deserialize)]
struct Case {
    name: String,
    group: String,
    source: String,
    tools: Vec<ToolRef>,
    /// The tools whose recorded answers carry images.
    listed: Vec<String>,
    calls: Vec<Call>,
    image_count: usize,
    recorded_responses: Vec<Recorded>,
}

#[derive(Clone, Debug, Deserialize)]
struct ToolRef {
    namespace: Option<String>,
    tool: String,
}

#[derive(Clone, Debug, Deserialize)]
struct Call {
    namespace: Option<String>,
    tool: String,
    arguments: Value,
    success: bool,
    content: Vec<Content>,
}

#[derive(Clone, Debug, Deserialize)]
struct Content {
    text: Option<String>,
    image: Option<usize>,
}

#[derive(Clone, Debug, Deserialize)]
struct Recorded {
    images: Vec<i64>,
}

fn fixture() -> Fixture {
    serde_json::from_str(FIXTURE).expect("replay fixture parses")
}

/// How one replay runs.
#[derive(Clone, Copy)]
struct Timing {
    /// The exec yield time (config default) and each `wait`'s; None keeps the defaults.
    yield_ms: Option<u64>,
    /// How long the client takes to answer a call whose answer has no image.
    slow_answer: Duration,
}

const IMMEDIATE: Timing = Timing {
    yield_ms: None,
    slow_answer: Duration::ZERO,
};

/// The outputs the model got for the cell, in order (the exec's, then each wait's).
struct Replay {
    outputs: Vec<Output>,
    /// When each answer carrying images was submitted, with those images.
    image_answers: Vec<(Instant, Vec<usize>)>,
    unanswered: Vec<String>,
}

struct Output {
    items: Vec<Value>,
    /// When the model request that carried this output arrived.
    requested_at: Instant,
}

impl Output {
    fn images(&self, images: &[String]) -> Vec<Option<usize>> {
        self.items
            .iter()
            .filter(|item| item["type"] == "input_image")
            .map(|item| {
                images
                    .iter()
                    .position(|url| item["image_url"].as_str() == Some(url.as_str()))
            })
            .collect()
    }

    /// The items with the wall-time header normalized and, when given, every image dropped and
    /// each of `replace` in text turned into the placeholder.
    fn normalized(&self, drop_images: bool, replace: &[String]) -> Vec<Value> {
        self.items
            .iter()
            .filter(|item| !(drop_images && item["type"] == "input_image"))
            .map(|item| {
                let mut item = item.clone();
                if let Some(text) = item["text"].as_str() {
                    let mut text = normalize_wall_time(text);
                    for url in replace {
                        text = text.replace(url.as_str(), PLACEHOLDER);
                    }
                    item["text"] = Value::String(text);
                }
                item
            })
            .collect()
    }
}

fn normalize_wall_time(text: &str) -> String {
    match text.split_once("\nWall time ") {
        Some((status, rest)) => {
            let rest = rest.split_once('\n').map_or("", |(_, rest)| rest);
            format!("{status}\nWall time (normalized)\n{rest}")
        }
        None => text.to_string(),
    }
}

/// Answers model requests: the cell first, then `wait` while it runs, then a final message.
struct FakeModel {
    source: String,
    wait_yield_ms: u64,
    requests: Arc<Mutex<Vec<(Instant, Value)>>>,
}

impl Respond for FakeModel {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let compressed = request
            .headers
            .get("content-encoding")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("zstd"));
        let body = if compressed {
            zstd::stream::decode_all(std::io::Cursor::new(&request.body)).expect("zstd body")
        } else {
            request.body.clone()
        };
        let body: Value = serde_json::from_slice(&body).expect("request body is JSON");
        let index = {
            let mut requests = self.requests.lock().expect("requests lock");
            requests.push((Instant::now(), body.clone()));
            requests.len() - 1
        };
        let id = format!("resp-{index}");
        let events = if index == 0 {
            vec![
                ev_response_created(&id),
                ev_custom_tool_call("call-exec", "exec", &self.source),
                ev_completed(&id),
            ]
        } else if let Some(cell_id) = running_cell_id(&body) {
            vec![
                ev_response_created(&id),
                ev_function_call(
                    &format!("call-wait-{index}"),
                    "wait",
                    &serde_json::json!({ "cell_id": cell_id, "yield_time_ms": self.wait_yield_ms })
                        .to_string(),
                ),
                ev_completed(&id),
            ]
        } else {
            vec![
                ev_response_created(&id),
                ev_assistant_message(&format!("msg-{index}"), "done"),
                ev_completed(&id),
            ]
        };
        responses::sse_response(sse(events))
    }
}

/// The last tool output's items in a request.
fn last_output(body: &Value) -> Option<(String, Vec<Value>)> {
    body["input"].as_array()?.iter().rev().find_map(|item| {
        matches!(
            item["type"].as_str(),
            Some("custom_tool_call_output" | "function_call_output")
        )
        .then(|| {
            let items = match &item["output"] {
                Value::Array(items) => items.clone(),
                Value::String(text) => {
                    vec![serde_json::json!({"type": "input_text", "text": text})]
                }
                other => panic!("unexpected tool output {other}"),
            };
            (
                item["call_id"].as_str().unwrap_or_default().to_string(),
                items,
            )
        })
    })
}

fn running_cell_id(body: &Value) -> Option<String> {
    let (_, items) = last_output(body)?;
    items
        .first()?
        .get("text")?
        .as_str()?
        .strip_prefix("Script running with cell ID ")
        .and_then(|rest| rest.split('\n').next())
        .map(str::to_string)
}

fn dynamic_tools(case: &Case) -> Vec<DynamicToolSpec> {
    let function = |name: &str| DynamicToolFunctionSpec {
        output_schema: None,
        name: name.to_string(),
        description: format!("Replayed tool {name}."),
        input_schema: serde_json::json!({ "type": "object" }),
        defer_loading: false,
    };
    let mut namespaces: BTreeMap<String, Vec<DynamicToolNamespaceTool>> = BTreeMap::new();
    let mut specs = Vec::new();
    for tool in &case.tools {
        match &tool.namespace {
            Some(namespace) => namespaces
                .entry(namespace.clone())
                .or_default()
                .push(DynamicToolNamespaceTool::Function(function(&tool.tool))),
            None => specs.push(DynamicToolSpec::Function(function(&tool.tool))),
        }
    }
    specs.extend(namespaces.into_iter().map(|(name, tools)| {
        DynamicToolSpec::Namespace(DynamicToolNamespaceSpec {
            description: format!("Replayed namespace {name}."),
            name,
            tools,
        })
    }));
    specs
}

async fn start_turn(test: &TestCodex) -> Result<String> {
    let cwd = test.config.cwd.clone();
    let (sandbox_policy, permission_profile) =
        turn_permission_fields(PermissionProfile::Disabled, cwd.as_path());
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "replay the cell".to_string(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                environments: Some(codex_protocol::protocol::TurnEnvironmentRequests::new(
                    cwd,
                    Vec::new(),
                )),
                approval_policy: Some(AskForApproval::Never),
                sandbox_policy: Some(sandbox_policy),
                permission_profile,
                collaboration_mode: Some(CollaborationMode {
                    mode: ModeKind::Default,
                    settings: Settings {
                        model: test.session_configured.model.clone(),
                        reasoning_effort: None,
                        developer_instructions: None,
                    },
                }),
                ..Default::default()
            }),
        )
        .await?;
    Ok(wait_for_event_match(&test.codex, |event| match event {
        EventMsg::TurnStarted(event) => Some(event.turn_id.clone()),
        _ => None,
    })
    .await)
}

enum Next {
    Call(codex_protocol::dynamic_tools::DynamicToolCallRequest),
    Done,
}

/// Replays `case` with `listed` as the config list (None: no list, upstream behaviour).
async fn replay(
    case: &Case,
    images: &[String],
    listed: Option<Vec<String>>,
    timing: Timing,
) -> Result<Replay> {
    replay_on(case, images, listed, timing, ModelInput::TextAndImages).await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModelInput {
    TextAndImages,
    TextOnly,
}

async fn replay_on(
    case: &Case,
    images: &[String],
    listed: Option<Vec<String>>,
    timing: Timing,
    model_input: ModelInput,
) -> Result<Replay> {
    let server = MockServer::start().await;
    let requests = Arc::new(Mutex::new(Vec::new()));
    Mock::given(method("POST"))
        .and(path_regex(".*/responses$"))
        .respond_with(FakeModel {
            source: case.source.clone(),
            wait_yield_ms: timing.yield_ms.unwrap_or(10_000),
            requests: Arc::clone(&requests),
        })
        .mount(&server)
        .await;
    let mut builder = test_codex()
        .with_model_info_override("gpt-5.5", move |model_info| {
            model_info.tool_mode = Some(ToolMode::CodeMode);
            if model_input == ModelInput::TextOnly {
                model_info.input_modalities = vec![InputModality::Text];
            }
        })
        .with_config(move |config| {
            config
                .features
                .enable(Feature::CodeMode)
                .expect("code mode should be enabled");
            if let Some(listed) = listed {
                config.code_mode.forward_dynamic_tool_images = listed;
            }
            if let Some(yield_ms) = timing.yield_ms {
                config.code_mode.default_exec_yield_time_ms = yield_ms;
            }
        });
    let base_test = builder.build_with_auto_env(&server).await?;
    let new_thread = base_test
        .thread_manager
        .start_thread(StartThreadOptions {
            dynamic_tools: dynamic_tools(case),
            ..StartThreadOptions::new(base_test.config.clone())
        })
        .await?;
    let mut test = base_test;
    test.codex = new_thread.thread;
    test.session_configured = new_thread.session_configured;

    let turn_id = start_turn(&test).await?;
    let mut answered = vec![false; case.calls.len()];
    let mut image_answers = Vec::new();
    let mut unanswered = Vec::new();
    loop {
        let event = wait_for_event_with_timeout(
            &test.codex,
            |event| match event {
                EventMsg::DynamicToolCallRequest(_) | EventMsg::TurnAborted(_) => true,
                EventMsg::TurnComplete(event) => event.turn_id == turn_id,
                _ => false,
            },
            Duration::from_secs(60),
        )
        .await;
        let next = match event {
            EventMsg::DynamicToolCallRequest(request) => Next::Call(request),
            EventMsg::TurnComplete(_) => Next::Done,
            other => anyhow::bail!("{}: turn ended with {other:?}", case.name),
        };
        let Next::Call(request) = next else {
            break;
        };
        let recorded = case.calls.iter().enumerate().position(|(index, call)| {
            !answered[index]
                && call.tool == request.tool
                && call.namespace == request.namespace
                && call.arguments == request.arguments
        });
        let response = match recorded {
            Some(index) => {
                answered[index] = true;
                let call = &case.calls[index];
                let call_images = call
                    .content
                    .iter()
                    .filter_map(|content| content.image)
                    .collect::<Vec<_>>();
                if call_images.is_empty() {
                    tokio::time::sleep(timing.slow_answer).await;
                }
                if !call_images.is_empty() {
                    image_answers.push((Instant::now(), call_images));
                }
                DynamicToolResponse {
                    content_items: call
                        .content
                        .iter()
                        .map(|content| match (content.image, &content.text) {
                            (Some(image), _) => DynamicToolCallOutputContentItem::InputImage {
                                image_url: images[image].clone().into(),
                            },
                            (None, text) => DynamicToolCallOutputContentItem::InputText {
                                text: text.clone().unwrap_or_default(),
                            },
                        })
                        .collect(),
                    success: call.success,
                }
            }
            None => {
                unanswered.push(format!("{} {}", request.tool, request.arguments));
                DynamicToolResponse {
                    content_items: vec![DynamicToolCallOutputContentItem::InputText {
                        text: "no recorded answer".to_string(),
                    }],
                    success: false,
                }
            }
        };
        test.codex
            .submit(Op::DynamicToolResponse {
                id: request.call_id,
                response,
            })
            .await?;
    }

    // Output k (the exec's, then each wait's) first appears in request k + 1.
    let requests = requests.lock().expect("requests lock").clone();
    let outputs = requests
        .iter()
        .skip(1)
        .map(|(requested_at, body)| {
            let (_, items) = last_output(body).expect("each later request carries an output");
            Output {
                items,
                requested_at: *requested_at,
            }
        })
        .collect();
    Ok(Replay {
        outputs,
        image_answers,
        unanswered,
    })
}

/// Each of the case's images, how many times it reached the model across the outputs.
fn image_counts(case: &Case, replay: &Replay, images: &[String]) -> Vec<usize> {
    let mut counts = vec![0; case.image_count];
    for output in &replay.outputs {
        for image in output.images(images) {
            let image = image.unwrap_or_else(|| panic!("{}: an unknown image", case.name));
            counts[image] += 1;
        }
    }
    counts
}

fn all_images(replay: &Replay, images: &[String]) -> Vec<i64> {
    replay
        .outputs
        .iter()
        .flat_map(|output| output.images(images))
        .map(|image| image.map_or(-1, |image| image as i64))
        .collect()
}

async fn replay_group(group: &str, check: fn(Case, Vec<String>) -> CheckFuture) -> usize {
    let fixture = fixture();
    let cases = fixture
        .cases
        .into_iter()
        .filter(|case| case.group == group)
        .collect::<Vec<_>>();
    let count = cases.len();
    assert!(count > 0, "no {group} cases");
    let images = fixture.images;
    let failures = futures::stream::iter(cases)
        .map(|case| check(case, images.clone()))
        .buffer_unordered(PARALLEL_CELLS)
        .filter_map(|result| async move { result.err().map(|error| format!("{error:#}")) })
        .collect::<Vec<_>>()
        .await;
    assert_eq!(failures, Vec::<String>::new(), "{group}");
    count
}

type CheckFuture = std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>;

/// Whether a cell hands `image` to an array method as its callback, so it gets an index as its detail.
fn passes_image_as_callback(source: &str) -> bool {
    let compact: String = source.chars().filter(|c| !c.is_whitespace()).collect();
    compact.contains("forEach(image)") || compact.contains(".map(image)")
}

/// Lost pictures arrive exactly once; nothing else changes.
fn check_lost(case: Case, images: Vec<String>) -> CheckFuture {
    Box::pin(async move {
        let name = &case.name;
        let upstream = replay(&case, &images, None, IMMEDIATE).await?;
        let listed = replay(&case, &images, Some(case.listed.clone()), IMMEDIATE).await?;
        let unlisted = replay(
            &case,
            &images,
            Some(vec!["a_tool_this_cell_never_calls".to_string()]),
            IMMEDIATE,
        )
        .await?;
        for run in [&upstream, &listed, &unlisted] {
            anyhow::ensure!(run.unanswered.is_empty(), "{name}: {:?}", run.unanswered);
        }
        // The replay reproduces the recording: the same pictures reach the model upstream. A cell that passes
        // image() as a callback (forEach(image), map(image)) gave it an index as its detail and threw; the
        // runtime's image() patch now ignores that argument, so even without a list each picture arrives once.
        let recorded = case
            .recorded_responses
            .iter()
            .flat_map(|response| response.images.clone())
            .collect::<Vec<_>>();
        if passes_image_as_callback(&case.source) {
            anyhow::ensure!(
                image_counts(&case, &upstream, &images) == vec![1; case.image_count],
                "{name}: image() as a callback, counts {:?}",
                image_counts(&case, &upstream, &images)
            );
        } else {
            anyhow::ensure!(
                all_images(&upstream, &images) == recorded,
                "{name}: upstream replay {:?} != recorded {recorded:?}",
                all_images(&upstream, &images)
            );
        }
        anyhow::ensure!(
            image_counts(&case, &listed, &images) == vec![1; case.image_count],
            "{name}: listed counts {:?}",
            image_counts(&case, &listed, &images)
        );
        anyhow::ensure!(listed.outputs.len() == upstream.outputs.len(), "{name}");
        let case_images = images[..case.image_count].to_vec();
        for (listed_output, upstream_output) in listed.outputs.iter().zip(&upstream.outputs) {
            // Text, the script's error included, is the same but for the placeholder.
            anyhow::ensure!(
                listed_output.normalized(true, &[])
                    == upstream_output.normalized(true, &case_images),
                "{name}: text differs\nlisted   {:?}\nupstream {:?}",
                listed_output.normalized(true, &[]),
                upstream_output.normalized(true, &case_images)
            );
        }
        // A list that does not name the tool changes nothing.
        for (unlisted_output, upstream_output) in unlisted.outputs.iter().zip(&upstream.outputs) {
            anyhow::ensure!(
                unlisted_output.normalized(false, &[]) == upstream_output.normalized(false, &[]),
                "{name}: an unlisted tool changed the output"
            );
        }
        anyhow::ensure!(unlisted.outputs.len() == upstream.outputs.len(), "{name}");
        Ok(())
    })
}

/// A cell that already forwards gets the same output, with no duplicate.
fn check_forwards(case: Case, images: Vec<String>) -> CheckFuture {
    Box::pin(async move {
        let name = &case.name;
        let upstream = replay(&case, &images, None, IMMEDIATE).await?;
        let listed = replay(&case, &images, Some(case.listed.clone()), IMMEDIATE).await?;
        for run in [&upstream, &listed] {
            anyhow::ensure!(run.unanswered.is_empty(), "{name}: {:?}", run.unanswered);
        }
        let recorded = case
            .recorded_responses
            .iter()
            .flat_map(|response| response.images.clone())
            .collect::<Vec<_>>();
        anyhow::ensure!(
            all_images(&listed, &images) == recorded,
            "{name}: listed {:?} != recorded {recorded:?}",
            all_images(&listed, &images)
        );
        anyhow::ensure!(
            image_counts(&case, &listed, &images) == vec![1; case.image_count],
            "{name}: listed counts {:?}",
            image_counts(&case, &listed, &images)
        );
        let listed_items = listed
            .outputs
            .iter()
            .map(|output| output.normalized(false, &[]))
            .collect::<Vec<_>>();
        let upstream_items = upstream
            .outputs
            .iter()
            .map(|output| output.normalized(false, &[]))
            .collect::<Vec<_>>();
        anyhow::ensure!(
            listed_items == upstream_items,
            "{name}: output differs\nlisted   {listed_items:?}\nupstream {upstream_items:?}"
        );
        Ok(())
    })
}

/// Slow answers and short yields: each picture arrives once, on the first response after it.
fn check_wait(case: Case, images: Vec<String>) -> CheckFuture {
    Box::pin(async move {
        let name = &case.name;
        let timing = Timing {
            yield_ms: Some(500),
            slow_answer: Duration::from_millis(1500),
        };
        for listed in [None, Some(case.listed.clone())] {
            let arm = if listed.is_some() {
                "listed"
            } else {
                "upstream"
            };
            let run = replay(&case, &images, listed, timing).await?;
            anyhow::ensure!(run.unanswered.is_empty(), "{name}: {:?}", run.unanswered);
            anyhow::ensure!(
                run.outputs.len() > 1,
                "{name} {arm}: the cell never yielded"
            );
            anyhow::ensure!(
                image_counts(&case, &run, &images) == vec![1; case.image_count],
                "{name} {arm}: counts {:?}",
                image_counts(&case, &run, &images)
            );
            for (answered_at, call_images) in &run.image_answers {
                // The first output the model asked for after the answer; one later only when the
                // answer landed as that output was being built.
                let first = run
                    .outputs
                    .iter()
                    .position(|output| output.requested_at > *answered_at)
                    .unwrap_or(run.outputs.len());
                for image in call_images {
                    let carried = run
                        .outputs
                        .iter()
                        .position(|output| output.images(&images).contains(&Some(*image)))
                        .expect("counted above");
                    let close_call = run.outputs.get(first).is_some_and(|output| {
                        output.requested_at.duration_since(*answered_at)
                            < Duration::from_millis(100)
                    });
                    anyhow::ensure!(
                        carried == first || (carried == first + 1 && close_call),
                        "{name} {arm}: image {image} on output {carried}, first after it {first}"
                    );
                }
            }
        }
        Ok(())
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replayed_cells_that_lost_pictures_now_deliver_each_once() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let count = replay_group("lost", check_lost).await;
    eprintln!("lost: {count} cells replayed");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replayed_cells_that_forward_are_unchanged() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let count = replay_group("forwards", check_forwards).await;
    eprintln!("forwards: {count} cells replayed");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replayed_wait_cells_deliver_each_picture_once_on_its_first_response() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let count = replay_group("wait", check_wait).await;
    eprintln!("wait: {count} cells replayed");
    Ok(())
}

/// A tool answers at once with two pictures; the script sleeps past its yield and only then
/// forwards them. Listed, the yield carries them and the later forward is dropped; upstream, the
/// final response carries them. Either way, once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_forward_after_a_yield_is_not_sent_twice() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let fixture = fixture();
    let case = Case {
        name: "forward after a yield".to_string(),
        group: "synthetic".to_string(),
        source: concat!(
            "const r = await tools.render_view({});\n",
            "await new Promise((resolve) => setTimeout(resolve, 2000));\n",
            "for (const line of r.split(\"\\n\")) if (line.startsWith(\"data:\")) image(line);\n",
            "text(\"done\");\n",
        )
        .to_string(),
        tools: vec![ToolRef {
            namespace: None,
            tool: "render_view".to_string(),
        }],
        listed: vec!["render_view".to_string()],
        calls: vec![Call {
            namespace: None,
            tool: "render_view".to_string(),
            arguments: serde_json::json!({}),
            success: true,
            content: vec![
                Content {
                    text: Some("{\"success\":true}".to_string()),
                    image: None,
                },
                Content {
                    text: None,
                    image: Some(0),
                },
                Content {
                    text: None,
                    image: Some(1),
                },
            ],
        }],
        image_count: 2,
        recorded_responses: Vec::new(),
    };
    let timing = Timing {
        yield_ms: Some(500),
        slow_answer: Duration::ZERO,
    };
    let per_output = |replay: &Replay| {
        replay
            .outputs
            .iter()
            .map(|output| output.images(&fixture.images))
            .collect::<Vec<_>>()
    };
    let upstream = replay(&case, &fixture.images, None, timing).await?;
    let listed = replay(&case, &fixture.images, Some(case.listed.clone()), timing).await?;
    let (first, last) = (vec![Some(0), Some(1)], Vec::new());
    let upstream_images = per_output(&upstream);
    let listed_images = per_output(&listed);
    assert_eq!(
        (
            upstream_images.first().cloned(),
            upstream_images.last().cloned()
        ),
        (Some(last.clone()), Some(first.clone())),
        "upstream"
    );
    assert_eq!(
        (
            listed_images.first().cloned(),
            listed_images.last().cloned()
        ),
        (Some(first), Some(last)),
        "listed"
    );
    // The final response's text is unchanged.
    assert_eq!(
        listed
            .outputs
            .last()
            .map(|output| output.normalized(true, &[])),
        upstream
            .outputs
            .last()
            .map(|output| output.normalized(true, &[]))
    );
    Ok(())
}

/// A model without image input: listing the tool changes nothing, not even the script's text (no
/// placeholder claims a picture was delivered).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_model_without_image_input_is_unchanged() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let fixture = fixture();
    let case = Case {
        name: "text-only model".to_string(),
        group: "synthetic".to_string(),
        source: "const r = await tools.render_view({});\ntext(r);\n".to_string(),
        tools: vec![ToolRef {
            namespace: None,
            tool: "render_view".to_string(),
        }],
        listed: vec!["render_view".to_string()],
        calls: vec![Call {
            namespace: None,
            tool: "render_view".to_string(),
            arguments: serde_json::json!({}),
            success: true,
            content: vec![
                Content {
                    text: Some("{\"success\":true}".to_string()),
                    image: None,
                },
                Content {
                    text: None,
                    image: Some(0),
                },
            ],
        }],
        image_count: 1,
        recorded_responses: Vec::new(),
    };
    let timing = Timing {
        yield_ms: None,
        slow_answer: Duration::ZERO,
    };
    let outputs = |replay: Replay| {
        replay
            .outputs
            .iter()
            .map(|output| output.normalized(false, &[]))
            .collect::<Vec<_>>()
    };
    let upstream = replay_on(&case, &fixture.images, None, timing, ModelInput::TextOnly).await?;
    let listed = replay_on(
        &case,
        &fixture.images,
        Some(case.listed.clone()),
        timing,
        ModelInput::TextOnly,
    )
    .await?;
    let listed = outputs(listed);
    assert!(
        !serde_json::to_string(&listed)?.contains("[image delivered]"),
        "{listed:?}"
    );
    assert_eq!(listed, outputs(upstream));
    Ok(())
}
