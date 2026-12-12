//! ローカル Loopback 限定ポートフォワード (`127.0.0.1:0 -> remote_host:remote_port`)。
//!
//! - 外部ネットワークインタフェース（`0.0.0.0` 等）へは一切バインドせず、常に `127.0.0.1:0` を使用する。
//! - 親リースの `CancellationToken` から派生した子トークンでライフサイクルを管理するため、
//!   `LoopbackForwardHandle` の `close()` / `Drop`、または `on_fence_invalidated` 発火の
//!   いずれでも即座に `TcpListener` を閉じて進行中ストリームを遮断する。

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;

use nexum_contracts::ErrorCode;
use nexum_core::driver::DriverError;
use nexum_core::lease::LoopbackForwardHandle;
use russh::client;
use tokio::io::copy_bidirectional;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::transport::NexumSshHandler;

/// 確立済み SSH セッション上で `127.0.0.1:0 -> remote_host:remote_port` の Loopback フォワードを開始する。
pub async fn spawn_loopback_forward(
    ssh_handle: Arc<client::Handle<NexumSshHandler>>,
    remote_host: String,
    remote_port: u16,
    lease_cancel: CancellationToken,
) -> Result<LoopbackForwardHandle, DriverError> {
    if lease_cancel.is_cancelled() {
        return Err(DriverError::Coded {
            code: ErrorCode::LeaseFencingRejected,
            message: "port forward aborted: lease fence invalidated".to_owned(),
        });
    }

    if remote_host.trim().is_empty() || remote_port == 0 {
        return Err(DriverError::Coded {
            code: ErrorCode::InvalidParams,
            message: "remote_host must be non-empty and remote_port must be 1..=65535".to_owned(),
        });
    }

    // 厳密に Loopback (127.0.0.1:0) のみにバインドする。
    let bind_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    let listener = TcpListener::bind(bind_addr)
        .await
        .map_err(|err| DriverError::Coded {
            code: ErrorCode::RemoteConnectionFailed,
            message: format!("failed to bind loopback port forward listener: {err}"),
        })?;
    if lease_cancel.is_cancelled() {
        drop(listener);
        return Err(DriverError::Coded {
            code: ErrorCode::LeaseFencingRejected,
            message: "port forward aborted: lease fence invalidated".to_owned(),
        });
    }
    let local_addr = listener.local_addr().map_err(|err| DriverError::Coded {
        code: ErrorCode::RemoteConnectionFailed,
        message: format!("failed to read loopback listener address: {err}"),
    })?;
    debug_assert!(local_addr.ip().is_loopback());

    let forward_cancel = lease_cancel.child_token();
    let cancel_for_loop = forward_cancel.clone();
    let cancel_for_close = forward_cancel.clone();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = cancel_for_loop.cancelled() => {
                    break;
                }
                accepted = listener.accept() => {
                    let Ok((mut inbound, peer_addr)) = accepted else {
                        break;
                    };
                    let _ = inbound.set_nodelay(true);
                    let handle = Arc::clone(&ssh_handle);
                    let target_host = remote_host.clone();
                    let conn_cancel = cancel_for_loop.clone();

                    tokio::spawn(async move {
                        let channel_res = tokio::select! {
                            biased;
                            _ = conn_cancel.cancelled() => return,
                            res = handle.channel_open_direct_tcpip(
                                target_host,
                                u32::from(remote_port),
                                peer_addr.ip().to_string(),
                                u32::from(peer_addr.port()),
                            ) => res,
                        };

                        let Ok(channel) = channel_res else {
                            return;
                        };
                        let mut outbound = channel.into_stream();
                        tokio::select! {
                            biased;
                            _ = conn_cancel.cancelled() => {}
                            _ = copy_bidirectional(&mut inbound, &mut outbound) => {}
                        }
                    });
                }
            }
        }
        // `listener` を明示的にドロップし、以降の新規 TCP 接続を即座に拒否する。
        drop(listener);
    });

    Ok(LoopbackForwardHandle::new(
        local_addr,
        Some(Box::new(move || {
            cancel_for_close.cancel();
        })),
    ))
}
