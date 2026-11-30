use std::{
    env,
    pin::Pin,
    sync::{Arc, Mutex, OnceLock},
    task::{Context, Poll},
    time::Instant,
};

// Tee request data as it streams through Axum; the logger never buffers the full body.
use axum::{
    body::{Body, Bytes},
    extract::MatchedPath,
    http::{
        header::{self, HeaderName, HeaderValue},
        Request,
    },
    middleware::Next,
    response::Response,
};
use http_body::{Body as HttpBody, Frame, SizeHint};
use http_body_util::BodyExt;
use serde_json::Value;
use tracing::Instrument;

const MAX_LOGGED_JSON_BYTES: usize = 16 * 1024;
const REDACTED: &str = "[REDACTED]";
const REQUEST_ID_HEADER: HeaderName = HeaderName::from_static("x-request-id");

#[derive(Clone, Debug)]
pub struct RequestId(pub String);

static APP_ENVIRONMENT: OnceLock<String> = OnceLock::new();

pub fn app_environment() -> &'static str {
    APP_ENVIRONMENT
        .get_or_init(|| {
            env::var("APP_ENV")
                .ok()
                .map(|value| value.trim().to_ascii_lowercase())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "development".to_owned())
        })
        .as_str()
}

pub fn generate_request_id() -> String {
    format!("req_{}", cuid2::create_id())
}

#[derive(Default)]
struct BodyCapture {
    bytes: Vec<u8>,
    observed_bytes: usize,
    truncated: bool,
}

impl BodyCapture {
    fn record(&mut self, data: &[u8], capture_payload: bool) {
        self.observed_bytes = self.observed_bytes.saturating_add(data.len());
        if !capture_payload {
            return;
        }

        let remaining = MAX_LOGGED_JSON_BYTES.saturating_sub(self.bytes.len());
        let copied = remaining.min(data.len());
        self.bytes.extend_from_slice(&data[..copied]);
        self.truncated |= copied < data.len();
    }
}

fn should_capture_payload(environment: &str, is_json: bool) -> bool {
    is_json && environment != "production"
}

pub async fn log_request_payload(request: Request<Body>, next: Next) -> Response {
    let (mut parts, body) = request.into_parts();
    let method = parts.method.clone();
    let path = parts
        .extensions
        .get::<MatchedPath>()
        .map(|matched| matched.as_str().to_owned())
        .unwrap_or_else(|| parts.uri.path().to_owned());
    let request_id = parts
        .headers
        .get(&REQUEST_ID_HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|value| is_valid_request_id(value))
        .map(str::to_owned)
        .unwrap_or_else(generate_request_id);
    parts.extensions.insert(RequestId(request_id.clone()));
    let content_type = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let is_json = content_type.as_deref().is_some_and(is_json_content_type);
    let environment = app_environment();
    let production = environment == "production";
    let capture_payload = should_capture_payload(environment, is_json);
    let content_length = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());

    let capture = Arc::new(Mutex::new(BodyCapture::default()));
    let body_capture = Arc::clone(&capture);
    let tracked_body = body.map_frame(move |frame| {
        if let Some(data) = frame.data_ref() {
            body_capture
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .record(data.as_ref(), capture_payload);
        }
        frame
    });

    let span = tracing::info_span!(
        "http_request",
        service = "sketchflow-api",
        environment,
        request_id = %request_id,
        method = %method,
        endpoint = %path,
    );
    async move {
        let started = Instant::now();
        let mut response = next
            .run(Request::from_parts(parts, Body::new(tracked_body)))
            .await;
        let handler_finished = Instant::now();
        let capture = capture
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let body_bytes_observed = capture.observed_bytes;
        let request_payload = (!production)
            .then(|| format_payload(&capture, is_json, content_length, content_type.as_deref()));
        drop(capture);

        response.headers_mut().insert(
            &REQUEST_ID_HEADER,
            HeaderValue::from_str(&request_id).expect("validated request IDs are valid headers"),
        );
        let (parts, body) = response.into_parts();
        let response_started = Instant::now();
        let timed_body = TimedResponseBody::new(
            body,
            ResponseTiming {
                started,
                handler_finished,
                response_started,
                environment,
                production,
                request_id,
                method: method.to_string(),
                endpoint: path,
                status: parts.status.as_u16(),
                body_bytes_observed,
                request_payload,
                span: tracing::Span::current(),
            },
        );
        Response::from_parts(parts, Body::new(timed_body))
    }
    .instrument(span)
    .await
}

