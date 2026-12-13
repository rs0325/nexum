#![forbid(unsafe_code)]

use std::collections::BTreeSet;

use nexum_contracts::NormalizedAgentEvent;
use nexum_worker::{
    FrameCodec, IpcListener, IpcStream, MAX_FRAME_LEN, ProtocolHandshakeAuth,
    ProtocolHandshakeChallenge, ProtocolHandshakeWelcome, SequencedRingBuffer,
    WORKER_MIN_COMPATIBLE_VERSION, WORKER_PROTOCOL_VERSION, WorkerError, WorkerSessionEvent,
    WorkerToken, compute_server_proof, decode_pty_chunk, encode_pty_chunk, generate_nonce_hex,
    negotiate_protocol_version, perform_client_handshake, perform_client_handshake_with_versions,
    perform_server_handshake, perform_server_handshake_with_versions,
};
use tokio::io::AsyncWriteExt;

fn text_delta_event(text: &str) -> WorkerSessionEvent {
    WorkerSessionEvent::Normalized {
        event: NormalizedAgentEvent::TextDelta {
            turn_id: "turn_1".to_owned(),
            delta: text.to_owned(),
        },
    }
}

#[test]
fn sequenced_ring_bufferは単調増加_バックプレッシャ_ack解放_再送を満たす() {
    // 件数上限 3 件のリングバッファで無欠損バックプレッシャを検証する。
    let mut ring = SequencedRingBuffer::with_limits(3, 1024 * 1024);
    assert!(!ring.is_full());
    assert!(!ring.has_unacked());
    assert_eq!(ring.latest_seq(), 0);

    let e1 = ring.push(text_delta_event("a"));
    let e2 = ring.push(text_delta_event("b"));
    assert_eq!(e1.worker_seq, 1);
    assert_eq!(e2.worker_seq, 2);
    assert!(!ring.is_full());

    let e3 = ring.push(text_delta_event("c"));
    assert_eq!(e3.worker_seq, 3);
    assert!(ring.is_full());
    assert!(ring.has_unacked());
    assert_eq!(ring.len(), 3);

    // replay_after(1) は seq 2, 3 を昇順で返す。
    let replayed: Vec<u64> = ring.replay_after(1).map(|e| e.worker_seq).collect();
    assert_eq!(replayed, vec![2, 3]);

    // Ack(2) で seq 1, 2 が即時解放され、is_full() が解除される。
    let freed = ring.ack(2);
    assert_eq!(freed, 2);
    assert!(!ring.is_full());
    assert_eq!(ring.len(), 1);
    assert_eq!(ring.last_acked_seq(), 2);
    assert!(ring.has_unacked());

    // Ack(3) で全解放。
    assert_eq!(ring.ack(3), 1);
    assert!(ring.is_empty());
    assert!(!ring.has_unacked());
    assert_eq!(ring.total_bytes(), 0);

    // バイト上限によるバックプレッシャも検証する。
    let mut byte_ring = SequencedRingBuffer::with_limits(100, 128);
    byte_ring.push(text_delta_event(&"x".repeat(200)));
    assert!(byte_ring.is_full());
    byte_ring.ack(1);
    assert!(!byte_ring.is_full());
}

#[test]
fn ptyバイナリチャンクのエンコードとデコードが往復一致する() {
    let encoded = encode_pty_chunk(42, b"hello \x1b[32mpty\x1b[0m\r\n");
    let (seq, data) = decode_pty_chunk(&encoded).expect("decode");
    assert_eq!(seq, 42);
    assert_eq!(data, b"hello \x1b[32mpty\x1b[0m\r\n");

    assert!(decode_pty_chunk(&[1, 2, 3]).is_err());
}

