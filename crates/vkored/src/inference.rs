//! Local OpenAI-compatible HTTP adapter. These are host API types, not a
//! guest wire protocol. The future Kore-owned channel plugs into `Backend`.
use std::{
    convert::Infallible,
    future::Future,
    net::{SocketAddr, TcpListener},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, State, rejection::JsonRejection},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_core::Stream;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Semaphore, mpsc, oneshot};

#[cfg(all(feature = "lfm", target_os = "macos"))]
pub mod lfm;

pub const MAX_REQUEST_BYTES: usize = 1 << 20;
pub const MAX_OUTPUT_BYTES: usize = 4 << 20;
const MAX_CONNECTIONS: usize = 32;
const DEADLINE: Duration = Duration::from_secs(300);

/// What a message holds. A model's reply that only calls functions has no text,
/// which clients write as `null` or leave out.
fn text_or_null<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Message {
    pub role: String,
    #[serde(default, deserialize_with = "text_or_null")]
    pub content: String,
    /// The calls an assistant message made.
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    /// The call a `tool` message answers.
    #[serde(default)]
    pub tool_call_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: CalledFunction,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CalledFunction {
    pub name: String,
    /// A JSON object, as text.
    pub arguments: String,
}

/// A function the model may call.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Tool {
    #[serde(rename = "type")]
    pub kind: String,
    pub function: Function,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Function {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// A JSON Schema object.
    #[serde(default)]
    pub parameters: Option<Value>,
}

/// Text chat, one completion and bounded sampling, with function tools.
/// Unsupported options are rejected rather than silently changing semantics.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<Message>,
    #[serde(default)]
    pub tools: Vec<Tool>,
    #[serde(default)]
    pub stream: bool,
    pub max_tokens: Option<u32>,
    pub max_completion_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    pub n: Option<u32>,
}

/// A call the model made. The arguments are JSON text.
#[derive(Debug, PartialEq, Eq)]
pub struct Call {
    pub name: String,
    pub arguments: String,
}

#[derive(Debug)]
pub struct Completion {
    pub text: String,
    /// Calls the model made; with any, `finish_reason` is `ToolCalls`.
    pub calls: Vec<Call>,
    pub finish_reason: FinishReason,
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    Stop,
    Length,
    ToolCalls,
}

#[derive(Clone, Debug, Serialize)]
pub struct Model {
    pub id: String,
}

/// A provider must return only currently usable models, honor every accepted
/// request option, and stop/reclaim work when its future is dropped. No replay
/// after timeout or disconnect. Implementations must not block the HTTP runtime.
///
/// With `deltas`, the request is streamed: the provider sends the reply's words
/// as it makes them, never the words of a call, and returns the whole reply when
/// done. A provider that cannot stream may leave `deltas` unused, and the whole
/// text is sent at the end. The channel is unbounded, so a provider's own limit
/// on the reply is what bounds it.
pub trait Backend: Send + Sync + 'static {
    fn models(&self) -> impl Future<Output = Result<Vec<Model>, ApiError>> + Send;
    fn complete(
        &self,
        request: ChatRequest,
        deltas: Option<mpsc::UnboundedSender<String>>,
    ) -> impl Future<Output = Result<Completion, ApiError>> + Send;
}

/// Explicitly disconnected production adapter until libkore exports a channel.
pub struct Unavailable;
impl Backend for Unavailable {
    async fn models(&self) -> Result<Vec<Model>, ApiError> {
        Ok(Vec::new())
    }
    async fn complete(
        &self,
        _: ChatRequest,
        _: Option<mpsc::UnboundedSender<String>>,
    ) -> Result<Completion, ApiError> {
        Err(ApiError::unavailable())
    }
}

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
}
impl ApiError {
    pub fn unavailable() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "backend_unavailable",
            "No guest inference backend is connected. The Kore channel is not yet integrated.",
        )
    }
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request", message)
    }
}
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let kind = if self.status.is_server_error() {
            "server_error"
        } else {
            "invalid_request_error"
        };
        (self.status, Json(json!({"error": {"message": self.message, "type": kind, "param": null, "code": self.code}}))).into_response()
    }
}

