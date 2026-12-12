//! `cacheAffinityKey` (Angelo fork): a client-supplied key replaces the thread ID as the
//! Responses `prompt_cache_key` and `session-id` header, and persists with durable threads.

use anyhow::Result;
use app_test_support::DEFAULT_CLIENT_NAME;
use app_test_support::MockResponsesConfig;
use app_test_support::TestAppServer;
use app_test_support::write_models_cache;
use codex_app_server_protocol::ClientInfo;
use codex_app_server_protocol::InitializeCapabilities;
use codex_app_server_protocol::JSONRPCError;
use codex_app_server_protocol::JSONRPCMessage;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ThreadForkParams;
use codex_app_server_protocol::ThreadForkResponse;
use codex_app_server_protocol::ThreadHistoryMode;
use codex_app_server_protocol::ThreadResumeParams;
use codex_app_server_protocol::ThreadResumeResponse;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::UserInput;
use codex_rollout::read_session_meta_line;
use core_test_support::responses;
use pretty_assertions::assert_eq;
use std::path::Path;
use std::time::Duration;
use tempfile::TempDir;
use test_case::test_case;
use tokio::time::timeout;
use wiremock::MockServer;

const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(60);
const KEY: &str = "angelo:startup-prefix:v1";

async fn mount_turns(server: &MockServer, turns: usize) -> responses::ResponseMock {
    responses::mount_sse_sequence(
        server,
        (0..turns)
            .map(|index| {
                responses::sse(vec![
                    responses::ev_response_created(&format!("resp-{index}")),
                    responses::ev_assistant_message(&format!("msg-{index}"), "Done"),
                    responses::ev_completed(&format!("resp-{index}")),
                ])
            })
            .collect(),
    )
    .await
}

async fn app_server(codex_home: &Path) -> Result<TestAppServer> {
    TestAppServer::builder()
        .with_codex_home(codex_home)
        .build_initialized()
        .await
}

async fn run_turn(mcp: &mut TestAppServer, thread_id: &str) -> Result<()> {
    mcp.start_turn_and_wait_for_completion(TurnStartParams {
        thread_id: thread_id.to_string(),
        input: vec![UserInput::Text {
            text: "Hello".to_string(),
            text_elements: Vec::new(),
        }],
        ..Default::default()
    })
    .await?;
    Ok(())
}

async fn fork(mcp: &mut TestAppServer, params: ThreadForkParams) -> Result<String> {
    let fork_id = mcp.send_thread_fork_request(params).await?;
    let response: ThreadForkResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(fork_id)).await??;
    Ok(response.thread.id)
}

