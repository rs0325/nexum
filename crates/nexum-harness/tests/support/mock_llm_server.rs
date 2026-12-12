//! インプロセス OpenAI 互換 HTTP モック LLM SSE サーバー（決定論的 CI テスト専用）。
//!
//! `127.0.0.1:0`（エフェメラルポート）に起動し、`POST /v1/chat/completions` のリクエスト履歴を
//! メモリ記録しながら、事前登録シナリオに従って思考・テキスト・ツール呼び出し・usage の
//! SSE ストリームを決定論的に返却する。

#![allow(dead_code)]

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::post;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

/// モックサーバーが受信した 1 リクエストの記録。
#[derive(Debug, Clone)]
pub struct RecordedLlmRequest {
    pub authorization: Option<String>,
    pub model: Option<String>,
    pub messages: Value,
    pub tools: Option<Value>,
    pub raw_body: Value,
}

/// 1 つのモックツール呼び出し定義（引数を複数チャンクへ分割配信可能）。
#[derive(Debug, Clone)]
pub struct MockToolCall {
    pub id: String,
    pub name: String,
    pub argument_chunks: Vec<String>,
}

/// モック SSE 応答の 1 ターン分シナリオ。
#[derive(Debug, Clone, Default)]
pub struct MockSseTurn {
    pub reasoning_chunks: Vec<String>,
    pub text_chunks: Vec<String>,
    pub tool_calls: Vec<MockToolCall>,
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
}

#[derive(Default)]
struct ServerState {
    turns: VecDeque<MockSseTurn>,
    error_responses: VecDeque<(StatusCode, String)>,
    requests: Vec<RecordedLlmRequest>,
}

/// 起動済みモック LLM SSE サーバーハンドル（Drop 時に自動停止）。
pub struct MockLlmServer {
    addr: SocketAddr,
    state: Arc<Mutex<ServerState>>,
    handle: JoinHandle<()>,
}

impl MockLlmServer {
    /// シナリオキューを指定して `127.0.0.1:0` にモック SSE サーバーを起動する。
    pub async fn start(turns: Vec<MockSseTurn>) -> Self {
        let state = Arc::new(Mutex::new(ServerState {
            turns: turns.into_iter().collect(),
            error_responses: VecDeque::new(),
            requests: Vec::new(),
        }));

        let app = Router::new()
            .route("/v1/chat/completions", post(handle_chat_completions))
            .with_state(Arc::clone(&state));

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock llm server on loopback");
        let addr = listener.local_addr().expect("mock server local_addr");

        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        Self {
            addr,
            state,
            handle,
        }
    }

    /// OpenAI 互換ベース URL (`http://127.0.0.1:<port>/v1`) を返す。
    pub fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    /// これまでに受信した全リクエスト履歴のクローンを返す。
    pub async fn recorded_requests(&self) -> Vec<RecordedLlmRequest> {
        self.state.lock().await.requests.clone()
    }

    /// 追加の応答シナリオをキュー末尾へ積む。
    pub async fn push_turn(&self, turn: MockSseTurn) {
        self.state.lock().await.turns.push_back(turn);
    }

    /// 次のリクエストで返却する HTTP エラー応答を積む。
    ///
    /// 本文中の `{authorization}` は受信した `Authorization` ヘッダ値へ置換される。
    pub async fn push_error_response(&self, status: StatusCode, body_template: impl Into<String>) {
        self.state
            .lock()
            .await
            .error_responses
            .push_back((status, body_template.into()));
    }
}

impl Drop for MockLlmServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn handle_chat_completions(
    State(state): State<Arc<Mutex<ServerState>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let model = body.get("model").and_then(Value::as_str).map(str::to_owned);
    let messages = body.get("messages").cloned().unwrap_or(Value::Null);
    let tools = body.get("tools").cloned();

    let (error_resp, turn) = {
        let mut guard = state.lock().await;
        guard.requests.push(RecordedLlmRequest {
            authorization: authorization.clone(),
            model: model.clone(),
            messages,
            tools,
            raw_body: body,
        });
        if let Some(err) = guard.error_responses.pop_front() {
            (Some(err), None)
        } else {
            (None, Some(guard.turns.pop_front().unwrap_or_default()))
        }
    };

    if let Some((status, body_template)) = error_resp {
        let auth_val = authorization.as_deref().unwrap_or("");
        let rendered = body_template.replace("{authorization}", auth_val);
        let mut response = Response::new(Body::from(rendered));
        *response.status_mut() = status;
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        return response;
    }

    let turn = turn.unwrap_or_default();

    let model_name = model.unwrap_or_else(|| "mock-model".to_owned());
    let sse_payload = render_sse_stream(&model_name, &turn);

    let mut response = Response::new(Body::from(sse_payload));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

fn render_sse_stream(model: &str, turn: &MockSseTurn) -> String {
    let mut out = String::new();

    for chunk in &turn.reasoning_chunks {
        let frame = json!({
            "id": "chatcmpl-mock",
            "object": "chat.completion.chunk",
            "created": 1700000000,
            "model": model,
            "choices": [{
                "index": 0,
                "delta": { "reasoning_content": chunk },
                "finish_reason": Value::Null
            }]
        });
        out.push_str(&format!("data: {frame}\n\n"));
    }

    for chunk in &turn.text_chunks {
        let frame = json!({
            "id": "chatcmpl-mock",
            "object": "chat.completion.chunk",
            "created": 1700000000,
            "model": model,
            "choices": [{
                "index": 0,
                "delta": { "content": chunk },
                "finish_reason": Value::Null
            }]
        });
        out.push_str(&format!("data: {frame}\n\n"));
    }

    for (idx, call) in turn.tool_calls.iter().enumerate() {
        let chunks: Vec<&str> = if call.argument_chunks.is_empty() {
            vec!["{}"]
        } else {
            call.argument_chunks.iter().map(String::as_str).collect()
        };

        for (chunk_idx, arg_part) in chunks.iter().enumerate() {
            let tc_delta = if chunk_idx == 0 {
                json!({
                    "index": idx,
                    "id": call.id,
                    "type": "function",
                    "function": {
                        "name": call.name,
                        "arguments": arg_part
                    }
                })
            } else {
                json!({
                    "index": idx,
                    "function": {
                        "arguments": arg_part
                    }
                })
            };

            let frame = json!({
                "id": "chatcmpl-mock",
                "object": "chat.completion.chunk",
                "created": 1700000000,
                "model": model,
                "choices": [{
                    "index": 0,
                    "delta": { "tool_calls": [tc_delta] },
                    "finish_reason": Value::Null
                }]
            });
            out.push_str(&format!("data: {frame}\n\n"));
        }
    }

    let finish_reason = if turn.tool_calls.is_empty() {
        "stop"
    } else {
        "tool_calls"
    };
    let finish_frame = json!({
        "id": "chatcmpl-mock",
        "object": "chat.completion.chunk",
        "created": 1700000000,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": finish_reason
        }]
    });
    out.push_str(&format!("data: {finish_frame}\n\n"));

    if turn.prompt_tokens > 0 || turn.completion_tokens > 0 {
        let usage_frame = json!({
            "id": "chatcmpl-mock",
            "object": "chat.completion.chunk",
            "created": 1700000000,
            "model": model,
            "choices": [],
            "usage": {
                "prompt_tokens": turn.prompt_tokens,
                "completion_tokens": turn.completion_tokens,
                "total_tokens": turn.prompt_tokens + turn.completion_tokens
            }
        });
        out.push_str(&format!("data: {usage_frame}\n\n"));
    }

    out.push_str("data: [DONE]\n\n");
    out
}