pub fn router<B: Backend>(backend: Arc<B>) -> Router {
    Router::new()
        .route("/v1/models", get(models::<B>))
        .route("/v1/chat/completions", post(chat::<B>))
        .fallback(|| async {
            ApiError::new(StatusCode::NOT_FOUND, "not_found", "Unknown API endpoint")
        })
        .method_not_allowed_fallback(|| async {
            ApiError::new(
                StatusCode::METHOD_NOT_ALLOWED,
                "method_not_allowed",
                "Method not allowed",
            )
        })
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .layer(middleware::from_fn(local_request))
        .with_state(backend)
}

async fn local_request(request: axum::extract::Request, next: Next) -> Response {
    // Loopback alone does not prevent a hostile web page or DNS rebinding.
    // No browser origins or non-local Host authorities are accepted.
    let local_host = request
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.parse::<axum::http::uri::Authority>().ok())
        .is_some_and(|a| matches!(a.host(), "localhost" | "127.0.0.1" | "[::1]"));
    if !local_host || request.headers().contains_key(header::ORIGIN) {
        return ApiError::new(
            StatusCode::FORBIDDEN,
            "local_clients_only",
            "Use a local HTTP client with a loopback URL",
        )
        .into_response();
    }
    match tokio::time::timeout(DEADLINE, next.run(request)).await {
        Ok(response) => response,
        Err(_) => ApiError::new(
            StatusCode::GATEWAY_TIMEOUT,
            "request_timeout",
            "Inference request timed out",
        )
        .into_response(),
    }
}

async fn available_models<B: Backend>(backend: &B) -> Result<Vec<Model>, ApiError> {
    let models = backend.models().await?;
    if models.len() > 256 || models.iter().any(|m| m.id.is_empty() || m.id.len() > 256) {
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            "invalid_backend_response",
            "Backend model list exceeds API bounds",
        ));
    }
    Ok(models)
}

async fn models<B: Backend>(State(backend): State<Arc<B>>) -> Result<Json<Value>, ApiError> {
    let models = available_models(backend.as_ref()).await?;
    Ok(Json(
        json!({"object": "list", "data": models.into_iter().map(|m| json!({"id": m.id, "object": "model", "created": 0, "owned_by": "kore"})).collect::<Vec<_>>()}),
    ))
}

/// Names a function may have, which is what the protocol allows.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn completion_id() -> (String, u64) {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    (
        format!(
            "chatcmpl-{}-{created}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ),
        created,
    )
}

fn bad_output() -> ApiError {
    ApiError::new(
        StatusCode::BAD_GATEWAY,
        "invalid_backend_response",
        "Backend output exceeds API bounds",
    )
}

/// A call as the protocol shows it, numbered within its reply.
fn shown_call(id: &str, at: usize, call: &Call) -> Value {
    json!({"index": at, "id": format!("call_{id}_{at}"), "type": "function",
        "function": {"name": call.name, "arguments": call.arguments}})
}

fn usage(completion: &Completion) -> Value {
    json!({"prompt_tokens": completion.prompt_tokens, "completion_tokens": completion.completion_tokens,
        "total_tokens": u64::from(completion.prompt_tokens) + u64::from(completion.completion_tokens)})
}