struct ResponseTiming {
    started: Instant,
    handler_finished: Instant,
    response_started: Instant,
    environment: &'static str,
    production: bool,
    request_id: String,
    method: String,
    endpoint: String,
    status: u16,
    body_bytes_observed: usize,
    request_payload: Option<String>,
    span: tracing::Span,
}

impl ResponseTiming {
    fn log(
        &self,
        response_bytes_observed: u64,
        finished: Instant,
        outcome: &'static str,
        body_error: Option<&str>,
    ) {
        let handler_duration_ms = self
            .handler_finished
            .duration_since(self.started)
            .as_millis() as u64;
        let response_body_duration_ms =
            finished.duration_since(self.response_started).as_millis() as u64;
        let total_duration_ms = finished.duration_since(self.started).as_millis() as u64;
        let response_body_complete = outcome == "complete";

        self.span.in_scope(|| {
            if self.production {
                tracing::info!(
                    service = "sketchflow-api",
                    environment = self.environment,
                    request_id = %self.request_id,
                    subsystem = "http",
                    event = if response_body_complete {
                        "request_completed"
                    } else {
                        "request_incomplete"
                    },
                    method = %self.method,
                    endpoint = %self.endpoint,
                    status = self.status,
                    duration_ms = handler_duration_ms,
                    handler_duration_ms,
                    response_body_duration_ms,
                    total_duration_ms,
                    body_bytes_observed = self.body_bytes_observed,
                    response_bytes_observed,
                    response_body_complete,
                    response_outcome = outcome,
                    response_error = body_error.unwrap_or("<none>"),
                    "HTTP request response timing recorded"
                );
            } else {
                tracing::info!(
                    service = "sketchflow-api",
                    environment = self.environment,
                    request_id = %self.request_id,
                    subsystem = "http",
                    event = if response_body_complete {
                        "request_completed"
                    } else {
                        "request_incomplete"
                    },
                    method = %self.method,
                    endpoint = %self.endpoint,
                    status = self.status,
                    duration_ms = handler_duration_ms,
                    handler_duration_ms,
                    response_body_duration_ms,
                    total_duration_ms,
                    body_bytes_observed = self.body_bytes_observed,
                    response_bytes_observed,
                    response_body_complete,
                    response_outcome = outcome,
                    response_error = body_error.unwrap_or("<none>"),
                    request_payload = %self.request_payload.as_deref().unwrap_or("<not captured>"),
                    "HTTP request response timing recorded"
                );
            }
        });
    }
}

struct TimedResponseBody {
    inner: Body,
    timing: Option<ResponseTiming>,
    response_bytes_observed: u64,
}

impl TimedResponseBody {
    fn new(inner: Body, timing: ResponseTiming) -> Self {
        let mut body = Self {
            inner,
            timing: Some(timing),
            response_bytes_observed: 0,
        };
        if body.inner.is_end_stream() {
            body.finish("complete", None);
        }
        body
    }

    fn finish(&mut self, outcome: &'static str, body_error: Option<&str>) {
        if let Some(timing) = self.timing.take() {
            timing.log(
                self.response_bytes_observed,
                Instant::now(),
                outcome,
                body_error,
            );
        }
    }
}

