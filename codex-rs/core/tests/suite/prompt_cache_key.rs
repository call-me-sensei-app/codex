use std::time::Duration;

use anyhow::Result;
use anyhow::anyhow;
use codex_core::PromptCacheKey;
use codex_core::StartThreadOptions;
use codex_features::Feature;
use codex_login::CodexAuth;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::TurnEnvironmentSelection;
use codex_protocol::user_input::UserInput;
use core_test_support::responses::ResponsesRequest;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_function_call_with_namespace;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::mount_sse_once_match;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::TurnInputRequest as ExternalTurnInputRequest;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;

const ROOT_PROMPT: &str = "delegate the cache audit";
const CHILD_TASK: &str = "inspect the repository";
const SPAWN_CALL_ID: &str = "spawn-worker";
const COLLABORATION_NAMESPACE: &str = "collaboration";

async fn start_with_prompt_cache_key(test: &mut TestCodex, policy: PromptCacheKey) -> Result<()> {
    let thread = test
        .thread_manager
        .start_thread(StartThreadOptions {
            prompt_cache_key: policy,
            ..test.start_thread_options().await
        })
        .await?;
    test.codex = thread.thread;
    test.session_configured = thread.session_configured;
    Ok(())
}

fn expected_prompt_cache_key(policy: &PromptCacheKey, session_id: &str) -> Option<Value> {
    match policy {
        PromptCacheKey::SessionDerived => Some(json!(session_id)),
        PromptCacheKey::Custom(key) => Some(json!(key)),
        PromptCacheKey::Omit => None,
    }
}

#[test_case::test_case(PromptCacheKey::SessionDerived; "session_derived")]
#[test_case::test_case(PromptCacheKey::Custom("shared-prefix".to_string()); "custom")]
#[test_case::test_case(PromptCacheKey::Omit; "omitted")]
#[tokio::test]
async fn prompt_cache_key_policy_applies_across_turns(policy: PromptCacheKey) -> Result<()> {
    let server = start_mock_server().await;
    let mut test = test_codex()
        .with_auth(CodexAuth::from_api_key("dummy"))
        .build_with_auto_env(&server)
        .await?;
    start_with_prompt_cache_key(&mut test, policy.clone()).await?;
    let session_id = test.session_configured.session_id.to_string();
    let expected_key = expected_prompt_cache_key(&policy, &session_id);
    // Angelo fork: a custom key is also the session-id header, which ChatGPT routes by.
    let expected_session_header = match &policy {
        PromptCacheKey::Custom(key) => key.clone(),
        PromptCacheKey::SessionDerived | PromptCacheKey::Omit => session_id.clone(),
    };

    for turn in ["first", "second"] {
        let response = mount_sse_once(&server, sse(vec![ev_completed(turn)])).await;
        test.submit_text_turn(turn).await?;
        let request = response.single_request();
        let body = request.body_json();
        assert_eq!(
            (
                body.get("prompt_cache_key"),
                request.header("session-id"),
                request.header("thread-id"),
            ),
            (
                expected_key.as_ref(),
                Some(expected_session_header.clone()),
                Some(test.session_configured.thread_id.to_string()),
            ),
        );
    }
    Ok(())
}

fn body_contains(request: &wiremock::Request, text: &str) -> bool {
    serde_json::from_slice::<Value>(&request.body).is_ok_and(|body| body.to_string().contains(text))
}

fn request_has_input_type(request: &wiremock::Request, input_type: &str) -> bool {
    serde_json::from_slice::<Value>(&request.body)
        .ok()
        .and_then(|body| body.get("input").and_then(Value::as_array).cloned())
        .is_some_and(|items| {
            items
                .iter()
                .any(|item| item.get("type").and_then(Value::as_str) == Some(input_type))
        })
}