#[test]
fn プロトコルバージョン交渉が前方互換と非互換拒否を正しく判定する() {
    assert_eq!(negotiate_protocol_version(1, 1, 1, 1).expect("v1-v1"), 1);
    assert_eq!(negotiate_protocol_version(2, 1, 1, 1).expect("v2-v1"), 1);
    assert_eq!(negotiate_protocol_version(1, 1, 2, 1).expect("v1-v2"), 1);
    assert_eq!(negotiate_protocol_version(3, 2, 2, 1).expect("v3-v2"), 2);

    assert!(negotiate_protocol_version(2, 2, 1, 1).is_err());
    assert!(negotiate_protocol_version(1, 1, 2, 2).is_err());
    assert!(negotiate_protocol_version(0, 0, 1, 1).is_err());
}

#[tokio::test]
async fn hmac相互認証ハンドシェイクは正当接続を受理し誤トークンと偽サーバーを拒否する() {
    let token = WorkerToken::generate().expect("token");
    let wrong_token = WorkerToken::generate().expect("wrong token");

    // 1. 正常な相互認証 + v1.3(ver=2, min=1) ⇄ v1.2(ver=1, min=1) 互換交渉
    let listener = IpcListener::bind_loopback_tcp().await.expect("bind");
    let transport = listener.transport();
    let token_srv = token.clone();
    let srv_task = tokio::spawn(async move {
        let mut stream = listener.accept().await.expect("accept");
        let caps: BTreeSet<String> = ["session.v1".to_owned()].into_iter().collect();
        perform_server_handshake_with_versions(
            &mut stream,
            &token_srv,
            "wrk_compat",
            1001,
            1,
            1,
            caps,
            |_ver, last_acked| (None, 10, last_acked + 1),
        )
        .await
    });

    let mut client_stream = IpcStream::connect(&transport).await.expect("connect");
    let client_res =
        perform_client_handshake_with_versions(&mut client_stream, &token, "wrk_compat", 5, 2, 1)
            .await
            .expect("client handshake");
    let srv_res = srv_task.await.expect("join").expect("server handshake");
    assert_eq!(client_res.selected_version, 1);
    assert_eq!(srv_res.selected_version, 1);
    assert_eq!(srv_res.last_acked_worker_seq, 5);
    assert_eq!(client_res.welcome.latest_worker_seq, 10);
    assert_eq!(client_res.welcome.replay_from_seq, 6);

    // 2. クライアント誤トークン → サーバーが AuthFailed で拒否
    let listener2 = IpcListener::bind_loopback_tcp().await.expect("bind2");
    let transport2 = listener2.transport();
    let token_srv2 = token.clone();
    let srv_task2 = tokio::spawn(async move {
        let mut stream = listener2.accept().await.expect("accept2");
        perform_server_handshake(
            &mut stream,
            &token_srv2,
            "wrk_auth",
            1002,
            BTreeSet::new(),
            |_, _| (None, 0, 1),
        )
        .await
    });

    let mut client_stream2 = IpcStream::connect(&transport2).await.expect("connect2");
    let client_err = perform_client_handshake(&mut client_stream2, &wrong_token, "wrk_auth", 0)
        .await
        .expect_err("must reject wrong client token");
    assert!(matches!(client_err, WorkerError::AuthFailed(_)));
    let srv_err = srv_task2
        .await
        .expect("join2")
        .expect_err("server must reject");
    assert!(matches!(srv_err, WorkerError::AuthFailed(_)));

    // 3. ポート再利用なりすまし偽サーバー（worker_id 不一致）→ クライアントが即座に拒否
    let listener3 = IpcListener::bind_loopback_tcp().await.expect("bind3");
    let transport3 = listener3.transport();
    let token_srv3 = token.clone();
    let srv_task3 = tokio::spawn(async move {
        let mut stream = listener3.accept().await.expect("accept3");
        let _ = perform_server_handshake(
            &mut stream,
            &token_srv3,
            "wrk_spoofed_other",
            9999,
            BTreeSet::new(),
            |_, _| (None, 0, 1),
        )
        .await;
    });

    let mut client_stream3 = IpcStream::connect(&transport3).await.expect("connect3");
    let spoof_err = perform_client_handshake(&mut client_stream3, &token, "wrk_expected", 0)
        .await
        .expect_err("must reject spoofed worker_id");
    assert!(matches!(spoof_err, WorkerError::AuthFailed(_)));
    let _ = srv_task3.await;
}

