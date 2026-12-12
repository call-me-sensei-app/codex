use super::*;
use pretty_assertions::assert_eq;
use serde_json::json;

fn http(status: u16, body: Value) -> ApiError {
    ApiError::Transport(TransportError::Http {
        status: StatusCode::from_u16(status).expect("status"),
        url: Some(
            "https://generativelanguage.googleapis.com/v1beta/models/x:streamGenerateContent"
                .into(),
        ),
        headers: None,
        body: Some(body.to_string()),
        retry_after: None,
    })
}

fn google(code: u16, status: &str, message: &str, details: Value) -> Value {
    json!({"error": {"code": code, "status": status, "message": message, "details": details}})
}

#[test]
fn a_throttle_429_keeps_codexs_own_http_429_form_with_the_servers_delay() {
    let mapped = map_http_error(http(
        429,
        google(
            429,
            "RESOURCE_EXHAUSTED",
            "Resource has been exhausted",
            json!([
                {"@type": "type.googleapis.com/google.rpc.QuotaFailure",
                 "violations": [{"quotaId": "GenerateRequestsPerMinutePerProjectPerModel"}]},
                {"@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "7s"}
            ]),
        ),
    ));
    let ApiError::Transport(TransportError::Http {
        status,
        retry_after,
        body,
        ..
    }) = &mapped
    else {
        panic!("expected Codex's HTTP 429 form, got {mapped:?}");
    };
    assert_eq!(*status, StatusCode::TOO_MANY_REQUESTS);
    assert!(retry_after.is_some(), "RetryInfo becomes retry advice");
    assert!(
        body.as_deref()
            .is_some_and(|body| body.contains("Resource has been exhausted"))
    );
    // Codex reports it as it reports a Responses 429 it did not retry.
    assert!(matches!(
        crate::api_bridge::map_api_error(mapped).to_codex_protocol_error(),
        codex_protocol::protocol::CodexErrorInfo::ResponseTooManyFailedAttempts {
            http_status_code: Some(429)
        }
    ));
}

#[test]
fn spent_quota_is_a_usage_limit_and_overload_stays_overload() {
    let quota = map_http_error(http(
        429,
        google(
            429,
            "RESOURCE_EXHAUSTED",
            "quota",
            json!([{"@type": "type.googleapis.com/google.rpc.QuotaFailure",
                    "violations": [{"quotaId": "GenerateRequestsPerDayPerProjectPerModel"}]}]),
        ),
    ));
    assert!(matches!(
        crate::api_bridge::map_api_error(quota).to_codex_protocol_error(),
        codex_protocol::protocol::CodexErrorInfo::UsageLimitExceeded
    ));
    let overloaded = map_http_error(http(503, google(503, "UNAVAILABLE", "busy", json!([]))));
    assert!(matches!(
        crate::api_bridge::map_api_error(overloaded).to_codex_protocol_error(),
        codex_protocol::protocol::CodexErrorInfo::ServerOverloaded
    ));
}

#[test]
fn spent_daily_quota_is_reported_as_quota() {
    let mapped = map_http_error(http(
        429,
        google(
            429,
            "RESOURCE_EXHAUSTED",
            "quota",
            json!([{"@type": "type.googleapis.com/google.rpc.QuotaFailure",
                    "violations": [{"quotaId": "GenerateRequestsPerDayPerProjectPerModel"}]}]),
        ),
    ));
    assert!(matches!(mapped, ApiError::QuotaExceeded), "{mapped:?}");
}

#[test]
fn overload_missing_model_and_long_prompts() {
    assert!(matches!(
        map_http_error(http(
            503,
            google(503, "UNAVAILABLE", "The model is overloaded.", json!([]))
        )),
        ApiError::ServerOverloaded { retry_after: None }
    ));
    assert!(matches!(
        map_http_error(http(404, google(404, "NOT_FOUND", "models/gemini-9 is not found", json!([])))),
        ApiError::ModelNotFound { message, status: Some(StatusCode::NOT_FOUND), subreason: None } if message.contains("gemini-9")
    ));
    assert!(matches!(
        map_http_error(http(
            400,
            google(
                400,
                "INVALID_ARGUMENT",
                "The input token count (1200000) exceeds the maximum number of tokens allowed (1048576).",
                json!([])
            )
        )),
        ApiError::ContextWindowExceeded
    ));
}

#[test]
fn other_errors_keep_their_transport_form() {
    for (status, body) in [
        (
            400,
            google(400, "INVALID_ARGUMENT", "API key not valid.", json!([])),
        ),
        (401, json!({"error": {"message": "unauthenticated"}})),
        (500, json!("not json at all")),
    ] {
        let mapped = map_http_error(http(status, body));
        assert!(
            matches!(&mapped, ApiError::Transport(TransportError::Http { status: s, .. }) if s.as_u16() == status),
            "{mapped:?}"
        );
    }
    assert!(matches!(
        map_http_error(ApiError::Stream("x".into())),
        ApiError::Stream(_)
    ));
}

#[test]
fn array_wrapped_bodies_are_read() {
    let body = json!([google(429, "RESOURCE_EXHAUSTED", "slow down", json!([]))]);
    let mapped = map_http_error(http(429, body));
    assert!(
        matches!(&mapped, ApiError::Transport(TransportError::Http { status, .. }) if status.as_u16() == 429),
        "{mapped:?}"
    );
    let array_quota = json!([google(
        429,
        "RESOURCE_EXHAUSTED",
        "check your plan and billing details",
        json!([])
    )]);
    assert!(matches!(
        map_http_error(http(429, array_quota)),
        ApiError::QuotaExceeded
    ));
}

#[test]
fn stream_errors_map_by_status() {
    let cases = [
        ("RESOURCE_EXHAUSTED", "rate"),
        ("UNAVAILABLE", "overloaded"),
        ("INVALID_ARGUMENT", "invalid"),
        ("NOT_FOUND", "missing"),
        ("INTERNAL", "stream"),
    ];
    for (status, kind) in cases {
        let error = stream_error(&json!({"code": 1, "status": status, "message": "m"}));
        let actual = match error {
            ApiError::Transport(TransportError::Http { status, .. })
                if status == StatusCode::TOO_MANY_REQUESTS =>
            {
                "rate"
            }
            ApiError::ServerOverloaded { .. } => "overloaded",
            ApiError::InvalidRequest { .. } => "invalid",
            ApiError::ModelNotFound { .. } => "missing",
            ApiError::Stream(_) => "stream",
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(actual, kind, "{status}");
    }
}

#[test]
fn retry_delays_accept_fractions_and_reject_nonsense() {
    let with_delay = |delay: &str| json!({"details": [{"@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": delay}]});
    assert!(retry_delay(&with_delay("1.5s")).is_some());
    assert!(retry_delay(&with_delay("-1s")).is_none());
    assert!(retry_delay(&with_delay("soon")).is_none());
    assert!(retry_delay(&json!({})).is_none());
}

#[test]
fn a_billing_quota_is_reported_as_quota() {
    let mapped = map_http_error(http(
        429,
        google(
            429,
            "RESOURCE_EXHAUSTED",
            "You exceeded your current quota, please check your plan and billing details.",
            json!([]),
        ),
    ));
    assert!(matches!(mapped, ApiError::QuotaExceeded), "{mapped:?}");
}