async fn chat<B: Backend>(
    State(backend): State<Arc<B>>,
    request: Result<Json<ChatRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(request) =
        request.map_err(|e| ApiError::new(e.status(), "invalid_request", e.body_text()))?;
    validate(&request)?;
    // Empty availability is a disconnected/unready backend, not an invented model.
    let models = available_models(backend.as_ref()).await?;
    if models.is_empty() {
        return Err(ApiError::unavailable());
    }
    if !models.iter().any(|m| m.id == request.model) {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "model_not_found",
            "The requested model is not available",
        ));
    }
    let model = request.model.clone();
    let (id, created) = completion_id();
    if request.stream {
        return Ok(stream(backend, request, model, id, created));
    }
    let completion = backend.complete(request, None).await?;
    if completion.text.len() > MAX_OUTPUT_BYTES {
        return Err(bad_output());
    }
    let calls: Vec<Value> = completion
        .calls
        .iter()
        .enumerate()
        .map(|(at, call)| {
            let mut shown = shown_call(&id, at, call);
            shown.as_object_mut().map(|o| o.remove("index"));
            shown
        })
        .collect();
    let mut message = json!({"role": "assistant", "content": completion.text});
    if !calls.is_empty() {
        message["tool_calls"] = Value::Array(calls);
        if completion.text.is_empty() {
            message["content"] = Value::Null;
        }
    }
    Ok(Json(json!({
        "id": id, "object": "chat.completion", "created": created, "model": model,
        "choices": [{"index": 0, "message": message, "finish_reason": completion.finish_reason}],
        "usage": usage(&completion)
    }))
    .into_response())
}

/// The events of one streamed reply. Dropping it, which is what a client that
/// goes away does, stops the task making them and so the provider's work.
struct Events {
    events: mpsc::UnboundedReceiver<String>,
    task: tokio::task::AbortHandle,
}

impl Stream for Events {
    type Item = Result<String, Infallible>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.events.poll_recv(cx).map(|event| event.map(Ok))
    }
}