#[test_case::test_case(PromptCacheKey::SessionDerived; "session_derived")]
#[test_case::test_case(PromptCacheKey::Omit; "omitted")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_key_subagent_inherits_prompt_cache_key_policy(policy: PromptCacheKey) -> Result<()> {
    let server = start_mock_server().await;
    let spawn_args = serde_json::to_string(&json!({
        "message": CHILD_TASK,
        "task_name": "worker",
    }))?;
    let root_request = mount_sse_once_match(
        &server,
        |request: &wiremock::Request| {
            body_contains(request, ROOT_PROMPT)
                && !request_has_input_type(request, "agent_message")
                && !body_contains(request, SPAWN_CALL_ID)
        },
        sse(vec![
            ev_response_created("root-response-1"),
            ev_function_call_with_namespace(
                SPAWN_CALL_ID,
                COLLABORATION_NAMESPACE,
                "spawn_agent",
                &spawn_args,
            ),
            ev_completed("root-response-1"),
        ]),
    )
    .await;
    let child_request = mount_sse_once_match(
        &server,
        |request: &wiremock::Request| {
            body_contains(request, CHILD_TASK) && !body_contains(request, SPAWN_CALL_ID)
        },
        sse(vec![
            ev_response_created("child-response"),
            ev_assistant_message("child-message", "inspection complete"),
            ev_completed("child-response"),
        ]),
    )
    .await;
    mount_sse_once_match(
        &server,
        |request: &wiremock::Request| body_contains(request, SPAWN_CALL_ID),
        sse(vec![
            ev_response_created("root-response-2"),
            ev_assistant_message("root-message", "worker finished"),
            ev_completed("root-response-2"),
        ]),
    )
    .await;

    let mut builder = test_codex()
        .with_auth(CodexAuth::from_api_key("dummy"))
        .with_config(|config| {
            config
                .features
                .enable(Feature::Collab)
                .expect("test config should allow feature update");
            config
                .features
                .enable(Feature::MultiAgentV2)
                .expect("test config should allow feature update");
        });
    let mut test = builder.build(&server).await?;
    start_with_prompt_cache_key(&mut test, policy.clone()).await?;
    let expected_session_id = test.session_configured.session_id.to_string();
    let expected_cache_key = expected_prompt_cache_key(&policy, &expected_session_id);
    test.submit_turn(ROOT_PROMPT).await?;

    let root_request = root_request
        .requests()
        .into_iter()
        .next()
        .expect("root request");
    let root_thread_id = root_request.header("thread-id").expect("root thread ID");
    let child_request = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(request) = child_request.requests().into_iter().find(|request| {
                request
                    .header("thread-id")
                    .is_some_and(|thread_id| thread_id != root_thread_id)
            }) {
                break request;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("timed out waiting for the child request"))?;
    let child_thread_id = child_request.header("thread-id").expect("child thread ID");

    assert_eq!(
        (
            root_request.body_json().get("prompt_cache_key").cloned(),
            child_request.body_json().get("prompt_cache_key").cloned(),
        ),
        (expected_cache_key.clone(), expected_cache_key),
    );
    assert_eq!(
        json!({
            "differentThreadIds": root_thread_id != child_thread_id,
            "root": {
                "sessionId": root_request.header("session-id"),
                "threadId": &root_thread_id,
                "clientRequestId": root_request.header("x-client-request-id"),
            },
            "child": {
                "sessionId": child_request.header("session-id"),
                "threadId": &child_thread_id,
                "clientRequestId": child_request.header("x-client-request-id"),
            },
        }),
        json!({
            "differentThreadIds": true,
            "root": {
                "sessionId": &expected_session_id,
                "threadId": &root_thread_id,
                "clientRequestId": &root_thread_id,
            },
            "child": {
                "sessionId": &expected_session_id,
                "threadId": &child_thread_id,
                "clientRequestId": &child_thread_id,
            },
        })
    );

    Ok(())
}

#[tokio::test]
async fn ephemeral_fork_shares_cache_routing_but_keeps_session_identity() -> Result<()> {
    use codex_core::ForkSnapshot;
    use core_test_support::responses::mount_sse_sequence;

    let server = start_mock_server().await;
    let requests = mount_sse_sequence(
        &server,
        vec![
            sse(vec![ev_completed("parent")]),
            sse(vec![ev_completed("fork")]),
        ],
    )
    .await;
    let mut test = test_codex().build_with_auto_env(&server).await?;
    test.submit_text_turn("parent").await?;
    test.codex.flush_rollout().await?;
    let parent_session = test.session_configured.session_id.to_string();
    let mut config = test.config.clone();
    config.ephemeral = true;
    let fork = test
        .thread_manager
        .fork_legacy_thread(
            ForkSnapshot::TruncateBeforeNthUserMessage(usize::MAX),
            StartThreadOptions {
                environments: Some(
                    test.codex
                        .environment_selections()
                        .await
                        .into_iter()
                        .map(TurnEnvironmentSelection::into_request)
                        .collect(),
                ),
                ..StartThreadOptions::new(config)
            },
            test.codex.rollout_path().expect("parent rollout"),
        )
        .await?;
    let fork_session = fork.session_configured.session_id.to_string();
    assert_ne!(fork_session, parent_session);
    test.codex = fork.thread;
    test.submit_text_turn("side").await?;
    let requests = requests.requests();
    let body = requests[1].body_json();
    let metadata: Value = serde_json::from_str(
        body["client_metadata"]["x-codex-turn-metadata"]
            .as_str()
            .expect("turn metadata"),
    )?;
    assert_eq!(
        json!({
            "cache": body["prompt_cache_key"],
            "route": requests[1].header("session-id"),
            "session": metadata["session_id"],
            "thread": requests[1].header("thread-id"),
            "tools": body["tools"],
        }),
        json!({
            "cache": parent_session, "route": parent_session,
            "session": fork_session, "thread": fork.thread_id.to_string(),
            "tools": requests[0].body_json()["tools"],
        }),
    );
    Ok(())
}