#[tokio::test]
async fn max_frame_len超過フレームと偽server_proofとselected_version不一致を拒否する() {
    // 1. MAX_FRAME_LEN 超過フレームは即座に Protocol エラーで拒否される。
    let listener = IpcListener::bind_loopback_tcp().await.expect("bind");
    let addr = match listener.transport() {
        nexum_worker::WorkerTransport::TcpLoopback { addr } => addr,
        other => panic!("expected tcp transport, got {other:?}"),
    };
    let srv = tokio::spawn(async move {
        let mut stream = listener.accept().await.expect("accept");
        stream.read_frame().await
    });

    let mut raw_client = tokio::net::TcpStream::connect(&addr)
        .await
        .expect("raw connect");
    let oversized = u32::try_from(MAX_FRAME_LEN + 1).expect("u32");
    let mut header = [0u8; 5];
    header[..4].copy_from_slice(&oversized.to_be_bytes());
    header[4] = FrameCodec::JsonControl.as_byte();
    raw_client.write_all(&header).await.expect("write header");
    let _ = raw_client.flush().await;

    let read_err = srv
        .await
        .expect("join")
        .expect_err("oversized frame must fail");
    assert!(matches!(read_err, WorkerError::Protocol(_)));

    // 2. 偽の server_proof は AuthFailed で拒否される。
    let token = WorkerToken::generate().expect("token");
    let listener2 = IpcListener::bind_loopback_tcp().await.expect("bind2");
    let transport2 = listener2.transport();
    let srv2 = tokio::spawn(async move {
        let mut stream = listener2.accept().await.expect("accept2");
        let server_nonce = generate_nonce_hex().expect("nonce");
        stream
            .write_json(&ProtocolHandshakeChallenge {
                protocol_version: WORKER_PROTOCOL_VERSION,
                min_compatible_version: WORKER_MIN_COMPATIBLE_VERSION,
                worker_id: "wrk_fake_proof".to_owned(),
                pid: 2001,
                server_nonce,
                capabilities: BTreeSet::new(),
            })
            .await
            .expect("write challenge");
        let auth: ProtocolHandshakeAuth = stream.read_json().await.expect("read auth");
        stream
            .write_json(&ProtocolHandshakeWelcome {
                selected_version: auth.selected_version,
                server_proof: "00".repeat(32),
                owner_snapshot: None,
                latest_worker_seq: 0,
                replay_from_seq: 1,
            })
            .await
            .expect("write welcome");
    });

    let mut client2 = IpcStream::connect(&transport2).await.expect("connect2");
    let err2 = perform_client_handshake(&mut client2, &token, "wrk_fake_proof", 0)
        .await
        .expect_err("fake server_proof must fail");
    assert!(matches!(err2, WorkerError::AuthFailed(_)));
    let _ = srv2.await;

    // 3. ServerWelcome の selected_version 不一致は Protocol エラーで拒否される。
    let listener3 = IpcListener::bind_loopback_tcp().await.expect("bind3");
    let transport3 = listener3.transport();
    let token3 = token.clone();
    let srv3 = tokio::spawn(async move {
        let mut stream = listener3.accept().await.expect("accept3");
        let server_nonce = generate_nonce_hex().expect("nonce");
        stream
            .write_json(&ProtocolHandshakeChallenge {
                protocol_version: WORKER_PROTOCOL_VERSION,
                min_compatible_version: WORKER_MIN_COMPATIBLE_VERSION,
                worker_id: "wrk_ver_mismatch".to_owned(),
                pid: 2002,
                server_nonce: server_nonce.clone(),
                capabilities: BTreeSet::new(),
            })
            .await
            .expect("write challenge");
        let auth: ProtocolHandshakeAuth = stream.read_json().await.expect("read auth");
        let valid_proof = compute_server_proof(
            &token3,
            "wrk_ver_mismatch",
            &auth.client_nonce,
            &server_nonce,
        );
        stream
            .write_json(&ProtocolHandshakeWelcome {
                selected_version: auth.selected_version + 1,
                server_proof: valid_proof,
                owner_snapshot: None,
                latest_worker_seq: 0,
                replay_from_seq: 1,
            })
            .await
            .expect("write welcome");
    });

    let mut client3 = IpcStream::connect(&transport3).await.expect("connect3");
    let err3 = perform_client_handshake(&mut client3, &token, "wrk_ver_mismatch", 0)
        .await
        .expect_err("selected_version mismatch must fail");
    assert!(matches!(err3, WorkerError::Protocol(_)));
    let _ = srv3.await;
}