/// The routing a model request carried: `prompt_cache_key`, the `session-id` header, and the
/// thread identity in the `thread-id` header and `client_metadata`.
fn routing(request: &responses::ResponsesRequest) -> (String, String, String, String) {
    let body = request.body_json();
    (
        body["prompt_cache_key"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        request.header("session-id").unwrap_or_default(),
        request.header("thread-id").unwrap_or_default(),
        body["client_metadata"]["thread_id"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
    )
}

fn expected(cache_key: &str, thread_id: &str) -> (String, String, String, String) {
    (
        cache_key.to_string(),
        cache_key.to_string(),
        thread_id.to_string(),
        thread_id.to_string(),
    )
}

#[test_case(ThreadHistoryMode::Legacy; "legacy")]
#[test_case(ThreadHistoryMode::Paginated; "paginated")]
#[tokio::test]
async fn thread_start_routes_requests_by_cache_affinity_key(
    history_mode: ThreadHistoryMode,
) -> Result<()> {
    let server = responses::start_mock_server().await;
    let mock = mount_turns(&server, 2).await;
    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri()).write(codex_home.path())?;
    write_models_cache(codex_home.path()).await?;
    let mut mcp = app_server(codex_home.path()).await?;

    let keyed = mcp
        .start_thread(ThreadStartParams {
            history_mode: Some(history_mode),
            cache_affinity_key: Some(KEY.to_string()),
            ..Default::default()
        })
        .await?;
    let plain = mcp
        .start_thread(ThreadStartParams {
            history_mode: Some(history_mode),
            ..Default::default()
        })
        .await?;
    run_turn(&mut mcp, &keyed.thread.id).await?;
    run_turn(&mut mcp, &plain.thread.id).await?;

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(routing(&requests[0]), expected(KEY, &keyed.thread.id));
    // Without a key the thread routes by its own ID, as before.
    assert_eq!(
        routing(&requests[1]),
        expected(&plain.thread.id, &plain.thread.id)
    );
    Ok(())
}

#[test_case(ThreadHistoryMode::Legacy; "legacy")]
#[test_case(ThreadHistoryMode::Paginated; "paginated")]
#[tokio::test]
async fn thread_resume_after_restart_keeps_or_replaces_cache_affinity_key(
    history_mode: ThreadHistoryMode,
) -> Result<()> {
    let server = responses::start_mock_server().await;
    let mock = mount_turns(&server, 3).await;
    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri()).write(codex_home.path())?;
    write_models_cache(codex_home.path()).await?;

    let thread = {
        let mut mcp = app_server(codex_home.path()).await?;
        let started = mcp
            .start_thread(ThreadStartParams {
                history_mode: Some(history_mode),
                cache_affinity_key: Some(KEY.to_string()),
                ..Default::default()
            })
            .await?;
        run_turn(&mut mcp, &started.thread.id).await?;
        timeout(DEFAULT_READ_TIMEOUT, mcp.shutdown_gracefully()).await??;
        started.thread
    };
    let rollout_path = thread.path.clone().expect("durable thread has a rollout");
    let session_meta = read_session_meta_line(rollout_path.as_path()).await?;
    assert_eq!(
        (
            session_meta.meta.id.to_string(),
            session_meta.meta.cache_affinity_key.as_deref()
        ),
        (thread.id.clone(), Some(KEY)),
    );

    // A restarted app-server resumes the stored key without being told it again.
    for replacement in [None, Some("angelo:startup-prefix:v2")] {
        let mut mcp = app_server(codex_home.path()).await?;
        let resume_id = mcp
            .send_thread_resume_request(ThreadResumeParams {
                thread_id: thread.id.clone(),
                exclude_turns: true,
                cache_affinity_key: replacement.map(str::to_string),
                ..Default::default()
            })
            .await?;
        let _: ThreadResumeResponse =
            timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(resume_id)).await??;
        run_turn(&mut mcp, &thread.id).await?;
        timeout(DEFAULT_READ_TIMEOUT, mcp.shutdown_gracefully()).await??;
    }

    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests.iter().map(routing).collect::<Vec<_>>(),
        vec![
            expected(KEY, &thread.id),
            expected(KEY, &thread.id),
            expected("angelo:startup-prefix:v2", &thread.id),
        ]
    );
    // The thread keeps the key it was created with; a resume replacement is not persisted.
    let session_meta = read_session_meta_line(rollout_path.as_path()).await?;
    assert_eq!(session_meta.meta.cache_affinity_key.as_deref(), Some(KEY));
    Ok(())
}

