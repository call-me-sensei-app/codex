//! Native Gemini wire (Angelo fork).
//!
//! Streams a Codex model request through Google's documented Gemini API
//! (`POST {base_url}/models/{model}:streamGenerateContent?alt=sse`, ai.google.dev/api) and reports
//! the reply as the same [`ResponseEvent`]s the Responses wire produces, so Codex's agent loop,
//! tools, approvals and history are unchanged. A provider selects it with `wire_api = "gemini"`.
//!
//! * [`request`]: Codex history, tools and settings as a `GenerateContentRequest`.
//! * [`stream`]: SSE chunks as response events, usage included.
//! * [`signature`]: thought signatures kept in history and sent back on the parts they sign.
//! * [`error`]: Google error statuses as Codex error kinds.

mod error;
mod request;
mod signature;
mod stream;
mod tools;

use crate::auth::SharedAuthProvider;
use crate::common::ResponseEvent;
use crate::common::ResponseStream;
use crate::common::ResponsesApiRequest;
use crate::endpoint::ResponsesOptions;
use crate::endpoint::session::EndpointSession;
use crate::error::ApiError;
use crate::provider::Provider;
use crate::requests::Compression;
use crate::telemetry::SseTelemetry;
use codex_client::EncodedJsonBody;
use codex_client::HttpTransport;
use codex_client::RequestCompression;
use codex_client::RequestTelemetry;
use http::HeaderMap;
use http::HeaderValue;
use http::Method;
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::instrument;

/// Header carrying a Gemini API key (ai.google.dev/gemini-api/docs/api-key).
pub const GEMINI_API_KEY_HEADER: &str = "x-goog-api-key";

/// Client for one Gemini provider endpoint.
pub struct GeminiClient<T: HttpTransport> {
    session: EndpointSession<T>,
    sse_telemetry: Option<Arc<dyn SseTelemetry>>,
}

impl<T: HttpTransport> GeminiClient<T> {
    pub fn new(transport: T, mut provider: Provider, auth: SharedAuthProvider) -> Self {
        // `alt=sse` selects server-sent events; without it the stream is one JSON array.
        provider
            .query_params
            .get_or_insert_default()
            .insert("alt".to_string(), "sse".to_string());
        Self {
            session: EndpointSession::new(transport, provider, auth),
            sse_telemetry: None,
        }
    }

    pub fn with_telemetry(
        self,
        request: Option<Arc<dyn RequestTelemetry>>,
        sse: Option<Arc<dyn SseTelemetry>>,
    ) -> Self {
        Self {
            session: self.session.with_request_telemetry(request),
            sse_telemetry: sse,
        }
    }

    /// Sends `request` and streams the reply.
    ///
    /// Codex's own routing headers (`options.extra_headers`, session and thread IDs) are meant for
    /// OpenAI endpoints and are not sent to Google; the provider's configured headers and auth are.
    pub async fn stream_request(
        &self,
        request: ResponsesApiRequest,
        options: ResponsesOptions,
    ) -> Result<ResponseStream, ApiError> {
        self.stream_request_with_observer(request, options, |_| {})
            .await
    }

    /// Like [`Self::stream_request`], and gives the observer a shared copy of the exact Gemini
    /// JSON before transport dispatch, as `ResponsesClient::stream_request_with_observer` does.
    #[instrument(
        name = "gemini.stream_request",
        level = "info",
        skip_all,
        fields(transport = "gemini_http", http.method = "POST", model = %request.model)
    )]
    pub async fn stream_request_with_observer(
        &self,
        request: ResponsesApiRequest,
        options: ResponsesOptions,
        on_encoded: impl FnOnce(&bytes::Bytes),
    ) -> Result<ResponseStream, ApiError> {
        let gemini = request::build_request(&request)?;
        let body = EncodedJsonBody::encode(&gemini.body)
            .map_err(|err| ApiError::Stream(format!("failed to encode Gemini request: {err}")))?;
        on_encoded(body.shared_bytes());
        let request_compression = match options.compression {
            Compression::None => RequestCompression::None,
            Compression::Zstd => RequestCompression::Zstd,
        };
        let idle_timeout = self.session.provider().stream_idle_timeout;
        let path = request::stream_path(&request.model);
        let response = self.session.stream_encoded_json_with(
            Method::POST,
            &path,
            HeaderMap::new(),
            Some(body),
            |req| {
                req.headers.insert(
                    http::header::ACCEPT,
                    HeaderValue::from_static("text/event-stream"),
                );
                req.compression = request_compression;
            },
        );
        // Angelo fork: Gemini sends its response headers with its first output, so a response that
        // never starts would wait with no limit. That wait gets the stream's idle limit and the same
        // retryable error kind as a stream that goes quiet.
        let stream_response = match tokio::time::timeout(idle_timeout, response).await {
            Ok(result) => result.map_err(error::map_http_error)?,
            Err(_) => {
                return Err(ApiError::Stream(format!(
                    "no response from Gemini within {} s (its response never started)",
                    idle_timeout.as_secs()
                )));
            }
        };

        let (tx_event, rx_event) = mpsc::channel::<Result<ResponseEvent, ApiError>>(1600);
        let telemetry = self.sse_telemetry.clone();
        let state = stream::GeminiStreamState::new(gemini.tools);
        tokio::spawn(stream::process_sse(
            stream_response.bytes,
            state,
            tx_event,
            idle_timeout,
            telemetry,
        ));
        Ok(ResponseStream {
            routing_affinity: None,
            rx_event,
            upstream_request_id: None,
            interrupt: None,
        })
    }
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod client_tests;