#[cfg(unix)]
#[tokio::test]
async fn unixドメインソケット接続と長パス退避と権限制御とdrop時unlinkが機能する() {
    use std::os::unix::fs::PermissionsExt;

    use nexum_worker::WorkerTransport;
    use tempfile::TempDir;

    // 1. 通常パスでの UDS バインド・0o600 権限・接続往復・Drop 時 unlink
    let tmp = TempDir::new().expect("tempdir");
    let short_worker_dir = tmp.path().join("w1");
    std::fs::create_dir_all(&short_worker_dir).expect("create short worker dir");
    let listener = IpcListener::bind_unix(&short_worker_dir, "wrk_unix_short").expect("bind unix");
    let transport = listener.transport();
    let sock_path = match &transport {
        WorkerTransport::UnixSocket { socket_path } => socket_path.clone(),
        other => panic!("expected UnixSocket transport, got {other:?}"),
    };
    let sock_mode = std::fs::metadata(&sock_path)
        .expect("sock meta")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(sock_mode, 0o600);

    let accept_task = tokio::spawn(async move {
        let mut srv = listener.accept().await.expect("accept");
        let frame = srv.read_frame().await.expect("read").expect("frame");
        srv.write_frame(frame.codec, &frame.payload)
            .await
            .expect("echo");
        drop(listener);
    });

    let mut client = IpcStream::connect(&transport).await.expect("connect uds");
    client
        .write_frame(FrameCodec::JsonControl, br#"{"ping":true}"#)
        .await
        .expect("write uds");
    let echoed = client
        .read_frame()
        .await
        .expect("read echo")
        .expect("echo frame");
    assert_eq!(echoed.payload, br#"{"ping":true}"#);
    accept_task.await.expect("join accept");
    assert!(sock_path.symlink_metadata().is_err());

    // 2. 長パス（>96 バイト）の短パス退避・親ディレクトリ 0o700・ソケット 0o600・Drop 時 unlink
    let deep_dir = tmp
        .path()
        .join("a_very_long_directory_segment_for_sun_len_fallback_verification_0123456789")
        .join("nested_second_segment_0123456789abcdef");
    std::fs::create_dir_all(&deep_dir).expect("create deep dir");
    assert!(deep_dir.join("ipc.sock").as_os_str().len() > 96);

    let fallback_listener = IpcListener::bind_unix(
        &deep_dir,
        "wrk_very_long_worker_identifier_0123456789abcdef",
    )
    .expect("bind unix fallback");
    let fallback_transport = fallback_listener.transport();
    let fallback_path = match &fallback_transport {
        WorkerTransport::UnixSocket { socket_path } => socket_path.clone(),
        other => panic!("expected UnixSocket transport, got {other:?}"),
    };
    assert!(fallback_path.as_os_str().len() <= 96);

    let parent_dir = fallback_path.parent().expect("parent dir");
    let parent_mode = std::fs::metadata(parent_dir)
        .expect("parent meta")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(parent_mode, 0o700);
    let fallback_sock_mode = std::fs::metadata(&fallback_path)
        .expect("fallback sock meta")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(fallback_sock_mode, 0o600);

    let accept_fallback = tokio::spawn(async move {
        let _srv = fallback_listener.accept().await.expect("accept fallback");
        drop(fallback_listener);
    });
    let _client_fallback = IpcStream::connect(&fallback_transport)
        .await
        .expect("connect fallback uds");
    accept_fallback.await.expect("join fallback");
    assert!(fallback_path.symlink_metadata().is_err());
}