impl Drop for Events {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn stream<B: Backend>(
    backend: Arc<B>,
    request: ChatRequest,
    model: String,
    id: String,
    created: u64,
) -> Response {
    let (events, received) = mpsc::unbounded_channel::<String>();
    let task = tokio::spawn(async move {
        let chunk = |delta: Value, finish: Value| {
            let body = json!({"id": id, "object": "chat.completion.chunk", "created": created, "model": model,
                "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]});
            format!("data: {body}\n\n")
        };
        let _ = events.send(chunk(
            json!({"role": "assistant", "content": ""}),
            Value::Null,
        ));
        let (deltas, mut words) = mpsc::unbounded_channel::<String>();
        let work = backend.complete(request, Some(deltas));
        tokio::pin!(work);
        let sent = AtomicUsize::new(0);
        let say = |text: String| -> Result<(), ApiError> {
            let total = sent.fetch_add(text.len(), Ordering::Relaxed) + text.len();
            if total > MAX_OUTPUT_BYTES {
                return Err(bad_output());
            }
            let _ = events.send(chunk(json!({"content": text}), Value::Null));
            Ok(())
        };
        let outcome = loop {
            tokio::select! {
                Some(text) = words.recv() => {
                    if let Err(error) = say(text) { break Err(error); }
                }
                done = &mut work => {
                    while let Ok(text) = words.try_recv() {
                        if let Err(error) = say(text) { return finish_stream::<()>(&events, Err(error)); }
                    }
                    break done.map(|completion| (sent.load(Ordering::Relaxed), completion));
                }
            }
        };
        let outcome = outcome.map(|(streamed, completion)| {
            // A provider that did not stream gives its words now.
            if streamed == 0 && !completion.text.is_empty() {
                let _ = events.send(chunk(json!({"content": completion.text}), Value::Null));
            }
            let calls: Vec<Value> = completion
                .calls
                .iter()
                .enumerate()
                .map(|(at, call)| shown_call(&id, at, call))
                .collect();
            if !calls.is_empty() {
                let _ = events.send(chunk(json!({"tool_calls": calls}), Value::Null));
            }
            let finish = json!(completion.finish_reason);
            let _ = events.send(chunk(json!({}), finish));
        });
        finish_stream(&events, outcome);
    });
    let body = Body::from_stream(Events {
        events: received,
        task: task.abort_handle(),
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(body)
        .unwrap_or_else(|_| ApiError::unavailable().into_response())
}

/// The last events of a stream: an error if it failed, then the end.
fn finish_stream<T>(events: &mpsc::UnboundedSender<String>, outcome: Result<T, ApiError>) {
    if let Err(error) = outcome {
        let kind = if error.status.is_server_error() {
            "server_error"
        } else {
            "invalid_request_error"
        };
        let body = json!({"error": {"message": error.message, "type": kind, "param": null, "code": error.code}});
        let _ = events.send(format!("data: {body}\n\n"));
    }
    let _ = events.send("data: [DONE]\n\n".into());
}

fn validate(request: &ChatRequest) -> Result<(), ApiError> {
    if request.model.trim().is_empty() || request.model.len() > 256 {
        return Err(ApiError::invalid("model must contain 1 to 256 bytes"));
    }
    if request.messages.is_empty()
        || request.messages.len() > 256
        || request.messages.iter().any(|m| {
            !matches!(
                m.role.as_str(),
                "system" | "developer" | "user" | "assistant" | "tool"
            )
        })
    {
        return Err(ApiError::invalid(
            "messages must contain 1 to 256 text messages with supported roles",
        ));
    }
    for message in &request.messages {
        let tool = message.role == "tool";
        if tool
            != message
                .tool_call_id
                .as_ref()
                .is_some_and(|id| !id.is_empty())
        {
            return Err(ApiError::invalid(
                "a tool message names the call it answers, and no other message does",
            ));
        }
        if !message.tool_calls.is_empty() && message.role != "assistant" {
            return Err(ApiError::invalid("only an assistant message makes calls"));
        }
        if message.tool_calls.len() > 16
            || message.tool_calls.iter().any(|call| {
                call.kind != "function"
                    || call.id.is_empty()
                    || call.id.len() > 256
                    || !valid_name(&call.function.name)
                    || call.function.arguments.len() > 64 * 1024
                    || !serde_json::from_str::<Value>(&call.function.arguments)
                        .is_ok_and(|arguments| arguments.is_object())
            })
        {
            return Err(ApiError::invalid(
                "calls are at most 16 per message, each a function with a name and a JSON object of arguments",
            ));
        }
    }
    if request.tools.len() > 64
        || request.tools.iter().any(|tool| {
            tool.kind != "function"
                || !valid_name(&tool.function.name)
                || tool
                    .function
                    .description
                    .as_ref()
                    .is_some_and(|d| d.len() > 8 * 1024)
                || tool.function.parameters.as_ref().is_some_and(|p| {
                    !p.is_object() || serde_json::to_string(p).map_or(true, |t| t.len() > 32 * 1024)
                })
        })
    {
        return Err(ApiError::invalid(
            "tools are at most 64 functions with names, short descriptions and object schemas",
        ));
    }
    if request.n.is_some_and(|n| n != 1) {
        return Err(ApiError::invalid("Only n: 1 is supported"));
    }
    if request.max_tokens.is_some() && request.max_completion_tokens.is_some() {
        return Err(ApiError::invalid("Specify only one token limit"));
    }
    if request
        .max_tokens
        .or(request.max_completion_tokens)
        .is_some_and(|n| n == 0 || n > 32768)
    {
        return Err(ApiError::invalid("Token limit must be between 1 and 32768"));
    }
    if request
        .temperature
        .is_some_and(|n| !n.is_finite() || !(0.0..=2.0).contains(&n))
        || request
            .top_p
            .is_some_and(|n| !n.is_finite() || !(0.0..=1.0).contains(&n))
    {
        return Err(ApiError::invalid("temperature must be 0..2 and top_p 0..1"));
    }
    Ok(())
}

/// Owns the listener and all its connections. Drop stops it and cancels work;
/// the UI and CLI share this lifecycle, with no independent inference policy.
pub struct Server {
    pub address: SocketAddr,
    stop: Option<oneshot::Sender<()>>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Server {
    pub fn start<B: Backend>(address: SocketAddr, backend: Arc<B>) -> Result<Self, String> {
        if !address.ip().is_loopback() {
            return Err("the inference API must bind to a loopback address".into());
        }
        let listener = TcpListener::bind(address).map_err(|e| e.to_string())?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let address = listener.local_addr().map_err(|e| e.to_string())?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        let (stop, stopped) = oneshot::channel();
        let worker = thread::Builder::new().name("vkore-inference-api".into()).spawn(move || {
            runtime.block_on(async move {
                let Ok(listener) = tokio::net::TcpListener::from_std(listener) else { return; };
                let app = router(backend);
                let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
                let mut tasks = tokio::task::JoinSet::new();
                tokio::pin!(stopped);
                loop {
                    tokio::select! {
                        _ = &mut stopped => break,
                        _ = tasks.join_next(), if !tasks.is_empty() => {},
                        accepted = listener.accept() => {
                            let Ok((socket, _)) = accepted else { break; };
                            let Ok(permit) = slots.clone().try_acquire_owned() else { drop(socket); continue; };
                            let service = hyper_util::service::TowerToHyperService::new(app.clone());
                            tasks.spawn(async move {
                                let _permit = permit;
                                let mut http = hyper::server::conn::http1::Builder::new();
                                http.keep_alive(false).max_buf_size(16 * 1024)
                                    .timer(hyper_util::rt::TokioTimer::new())
                                    .header_read_timeout(Duration::from_secs(10));
                                let connection = http.serve_connection(hyper_util::rt::TokioIo::new(socket), service);
                                let _ = tokio::time::timeout(DEADLINE + Duration::from_secs(5), connection).await;
                            });
                        }
                    }
                }
                tasks.abort_all();
                while tasks.join_next().await.is_some() {}
            });
        }).map_err(|e| e.to_string())?;
        Ok(Self {
            address,
            stop: Some(stop),
            worker: Some(worker),
        })
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;

    async fn request<B: Backend>(
        backend: B,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .uri(path)
            .header("host", "127.0.0.1:8080");
        let body = match body {
            Some(body) => {
                req = req
                    .method("POST")
                    .header("content-type", "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        let response = router(Arc::new(backend))
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), MAX_OUTPUT_BYTES)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }
    fn prompt() -> Value {
        json!({"model": "test", "messages": [{"role": "user", "content": "hello"}]})
    }

    #[tokio::test]
    async fn disconnected_backend_is_honest_and_errors_are_openai_shaped() {
        let (status, body) = request(Unavailable, "/v1/models", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"], json!([]));
        let (status, body) = request(Unavailable, "/v1/chat/completions", Some(prompt())).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"]["code"], "backend_unavailable");
        let mut invalid = prompt();
        invalid["functions"] = json!([]);
        assert_eq!(
            request(Unavailable, "/v1/chat/completions", Some(invalid))
                .await
                .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    struct Fixture;
    impl Backend for Fixture {
        async fn models(&self) -> Result<Vec<Model>, ApiError> {
            Ok(vec![Model { id: "test".into() }])
        }
        async fn complete(
            &self,
            request: ChatRequest,
            _: Option<mpsc::UnboundedSender<String>>,
        ) -> Result<Completion, ApiError> {
            assert_eq!(request.messages[0].content, "hello");
            Ok(Completion {
                text: "world".into(),
                calls: Vec::new(),
                finish_reason: FinishReason::Stop,
                prompt_tokens: 1,
                completion_tokens: 1,
            })
        }
    }
    #[tokio::test]
    async fn completion_envelope_and_option_refusals() {
        let (status, body) = request(Fixture, "/v1/chat/completions", Some(prompt())).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["choices"][0]["message"]["content"], "world");
        assert_eq!(body["usage"]["total_tokens"], 2);
        for (key, value) in [
            ("n", json!(2)),
            ("max_tokens", json!(0)),
            ("temperature", json!(3)),
        ] {
            let mut input = prompt();
            input[key] = value;
            assert_eq!(
                request(Fixture, "/v1/chat/completions", Some(input))
                    .await
                    .0,
                StatusCode::BAD_REQUEST
            );
        }
    }
    #[tokio::test]
    async fn request_bounds_and_browser_origin_are_enforced() {
        for (host, origin) in [
            ("attacker.example", None),
            ("127.0.0.1:8080", Some("https://attacker.example")),
        ] {
            let mut req = Request::builder().uri("/v1/models").header("host", host);
            if let Some(origin) = origin {
                req = req.header("origin", origin);
            }
            let response = router(Arc::new(Unavailable))
                .oneshot(req.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
        let req = Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("host", "localhost:8080")
            .header("content-type", "application/json")
            .body(Body::from("x".repeat(MAX_REQUEST_BYTES + 1)))
            .unwrap();
        let response = router(Arc::new(Unavailable)).oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let body = to_bytes(response.into_body(), MAX_OUTPUT_BYTES)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert!(body["error"]["message"].is_string());
        assert_eq!(
            request(Unavailable, "/v1/missing", None).await.0,
            StatusCode::NOT_FOUND
        );
    }

    /// Says "Hel", "lo", then calls `lookup`, when offered a tool; waits for ever
    /// when asked for `wait`, and records that it was dropped.
    struct Calling {
        dropped: Arc<std::sync::atomic::AtomicBool>,
    }
    struct OnDrop(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for OnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    impl Backend for Calling {
        async fn models(&self) -> Result<Vec<Model>, ApiError> {
            Ok(vec![Model { id: "test".into() }])
        }
        async fn complete(
            &self,
            request: ChatRequest,
            deltas: Option<mpsc::UnboundedSender<String>>,
        ) -> Result<Completion, ApiError> {
            let _guard = OnDrop(self.dropped.clone());
            if request.messages[0].content == "wait" {
                std::future::pending::<()>().await;
            }
            let called = !request.tools.is_empty();
            for word in ["Hel", "lo"] {
                if let Some(deltas) = &deltas {
                    let _ = deltas.send(word.into());
                }
            }
            Ok(Completion {
                text: "Hello".into(),
                calls: if called {
                    vec![Call {
                        name: request.tools[0].function.name.clone(),
                        arguments: r#"{"path":"/"}"#.into(),
                    }]
                } else {
                    Vec::new()
                },
                finish_reason: if called {
                    FinishReason::ToolCalls
                } else {
                    FinishReason::Stop
                },
                prompt_tokens: 3,
                completion_tokens: 2,
            })
        }
    }
    fn calling() -> Calling {
        Calling {
            dropped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }
    fn lookup() -> Value {
        json!([{"type": "function", "function": {"name": "lookup", "description": "Find it",
            "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}}}])
    }

    #[tokio::test]
    async fn calls_and_tool_messages_are_carried_both_ways() {
        let mut input = prompt();
        input["tools"] = lookup();
        let (status, body) = request(calling(), "/v1/chat/completions", Some(input)).await;
        assert_eq!(status, StatusCode::OK);
        let choice = &body["choices"][0];
        assert_eq!(choice["finish_reason"], "tool_calls");
        let call = &choice["message"]["tool_calls"][0];
        assert_eq!(call["function"]["name"], "lookup");
        assert_eq!(call["function"]["arguments"], r#"{"path":"/"}"#);
        assert!(call.get("index").is_none());

        // The answer goes back: an assistant message with no text and a call, and
        // the tool's reply to it.
        let mut input = prompt();
        input["messages"] = json!([
            {"role": "user", "content": "hello"},
            {"role": "assistant", "content": null, "tool_calls": [{"id": "call_1", "type": "function",
                "function": {"name": "lookup", "arguments": "{\"path\":\"/\"}"}}]},
            {"role": "tool", "tool_call_id": "call_1", "content": "found"}
        ]);
        let (status, _) = request(calling(), "/v1/chat/completions", Some(input)).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn malformed_calls_and_tools_are_refused() {
        let call = |arguments: &str| json!([{"id": "c", "type": "function", "function": {"name": "lookup", "arguments": arguments}}]);
        let cases = [
            json!({"messages": [{"role": "tool", "content": "x"}]}),
            json!({"messages": [{"role": "user", "content": "x", "tool_call_id": "c"}]}),
            json!({"messages": [{"role": "user", "content": "x", "tool_calls": call("{}")}]}),
            json!({"messages": [{"role": "assistant", "content": "", "tool_calls": call("[1]")}]}),
            json!({"messages": [{"role": "assistant", "content": "", "tool_calls": call("not json")}]}),
            json!({"tools": [{"type": "function", "function": {"name": "has space"}}]}),
            json!({"tools": [{"type": "retrieval", "function": {"name": "x"}}]}),
            json!({"tools": [{"type": "function", "function": {"name": "x", "parameters": []}}]}),
        ];
        for case in cases {
            let mut input = prompt();
            for (key, value) in case.as_object().unwrap() {
                input[key] = value.clone();
            }
            let (status, body) = request(calling(), "/v1/chat/completions", Some(input)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{case} gave {body}");
        }
    }

    async fn events(backend: Calling, input: Value) -> Vec<Value> {
        let response = router(Arc::new(backend))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/chat/completions")
                    .header("host", "127.0.0.1:8080")
                    .header("content-type", "application/json")
                    .body(Body::from(input.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/event-stream"
        );
        let body = to_bytes(response.into_body(), MAX_OUTPUT_BYTES)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
        text.split("\n\n")
            .filter_map(|event| event.strip_prefix("data: "))
            .filter(|data| *data != "[DONE]")
            .map(|data| serde_json::from_str(data).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn a_reply_streams_words_then_calls_then_its_end() {
        let mut input = prompt();
        input["stream"] = json!(true);
        input["tools"] = lookup();
        let all = events(calling(), input).await;
        let deltas: Vec<&Value> = all.iter().map(|e| &e["choices"][0]["delta"]).collect();
        assert_eq!(deltas[0]["role"], "assistant");
        let words: String = deltas
            .iter()
            .filter_map(|d| d["content"].as_str())
            .collect();
        assert_eq!(words, "Hello", "streamed once, not again at the end");
        let call = deltas
            .iter()
            .find(|d| d.get("tool_calls").is_some())
            .unwrap();
        assert_eq!(call["tool_calls"][0]["index"], 0);
        assert_eq!(call["tool_calls"][0]["function"]["name"], "lookup");
        let last = &all.last().unwrap()["choices"][0];
        assert_eq!(last["finish_reason"], "tool_calls");

        // A provider that does not stream still gives its words.
        let mut input = prompt();
        input["stream"] = json!(true);
        let all = events(calling(), input).await;
        assert_eq!(all.last().unwrap()["choices"][0]["finish_reason"], "stop");
    }

    #[tokio::test]
    async fn a_client_that_goes_away_stops_the_provider() {
        let backend = calling();
        let dropped = backend.dropped.clone();
        let mut input = prompt();
        input["messages"] = json!([{"role": "user", "content": "wait"}]);
        input["stream"] = json!(true);
        let response = router(Arc::new(backend))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/chat/completions")
                    .header("host", "127.0.0.1:8080")
                    .header("content-type", "application/json")
                    .body(Body::from(input.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert!(!dropped.load(Ordering::SeqCst), "it is still working");
        drop(response);
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert!(dropped.load(Ordering::SeqCst), "its work was dropped");
    }

    #[test]
    fn listener_is_local_and_stops_on_drop() {
        use std::io::{ErrorKind, Read};
        assert!(Server::start("0.0.0.0:0".parse().unwrap(), Arc::new(Unavailable)).is_err());
        let backend = Arc::new(Unavailable);
        let server = Server::start("127.0.0.1:0".parse().unwrap(), backend.clone()).unwrap();
        let address = server.address;
        let response = ureq::get(&format!("http://{address}/v1/models"))
            .call()
            .unwrap();
        assert_eq!(response.status(), 200);
        let mut connection = std::net::TcpStream::connect(address).unwrap();
        connection
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        drop(server);
        // Drop joins the worker and releases its router before returning.
        assert_eq!(Arc::strong_count(&backend), 1);
        // Check an existing connection rather than a port another test may reuse.
        match connection.read(&mut [0]) {
            Ok(0) => {}
            Err(error) if error.kind() == ErrorKind::ConnectionReset => {}
            other => panic!("the stopped server retained its connection: {other:?}"),
        }
    }
}