impl HttpBody for TimedResponseBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.as_mut().get_mut();
        match Pin::new(&mut this.inner).poll_frame(context) {
            Poll::Ready(Some(Ok(frame))) => {
                this.response_bytes_observed = this
                    .response_bytes_observed
                    .saturating_add(frame.data_ref().map_or(0, |data| data.len() as u64));
                if this.inner.is_end_stream() {
                    this.finish("complete", None);
                }
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(error))) => {
                let error_message = error.to_string();
                this.finish("body_error", Some(&error_message));
                Poll::Ready(Some(Err(error)))
            }
            Poll::Ready(None) => {
                this.finish("complete", None);
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

impl Drop for TimedResponseBody {
    fn drop(&mut self) {
        if self.timing.is_some() {
            let outcome = if self.inner.is_end_stream() {
                "complete"
            } else {
                "body_dropped"
            };
            self.finish(outcome, None);
        }
    }
}

fn is_valid_request_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn is_json_content_type(content_type: &str) -> bool {
    let media_type = content_type.split(';').next().unwrap_or_default().trim();

    media_type.eq_ignore_ascii_case("application/json")
        || media_type
            .rsplit_once('/')
            .is_some_and(|(_, subtype)| subtype.to_ascii_lowercase().ends_with("+json"))
}

fn format_payload(
    capture: &BodyCapture,
    is_json: bool,
    content_length: Option<u64>,
    content_type: Option<&str>,
) -> String {
    if capture.observed_bytes == 0 {
        return if content_length.is_some_and(|length| length > 0) {
            "<body not consumed>".to_owned()
        } else {
            "<empty>".to_owned()
        };
    }
    if !is_json {
        return format!(
            "<omitted: non-JSON body; content-type={}>",
            content_type.unwrap_or("unknown")
        );
    }
    if capture.truncated {
        return format!("<omitted: JSON body exceeds {MAX_LOGGED_JSON_BYTES} byte logging limit>");
    }
    if content_length.is_some_and(|length| length > capture.observed_bytes as u64) {
        return "<omitted: JSON body was not fully consumed>".to_owned();
    }

    match serde_json::from_slice::<Value>(&capture.bytes) {
        Ok(mut value) => {
            redact_sensitive_fields(&mut value);
            match serde_json::to_string(&value) {
                Ok(payload) => payload,
                Err(error) => {
                    tracing::warn!(
                        subsystem = "http",
                        event = "request_payload_serialization_failed",
                        %error,
                        "Failed to serialize redacted API request payload"
                    );
                    "<JSON serialization failed>".to_owned()
                }
            }
        }
        Err(_) => "<omitted: invalid or incomplete JSON body>".to_owned(),
    }
}

fn redact_sensitive_fields(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                if is_sensitive_key(key) {
                    *value = Value::String(REDACTED.to_owned());
                } else {
                    redact_sensitive_fields(value);
                }
            }
        }
        Value::Array(values) => {
            for value in values {
                redact_sensitive_fields(value);
            }
        }
        _ => {}
    }
}

fn is_sensitive_key(key: &str) -> bool {
    let normalized: String = key
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();

    [
        "password",
        "passphrase",
        "token",
        "secret",
        "apikey",
        "session",
        "authorization",
        "cookie",
        "signature",
        "email",
        "phone",
        "address",
        "name",
        "card",
        "cvv",
        "cvc",
        "otp",
        "privatekey",
        "credential",
        "prompt",
        "content",
        "description",
        "message",
    ]
    .iter()
    .any(|sensitive_fragment| normalized.contains(sensitive_fragment))
}