/// Angelo fork: a root thread's custom key is recorded with the thread for a cold resume, and an
/// ephemeral fork without a key of its own routes by it while a durable fork routes by itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn custom_key_is_recorded_and_routes_ephemeral_forks() -> Result<()> {
    const KEY: &str = "angelo:startup-prefix";
    let server = start_mock_server().await;
    let mut mocks = Vec::new();
    for index in 0..3 {
        let response_id = format!("resp-{index}");
        mocks.push(
            mount_sse_once(
                &server,
                sse(vec![
                    ev_response_created(&response_id),
                    ev_completed(&response_id),
                ]),
            )
            .await,
        );
    }
    let hello = || {
        ExternalTurnInputRequest::user_input(vec![UserInput::Text {
            text: "hello".into(),
            text_elements: Vec::new(),
        }])
    };

    let mut parent = test_codex().build(&server).await?;
    // Legacy history: the forks below snapshot the parent's rollout file.
    let thread = parent
        .thread_manager
        .start_thread(StartThreadOptions {
            prompt_cache_key: PromptCacheKey::Custom(KEY.to_string()),
            history_mode: Some(ThreadHistoryMode::Legacy),
            ..parent.start_thread_options().await
        })
        .await?;
    parent.codex = thread.thread;
    parent.session_configured = thread.session_configured;
    parent.codex.start_or_steer_turn(hello()).await?;
    wait_for_event(&parent.codex, |ev| matches!(ev, EventMsg::TurnComplete(_))).await;
    parent.codex.ensure_rollout_materialized().await;
    parent.codex.flush_rollout().await?;
    let rollout_path = parent
        .session_configured
        .rollout_path
        .clone()
        .expect("rollout path");
    let session_meta = codex_rollout::read_session_meta_line(&rollout_path).await?;
    assert_eq!(session_meta.meta.cache_affinity_key.as_deref(), Some(KEY));

    let mut forks = Vec::new();
    for ephemeral in [true, false] {
        let mut fork_config = parent.config.clone();
        fork_config.ephemeral = ephemeral;
        let fork = parent
            .thread_manager
            .fork_legacy_thread(
                usize::MAX,
                StartThreadOptions::new(fork_config),
                rollout_path.clone(),
            )
            .await?;
        fork.thread.start_or_steer_turn(hello()).await?;
        wait_for_event(&fork.thread, |ev| matches!(ev, EventMsg::TurnComplete(_))).await;
        forks.push(fork.session_configured.thread_id.to_string());
    }

    let routing = |request: &ResponsesRequest| {
        let body = request.body_json();
        (
            body["prompt_cache_key"].as_str().map(str::to_string),
            request.header("session-id"),
            request.header("thread-id"),
            body["client_metadata"]["thread_id"]
                .as_str()
                .map(str::to_string),
        )
    };
    let expected = |key: &str, thread_id: &str| {
        (
            Some(key.to_string()),
            Some(key.to_string()),
            Some(thread_id.to_string()),
            Some(thread_id.to_string()),
        )
    };
    let parent_id = parent.session_configured.thread_id.to_string();
    assert_eq!(
        mocks
            .iter()
            .map(|mock| routing(&mock.single_request()))
            .collect::<Vec<_>>(),
        vec![
            expected(KEY, &parent_id),
            expected(KEY, &forks[0]),
            expected(&forks[1], &forks[1]),
        ]
    );
    Ok(())
}
