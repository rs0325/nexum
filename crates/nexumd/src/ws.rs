//! WebSocket エンドポイント（イベントストリーム `GET /ws` とバイナリ PTY `GET /ws/pty/{pty_id}`）。

use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use nexum_contracts::{DaemonEvent, PtyWsClientControl, PtyWsServerControl, WsServerEnvelope};
use nexum_core::id::unix_time_ms;
use nexum_drivers::pty::{PTY_MAX_WRITE_BYTES, PtyAttachment, PtyError};
use serde::Deserialize;
use tokio::sync::{broadcast, watch};

use crate::auth::{RemoteSessionGuard, WsAuthContext};
use crate::{AppState, MIN_HEARTBEAT_INTERVAL, ShutdownMode, auth};

const REPLAY_CATCHUP_BATCH: u32 = 500;
const MAX_CATCHUP_BATCHES: usize = 200;
const WS_CLOSE_CODE_DEVICE_REVOKED: u16 = 4401;
const WS_CLOSE_REASON_DEVICE_REVOKED: &str = "device_revoked";

#[derive(Debug, Deserialize)]
pub(crate) struct WsQuery {
    token: Option<String>,
    last_seq_id: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct PtyWsQuery {
    token: Option<String>,
}

/// `GET /ws` 欠損ゼロ再送対応イベントストリーム。
pub(crate) async fn handle_ws(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    query: Result<Query<WsQuery>, axum::extract::rejection::QueryRejection>,
    ws: WebSocketUpgrade,
) -> Response {
    let query_token = query.as_ref().ok().and_then(|q| q.0.token.as_deref());
    let auth_ctx =
        match auth::authenticate_ws_upgrade(&state, Some(peer_addr), &headers, query_token).await {
            Ok(ctx) => ctx,
            Err(status) => return status.into_response(),
        };

    let Ok(Query(parsed_query)) = query else {
        return StatusCode::BAD_REQUEST.into_response();
    };

    // SQLite リプレイ検索より前に broadcast を購読し、欠損ゼロ境界を確立する。
    let broadcast_rx = state.events.subscribe();
    let last_seq_id = parsed_query.last_seq_id;

    let (remote_guard, revoke_rx) = match auth_ctx {
        WsAuthContext::Loopback => (None, None),
        WsAuthContext::RemotePasskey { guard, revoke_rx } => (Some(guard), Some(revoke_rx)),
    };

    ws.on_upgrade(move |socket| {
        handle_ws_connection(
            socket,
            state,
            broadcast_rx,
            last_seq_id,
            remote_guard,
            revoke_rx,
        )
    })
}

async fn handle_ws_connection(
    mut socket: WebSocket,
    state: Arc<AppState>,
    mut broadcast_rx: broadcast::Receiver<WsServerEnvelope>,
    last_seq_id: Option<u64>,
    _remote_guard: Option<RemoteSessionGuard>,
    mut revoke_rx: Option<watch::Receiver<bool>>,
) {
    let mut shutdown_rx = state.shutdown_tx.subscribe();
    if is_revoked(&revoke_rx) {
        let _ = send_revoked_close(&mut socket).await;
        return;
    }
    if shutdown_rx.borrow().is_some() {
        let _ = socket.send(Message::Close(None)).await;
        return;
    }

    let watermark = state.orchestrator.current_seq_id();
    let connected = WsServerEnvelope {
        seq_id: 0,
        timestamp_ms: unix_time_ms(),
        event: DaemonEvent::Connected {
            server_version: state.version.clone(),
            current_seq_id: watermark,
        },
    };
    if send_envelope(&mut socket, &connected).await.is_err() {
        return;
    }

    if let Some(last_seq) = last_seq_id
        && last_seq > 0
        && last_seq <= watermark
    {
        let mut cursor = last_seq;
        let mut replayed_count = 0u64;

        while cursor < watermark {
            if is_revoked(&revoke_rx) {
                let _ = send_revoked_close(&mut socket).await;
                return;
            }
            if shutdown_rx.borrow().is_some() {
                let _ = socket.send(Message::Close(None)).await;
                return;
            }

            let batch = match state
                .storage
                .list_ws_replay_envelopes_after(cursor, REPLAY_CATCHUP_BATCH)
                .await
            {
                Ok(list) => list,
                Err(_) => {
                    let _ = socket.send(Message::Close(None)).await;
                    return;
                }
            };
            let batch_len = batch.len();
            if batch_len == 0 {
                break;
            }

            let mut reached_watermark = false;
            for env in batch {
                if env.seq_id > watermark {
                    reached_watermark = true;
                    break;
                }
                if env.seq_id <= cursor {
                    continue;
                }
                if is_revoked(&revoke_rx) {
                    let _ = send_revoked_close(&mut socket).await;
                    return;
                }
                if shutdown_rx.borrow().is_some() {
                    let _ = socket.send(Message::Close(None)).await;
                    return;
                }
                if send_envelope(&mut socket, &env).await.is_err() {
                    return;
                }
                cursor = env.seq_id;
                replayed_count += 1;
            }

            if reached_watermark || batch_len < REPLAY_CATCHUP_BATCH as usize {
                break;
            }
        }

        if is_revoked(&revoke_rx) {
            let _ = send_revoked_close(&mut socket).await;
            return;
        }
        if shutdown_rx.borrow().is_some() {
            let _ = socket.send(Message::Close(None)).await;
            return;
        }

        let completed = WsServerEnvelope {
            seq_id: 0,
            timestamp_ms: unix_time_ms(),
            event: DaemonEvent::ReplayCompleted {
                replayed_count,
                up_to_seq_id: watermark,
            },
        };
        if send_envelope(&mut socket, &completed).await.is_err() {
            return;
        }
    }

    let mut last_sent_seq_id = watermark;
    let interval_duration = state.heartbeat_interval.max(MIN_HEARTBEAT_INTERVAL);
    let mut interval = tokio::time::interval(interval_duration);
    interval.tick().await;

    loop {
        tokio::select! {
            biased;
            revoked = wait_revoked(&mut revoke_rx) => {
                if revoked {
                    let _ = send_revoked_close(&mut socket).await;
                    break;
                }
            }
            changed = shutdown_rx.changed() => {
                if changed.is_err() || shutdown_rx.borrow().is_some() {
                    let _ = socket.send(Message::Close(None)).await;
                    break;
                }
            }
            recv = broadcast_rx.recv() => {
                match recv {
                    Ok(env) => {
                        if env.seq_id <= last_sent_seq_id {
                            continue;
                        }
                        if send_envelope(&mut socket, &env).await.is_err() {
                            break;
                        }
                        last_sent_seq_id = env.seq_id;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        // broadcast 遅延時は切断せず SQLite 再送ログから全欠損分を追いつく。
                        if catchup_from_storage(
                            &mut socket,
                            &state,
                            &mut last_sent_seq_id,
                            &shutdown_rx,
                            &revoke_rx,
                        )
                        .await
                        .is_err()
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = interval.tick() => {
                let hb = WsServerEnvelope {
                    seq_id: 0,
                    timestamp_ms: unix_time_ms(),
                    event: DaemonEvent::Heartbeat {
                        uptime_ms: state.uptime_ms(),
                    },
                };
                if send_envelope(&mut socket, &hb).await.is_err() {
                    break;
                }
            }
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

async fn catchup_from_storage(
    socket: &mut WebSocket,
    state: &Arc<AppState>,
    last_sent_seq_id: &mut u64,
    shutdown_rx: &watch::Receiver<Option<ShutdownMode>>,
    revoke_rx: &Option<watch::Receiver<bool>>,
) -> Result<(), ()> {
    let target_seq_id = state.orchestrator.current_seq_id();
    for _ in 0..MAX_CATCHUP_BATCHES {
        if is_revoked(revoke_rx) {
            let _ = send_revoked_close(socket).await;
            return Err(());
        }
        if shutdown_rx.borrow().is_some() {
            let _ = socket.send(Message::Close(None)).await;
            return Err(());
        }
        let batch = state
            .storage
            .list_ws_replay_envelopes_after(*last_sent_seq_id, REPLAY_CATCHUP_BATCH)
            .await
            .map_err(|_| ())?;
        let batch_len = batch.len();
        if batch_len == 0 {
            break;
        }
        for env in batch {
            if is_revoked(revoke_rx) {
                let _ = send_revoked_close(socket).await;
                return Err(());
            }
            if shutdown_rx.borrow().is_some() {
                let _ = socket.send(Message::Close(None)).await;
                return Err(());
            }
            if env.seq_id <= *last_sent_seq_id {
                continue;
            }
            send_envelope(socket, &env).await?;
            *last_sent_seq_id = env.seq_id;
        }
        if *last_sent_seq_id >= target_seq_id || batch_len < REPLAY_CATCHUP_BATCH as usize {
            break;
        }
    }
    Ok(())
}

/// `GET /ws/pty/{pty_id}` バイナリ PTY ストリーム。
pub(crate) async fn handle_pty_ws(
    State(state): State<Arc<AppState>>,
    AxumPath(pty_id): AxumPath<String>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    query: Result<Query<PtyWsQuery>, axum::extract::rejection::QueryRejection>,
    ws: WebSocketUpgrade,
) -> Response {
    // 1. 二層認証検証（pty_id 存在判定より必ず先に実行し、未認証プローブを防ぐ）
    let query_token = query.as_ref().ok().and_then(|q| q.0.token.as_deref());
    let auth_ctx =
        match auth::authenticate_ws_upgrade(&state, Some(peer_addr), &headers, query_token).await {
            Ok(ctx) => ctx,
            Err(status) => return status.into_response(),
        };

    if query.is_err() {
        return StatusCode::BAD_REQUEST.into_response();
    }

    // 2. PTY アタッチ（スクロールバック + broadcast 購読を原子取得）
    let attachment = match state.pty_manager.attach(&pty_id) {
        Ok(att) => att,
        Err(PtyError::NotFound(_)) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    let (remote_guard, revoke_rx) = match auth_ctx {
        WsAuthContext::Loopback => (None, None),
        WsAuthContext::RemotePasskey { guard, revoke_rx } => (Some(guard), Some(revoke_rx)),
    };

    ws.on_upgrade(move |socket| {
        handle_pty_ws_connection(socket, state, pty_id, attachment, remote_guard, revoke_rx)
    })
}

async fn handle_pty_ws_connection(
    mut socket: WebSocket,
    state: Arc<AppState>,
    pty_id: String,
    mut attachment: PtyAttachment,
    _remote_guard: Option<RemoteSessionGuard>,
    mut revoke_rx: Option<watch::Receiver<bool>>,
) {
    let mut shutdown_rx = state.shutdown_tx.subscribe();
    if is_revoked(&revoke_rx) {
        let _ = send_revoked_close(&mut socket).await;
        return;
    }
    if shutdown_rx.borrow().is_some() {
        let _ = socket.send(Message::Close(None)).await;
        return;
    }

    // 先頭 Binary フレームとして 64 KiB スクロールバックスナップショットを送信
    if !attachment.scrollback.is_empty()
        && socket
            .send(Message::Binary(attachment.scrollback))
            .await
            .is_err()
    {
        return;
    }

    // 接続時点で既に PTY 終了済みなら Exited 制御フレームを送って閉じる
    let already_exited = *attachment.exit_rx.borrow();
    if let Some(exit_code) = already_exited {
        let _ = send_pty_exited(&mut socket, exit_code).await;
        let _ = socket.send(Message::Close(None)).await;
        return;
    }

    loop {
        tokio::select! {
            biased;
            revoked = wait_revoked(&mut revoke_rx) => {
                if revoked {
                    let _ = send_revoked_close(&mut socket).await;
                    break;
                }
            }
            changed = shutdown_rx.changed() => {
                if changed.is_err() || shutdown_rx.borrow().is_some() {
                    let _ = socket.send(Message::Close(None)).await;
                    break;
                }
            }
            output = attachment.output_rx.recv() => {
                match output {
                    Ok(bytes) => {
                        if !bytes.is_empty() && socket.send(Message::Binary(bytes)).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        // 出力遅延時は接続を切らず最新チャンクの配信を継続する
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        let exit_code = (*attachment.exit_rx.borrow()).flatten();
                        let _ = send_pty_exited(&mut socket, exit_code).await;
                        let _ = socket.send(Message::Close(None)).await;
                        break;
                    }
                }
            }
            exit_changed = attachment.exit_rx.changed() => {
                if exit_changed.is_err() || attachment.exit_rx.borrow().is_some() {
                    loop {
                        match attachment.output_rx.try_recv() {
                            Ok(bytes) => {
                                if !bytes.is_empty()
                                    && socket.send(Message::Binary(bytes)).await.is_err()
                                {
                                    return;
                                }
                            }
                            Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                            Err(_) => break,
                        }
                    }
                    let exit_code = (*attachment.exit_rx.borrow()).flatten();
                    let _ = send_pty_exited(&mut socket, exit_code).await;
                    let _ = socket.send(Message::Close(None)).await;
                    break;
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Binary(data))) => {
                        if data.len() > PTY_MAX_WRITE_BYTES {
                            let _ = socket.send(Message::Close(None)).await;
                            break;
                        }
                        if !data.is_empty() {
                            let _ = state.pty_manager.write_input(&pty_id, &data).await;
                        }
                    }
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(PtyWsClientControl::Resize { cols, rows }) =
                            serde_json::from_str::<PtyWsClientControl>(&text)
                            && let Ok(updated) = state.pty_manager.resize(&pty_id, cols, rows).await
                        {
                            let _ = state
                                .events
                                .publish_daemon_event(None, DaemonEvent::PtyUpdated { pty: updated })
                                .await;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

fn is_revoked(revoke_rx: &Option<watch::Receiver<bool>>) -> bool {
    revoke_rx.as_ref().is_some_and(|rx| *rx.borrow())
}

async fn wait_revoked(revoke_rx: &mut Option<watch::Receiver<bool>>) -> bool {
    match revoke_rx {
        Some(rx) => {
            if *rx.borrow() {
                return true;
            }
            loop {
                if rx.changed().await.is_err() {
                    return true;
                }
                if *rx.borrow() {
                    return true;
                }
            }
        }
        None => std::future::pending().await,
    }
}

async fn send_revoked_close(socket: &mut WebSocket) -> Result<(), ()> {
    socket
        .send(Message::Close(Some(CloseFrame {
            code: WS_CLOSE_CODE_DEVICE_REVOKED,
            reason: WS_CLOSE_REASON_DEVICE_REVOKED.into(),
        })))
        .await
        .map_err(|_| ())
}

async fn send_envelope(socket: &mut WebSocket, env: &WsServerEnvelope) -> Result<(), ()> {
    let text = serde_json::to_string(env).map_err(|_| ())?;
    socket
        .send(Message::Text(text.into()))
        .await
        .map_err(|_| ())
}

async fn send_pty_exited(socket: &mut WebSocket, exit_code: Option<i32>) -> Result<(), ()> {
    let payload =
        serde_json::to_string(&PtyWsServerControl::Exited { exit_code }).map_err(|_| ())?;
    socket
        .send(Message::Text(payload.into()))
        .await
        .map_err(|_| ())
}