#[cfg(test)]
mod tests {
    use std::{
        io,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use axum::{
        body::{to_bytes, Body},
        http::{Request, StatusCode},
        middleware,
        routing::{get, post},
        Json, Router,
    };
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use super::{
        format_payload, log_request_payload, redact_sensitive_fields, should_capture_payload,
        BodyCapture, ResponseTiming,
    };

    #[derive(Clone)]
    struct TestWriter(Arc<Mutex<Vec<u8>>>);

    impl io::Write for TestWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn production_requests_count_bytes_without_capturing_json() {
        let body = br#"{"elements":[{"id":"private-board-data"}]}"#;
        let mut capture = BodyCapture::default();
        capture.record(body, should_capture_payload("production", true));

        assert_eq!(capture.observed_bytes, body.len());
        assert!(capture.bytes.is_empty());
        assert!(!capture.truncated);
    }

    #[test]
    fn non_production_json_payload_capture_remains_enabled() {
        assert!(should_capture_payload("development", true));
        assert!(!should_capture_payload("development", false));
    }

    #[test]
    fn redacts_sensitive_fields_recursively() {
        let mut payload = json!({
            "email": "person@example.com",
            "profile": { "displayName": "Private Name" },
            "password": "do-not-log",
            "access_token": "do-not-log",
            "items": [{ "message": "private text", "count": 2 }]
        });

        redact_sensitive_fields(&mut payload);

        assert_eq!(
            payload,
            json!({
                "email": "[REDACTED]",
                "profile": { "displayName": "[REDACTED]" },
                "password": "[REDACTED]",
                "access_token": "[REDACTED]",
                "items": [{ "message": "[REDACTED]", "count": 2 }]
            })
        );
    }

    #[test]
    fn formatted_payload_redacts_before_logging() {
        let body = br#"{"password":"do-not-log","count":2}"#;
        let mut capture = BodyCapture::default();
        capture.record(body, true);

        let logged: Value = serde_json::from_str(&format_payload(
            &capture,
            true,
            Some(body.len() as u64),
            Some("application/json"),
        ))
        .unwrap();

        assert_eq!(logged["password"], "[REDACTED]");
        assert_eq!(logged["count"], 2);
    }

    #[test]
    fn omits_large_json_bodies_and_non_json_payloads() {
        let mut capture = BodyCapture::default();
        capture.record(&vec![b'x'; super::MAX_LOGGED_JSON_BYTES + 1], true);
        assert!(
            format_payload(&capture, true, None, Some("application/json"))
                .contains("logging limit")
        );

        let mut capture = BodyCapture::default();
        capture.record(b"binary", false);
        assert!(format_payload(&capture, false, None, Some("image/png")).contains("non-JSON body"));
    }

    #[tokio::test]
    async fn middleware_preserves_large_json_requests() {
        async fn accept_json(Json(payload): Json<Value>) -> StatusCode {
            assert_eq!(payload["data"].as_str().map(str::len), Some(20 * 1024));
            StatusCode::NO_CONTENT
        }

        let app = Router::new()
            .route("/api/test", post(accept_json))
            .layer(middleware::from_fn(log_request_payload));
        let body = serde_json::to_vec(&json!({ "data": "x".repeat(20 * 1024) })).unwrap();
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/test")
                    .header("content-type", "application/json")
                    .header("x-request-id", "req_test123")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            response.headers().get("x-request-id").unwrap(),
            "req_test123"
        );
        assert!(to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn middleware_preserves_response_body() {
        let app = Router::new()
            .route("/api/test", get(|| async { "response body" }))
            .layer(middleware::from_fn(log_request_payload));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/test")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(
            &to_bytes(response.into_body(), usize::MAX).await.unwrap()[..],
            b"response body"
        );
    }

    #[tokio::test]
    async fn middleware_replaces_invalid_request_ids() {
        let app = Router::new()
            .route("/api/test", post(|| async { StatusCode::NO_CONTENT }))
            .layer(middleware::from_fn(log_request_payload));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/test")
                    .header("x-request-id", "not a valid id")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        let request_id = response
            .headers()
            .get("x-request-id")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(request_id.starts_with("req_"));
        assert!(super::is_valid_request_id(request_id));
    }

    #[test]
    fn logs_handler_and_response_body_durations() {
        let output = Arc::new(Mutex::new(Vec::new()));
        let writer = output.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || TestWriter(writer.clone()))
            .finish();
        let _subscriber_guard = tracing::subscriber::set_default(subscriber);

        let started = std::time::Instant::now();
        let handler_finished = started + Duration::from_millis(5);
        let finished = handler_finished + Duration::from_millis(20);
        ResponseTiming {
            started,
            handler_finished,
            response_started: handler_finished,
            environment: "production",
            production: true,
            request_id: "req_test123".to_owned(),
            method: "GET".to_owned(),
            endpoint: "/api/test".to_owned(),
            status: 200,
            body_bytes_observed: 0,
            request_payload: None,
            span: tracing::Span::current(),
        }
        .log(8, finished, "complete", None);

        let output = String::from_utf8(
            output
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone(),
        )
        .unwrap();
        assert!(output.contains("event=\"request_completed\""), "{output:?}");
        assert!(output.contains("handler_duration_ms=5"));
        assert!(output.contains("response_body_duration_ms=20"));
        assert!(output.contains("total_duration_ms=25"));
        assert!(output.contains("response_bytes_observed=8"));
    }
}