#[test_case(ThreadHistoryMode::Legacy; "legacy")]
#[test_case(ThreadHistoryMode::Paginated; "paginated")]
#[tokio::test]
async fn thread_fork_routes_by_explicit_or_parent_cache_affinity_key(
    history_mode: ThreadHistoryMode,
) -> Result<()> {
    let server = responses::start_mock_server().await;
    let mock = mount_turns(&server, 4).await;
    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri()).write(codex_home.path())?;
    write_models_cache(codex_home.path()).await?;
    let mut mcp = app_server(codex_home.path()).await?;

    let parent = mcp
        .start_thread(ThreadStartParams {
            cache_affinity_key: Some(KEY.to_string()),
            history_mode: Some(history_mode),
            ..Default::default()
        })
        .await?;
    run_turn(&mut mcp, &parent.thread.id).await?;

    // An ephemeral prediction fork routes by its parent's key.
    let prediction = fork(
        &mut mcp,
        ThreadForkParams {
            thread_id: parent.thread.id.clone(),
            experimental_prediction_mode: true,
            ephemeral: true,
            exclude_turns: true,
            ..Default::default()
        },
    )
    .await?;
    // A durable fork routes by an explicit key, or else by its own ID.
    let keyed = fork(
        &mut mcp,
        ThreadForkParams {
            thread_id: parent.thread.id.clone(),
            exclude_turns: true,
            cache_affinity_key: Some("angelo:fork".to_string()),
            ..Default::default()
        },
    )
    .await?;
    let plain = fork(
        &mut mcp,
        ThreadForkParams {
            thread_id: parent.thread.id.clone(),
            exclude_turns: true,
            ..Default::default()
        },
    )
    .await?;
    for thread_id in [&prediction, &keyed, &plain] {
        run_turn(&mut mcp, thread_id).await?;
    }

    let requests = mock.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(
        requests.iter().map(routing).collect::<Vec<_>>(),
        vec![
            expected(KEY, &parent.thread.id),
            expected(KEY, &prediction),
            expected("angelo:fork", &keyed),
            expected(&plain, &plain),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn prediction_fork_routes_by_a_key_given_on_resume() -> Result<()> {
    const REPLACEMENT: &str = "angelo:startup-prefix:v2";
    let server = responses::start_mock_server().await;
    let mock = mount_turns(&server, 3).await;
    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri()).write(codex_home.path())?;
    write_models_cache(codex_home.path()).await?;

    let thread_id = {
        let mut mcp = app_server(codex_home.path()).await?;
        let started = mcp
            .start_thread(ThreadStartParams {
                cache_affinity_key: Some(KEY.to_string()),
                ..Default::default()
            })
            .await?;
        run_turn(&mut mcp, &started.thread.id).await?;
        timeout(DEFAULT_READ_TIMEOUT, mcp.shutdown_gracefully()).await??;
        started.thread.id
    };

    let mut mcp = app_server(codex_home.path()).await?;
    let resume_id = mcp
        .send_thread_resume_request(ThreadResumeParams {
            thread_id: thread_id.clone(),
            exclude_turns: true,
            cache_affinity_key: Some(REPLACEMENT.to_string()),
            ..Default::default()
        })
        .await?;
    let _: ThreadResumeResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(resume_id)).await??;
    run_turn(&mut mcp, &thread_id).await?;
    let prediction = fork(
        &mut mcp,
        ThreadForkParams {
            thread_id: thread_id.clone(),
            experimental_prediction_mode: true,
            ephemeral: true,
            exclude_turns: true,
            ..Default::default()
        },
    )
    .await?;
    run_turn(&mut mcp, &prediction).await?;

    assert_eq!(
        mock.requests().iter().map(routing).collect::<Vec<_>>(),
        vec![
            expected(KEY, &thread_id),
            expected(REPLACEMENT, &thread_id),
            expected(REPLACEMENT, &prediction),
        ]
    );
    Ok(())
}

#[test_case(""; "empty")]
#[test_case("with space"; "space")]
#[test_case("line\nbreak"; "control")]
#[test_case("ключ"; "non_ascii")]
#[tokio::test]
async fn invalid_cache_affinity_key_is_rejected(key: &str) -> Result<()> {
    let server = responses::start_mock_server().await;
    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri()).write(codex_home.path())?;
    write_models_cache(codex_home.path()).await?;
    let mut mcp = app_server(codex_home.path()).await?;

    let too_long = "k".repeat(65);
    for key in [key, too_long.as_str()] {
        let request_id = mcp
            .send_thread_start_request(ThreadStartParams {
                cache_affinity_key: Some(key.to_string()),
                ..Default::default()
            })
            .await?;
        let error: JSONRPCError = timeout(
            DEFAULT_READ_TIMEOUT,
            mcp.read_stream_until_error_message(RequestId::Integer(request_id)),
        )
        .await??;
        assert_eq!(
            (error.error.code, error.error.message.as_str()),
            (
                -32600,
                "cacheAffinityKey must be 1-64 visible ASCII characters"
            ),
        );
    }
    Ok(())
}

#[tokio::test]
async fn cache_affinity_key_requires_experimental_api_capability() -> Result<()> {
    let server = responses::start_mock_server().await;
    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri()).write(codex_home.path())?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build()
        .await?;
    let init = mcp
        .initialize_with_capabilities(
            ClientInfo {
                name: DEFAULT_CLIENT_NAME.to_string(),
                title: None,
                version: "0.1.0".to_string(),
            },
            Some(InitializeCapabilities {
                explicit_gateway_oauth: false,
                required_human_approval: false,
                experimental_api: false,
                request_attestation: false,
                opt_out_notification_methods: None,
                mcp_server_openai_form_elicitation: false,
                extensions: None,
            }),
        )
        .await?;
    let JSONRPCMessage::Response(_) = init else {
        anyhow::bail!("expected initialize response, got {init:?}");
    };

    let request_id = mcp
        .send_thread_start_request(ThreadStartParams {
            cache_affinity_key: Some(KEY.to_string()),
            ..Default::default()
        })
        .await?;
    let error = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_error_message(RequestId::Integer(request_id)),
    )
    .await??;
    assert_eq!(
        error.error.message,
        "thread/start.cacheAffinityKey requires experimentalApi capability"
    );
    Ok(())
}
