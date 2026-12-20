//! PTY ワーカー実行ホスト (`PtyHost`)。
//!
//! `portable_pty::native_pty_system()` で単一ローカルシェルを起動・維持し、
//! 64 KiB `ScrollbackRingBuffer` への蓄積、`BinaryPtyChunk` (`[pty_seq: u64 BE][raw bytes]`) 配信、
//! `BinaryPtyInput` / `ResizePty` / `PrepareDetach` / `LingeringUnacked` を提供する。

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc as std_mpsc};
use std::thread;
use std::time::{Duration, Instant as StdInstant};

use bytes::Bytes;
use nexum_contracts::PtyInfo;
use nexum_core::id::unix_time_ms;
use nexum_core::security::{PLAN_CLI_STRIPPED_ENV_VARS, strip_windows_verbatim_prefix};
use nexum_drivers::pty::{
    PTY_MAX_WRITE_BYTES, ScrollbackRingBuffer, clamp_pty_size, resolve_pty_shell,
};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use crate::WorkerError;
use crate::metadata::WorkerToken;
use crate::protocol::{
    CommandResponse, FrameCodec, PtyAttachSnapshot, RawControlFrame, WorkerCommand,
};
use crate::session_host::{CommandParseResult, DEFAULT_LINGERING_TTL, parse_worker_command};
use crate::transport::{
    IpcFrame, IpcListener, IpcReadHalf, IpcWriteHalf, ServerHandshakeOutcome, encode_pty_chunk,
    perform_server_handshake,
};

const WRITER_QUEUE_CAPACITY: usize = 256;
const READ_BUFFER_BYTES: usize = 4096;
const READER_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);
const INBOUND_QUEUE_CAPACITY: usize = 256;
const OUTBOUND_QUEUE_CAPACITY: usize = 512;

/// `PtyHost` の動作設定。
#[derive(Debug, Clone)]
pub struct PtyHostConfig {
    pub worker_id: String,
    pub lingering_ttl: Duration,
}

impl PtyHostConfig {
    /// 既定設定で `PtyHostConfig` を生成する。
    pub fn new(worker_id: impl Into<String>) -> Self {
        Self {
            worker_id: worker_id.into(),
            lingering_ttl: DEFAULT_LINGERING_TTL,
        }
    }
}

/// PTY ワーカーの既定 capability 集合。
pub fn pty_worker_capabilities() -> BTreeSet<String> {
    ["pty.v1"].into_iter().map(str::to_owned).collect()
}

struct PtySharedState {
    info: Mutex<Option<PtyInfo>>,
    scrollback: Mutex<ScrollbackRingBuffer>,
    latest_pty_seq: AtomicU64,
    root_pid: AtomicU32,
    exited: AtomicBool,
    exit_code: Mutex<Option<i32>>,
}

impl PtySharedState {
    fn new() -> Self {
        Self {
            info: Mutex::new(None),
            scrollback: Mutex::new(ScrollbackRingBuffer::with_default_limit()),
            latest_pty_seq: AtomicU64::new(0),
            root_pid: AtomicU32::new(0),
            exited: AtomicBool::new(false),
            exit_code: Mutex::new(None),
        }
    }

    fn snapshot(&self) -> Option<PtyAttachSnapshot> {
        let info = self
            .info
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?;
        let scrollback = self
            .scrollback
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot()
            .to_vec();
        let pid = self.root_pid.load(Ordering::Acquire);
        let exited = self.exited.load(Ordering::Acquire);
        let exit_code = *self.exit_code.lock().unwrap_or_else(|e| e.into_inner());
        Some(PtyAttachSnapshot {
            info,
            worker_pid: std::process::id(),
            root_pid: (pid != 0).then_some(pid),
            scrollback,
            latest_pty_seq: self.latest_pty_seq.load(Ordering::Acquire),
            exited,
            exit_code,
        })
    }
}

enum WriterCmd {
    Write(Bytes),
    Shutdown,
}

struct RunningPty {
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    writer_tx: Mutex<Option<std_mpsc::SyncSender<WriterCmd>>>,
    killer: Mutex<Option<Box<dyn ChildKiller + Send + Sync>>>,
}

impl RunningPty {
    fn write_input(&self, data: &[u8]) -> Result<(), String> {
        if data.len() > PTY_MAX_WRITE_BYTES {
            return Err(format!(
                "PTY input size {} exceeds maximum {} bytes",
                data.len(),
                PTY_MAX_WRITE_BYTES
            ));
        }
        let guard = self.writer_tx.lock().unwrap_or_else(|e| e.into_inner());
        let Some(tx) = guard.as_ref() else {
            return Err("PTY writer is closed".to_owned());
        };
        tx.try_send(WriterCmd::Write(Bytes::copy_from_slice(data)))
            .map_err(|_| "PTY input queue is full or closed".to_owned())
    }

    fn resize(&self, cols: u16, rows: u16) -> Result<(u16, u16), String> {
        let (clamped_cols, clamped_rows) = clamp_pty_size(cols, rows);
        let guard = self.master.lock().unwrap_or_else(|e| e.into_inner());
        let Some(master) = guard.as_ref() else {
            return Err("PTY master is closed".to_owned());
        };
        master
            .resize(PtySize {
                rows: clamped_rows,
                cols: clamped_cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|err| err.to_string())?;
        Ok((clamped_cols, clamped_rows))
    }

    fn terminate(&self) {
        let mut killer = self.killer.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(ref mut k) = killer {
            let _ = k.kill();
        }
        drop(killer);
        self.release_io();
    }

    fn release_io(&self) {
        let writer_tx = self
            .writer_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(tx) = writer_tx {
            let _ = tx.try_send(WriterCmd::Shutdown);
            drop(tx);
        }
        let master = self.master.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(master);
    }
}

struct AuthenticatedPtyConn {
    read_half: IpcReadHalf,
    write_half: IpcWriteHalf,
    outcome: ServerHandshakeOutcome,
}

struct ActivePtyConn {
    inbound_rx: mpsc::Receiver<Result<IpcFrame, WorkerError>>,
    reader_task: tokio::task::JoinHandle<()>,
    outbound_tx: mpsc::Sender<IpcFrame>,
    writer_task: tokio::task::JoinHandle<()>,
}

impl ActivePtyConn {
    fn from_authenticated(conn: AuthenticatedPtyConn) -> Self {
        let (inbound_tx, inbound_rx) =
            mpsc::channel::<Result<IpcFrame, WorkerError>>(INBOUND_QUEUE_CAPACITY);
        let mut read_half = conn.read_half;
        let reader_task = tokio::spawn(async move {
            loop {
                match read_half.read_frame().await {
                    Ok(Some(frame)) => {
                        if inbound_tx.send(Ok(frame)).await.is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(err) => {
                        let _ = inbound_tx.send(Err(err)).await;
                        break;
                    }
                }
            }
        });

        let (outbound_tx, mut outbound_rx) = mpsc::channel::<IpcFrame>(OUTBOUND_QUEUE_CAPACITY);
        let mut write_half = conn.write_half;
        let writer_task = tokio::spawn(async move {
            while let Some(frame) = outbound_rx.recv().await {
                if write_half
                    .write_frame(frame.codec, &frame.payload)
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        Self {
            inbound_rx,
            reader_task,
            outbound_tx,
            writer_task,
        }
    }

    async fn send_frame(&self, codec: FrameCodec, payload: Vec<u8>) -> bool {
        self.outbound_tx
            .send(IpcFrame { codec, payload })
            .await
            .is_ok()
    }

    async fn send_json<T: serde::Serialize>(&self, value: &T) -> bool {
        let Ok(payload) = serde_json::to_vec(value) else {
            return false;
        };
        self.send_frame(FrameCodec::JsonControl, payload).await
    }

    fn close(self) {
        self.reader_task.abort();
        drop(self.inbound_rx);
        drop(self.outbound_tx);
        self.writer_task.abort();
    }

    async fn close_gracefully(self) {
        let Self {
            inbound_rx,
            reader_task,
            outbound_tx,
            mut writer_task,
        } = self;
        reader_task.abort();
        drop(inbound_rx);
        drop(outbound_tx);
        if tokio::time::timeout(Duration::from_secs(1), &mut writer_task)
            .await
            .is_err()
        {
            writer_task.abort();
        }
    }
}

/// PTY ワーカーホスト本体を実行する。
pub async fn run_pty_host(
    listener: IpcListener,
    token: WorkerToken,
    config: PtyHostConfig,
) -> Result<(), WorkerError> {
    let shared = Arc::new(PtySharedState::new());
    let latest_lifecycle_seq = Arc::new(AtomicU64::new(0));

    let (auth_tx, mut auth_rx) = mpsc::channel::<AuthenticatedPtyConn>(16);
    let accept_task = {
        let token = token.clone();
        let worker_id = config.worker_id.clone();
        let shared = Arc::clone(&shared);
        let latest_lifecycle_seq = Arc::clone(&latest_lifecycle_seq);
        tokio::spawn(async move {
            let pid = std::process::id();
            loop {
                let Ok(mut stream) = listener.accept().await else {
                    break;
                };
                let token = token.clone();
                let worker_id = worker_id.clone();
                let shared = Arc::clone(&shared);
                let latest_lifecycle_seq = Arc::clone(&latest_lifecycle_seq);
                let auth_tx = auth_tx.clone();
                tokio::spawn(async move {
                    let outcome = perform_server_handshake(
                        &mut stream,
                        &token,
                        &worker_id,
                        pid,
                        pty_worker_capabilities(),
                        |_selected_ver, last_acked| {
                            let snapshot =
                                shared.snapshot().and_then(|s| serde_json::to_value(s).ok());
                            let latest = latest_lifecycle_seq.load(Ordering::Acquire);
                            (snapshot, latest, last_acked.saturating_add(1))
                        },
                    )
                    .await;
                    if let Ok(outcome) = outcome {
                        let (read_half, write_half) = stream.into_split();
                        let _ = auth_tx
                            .send(AuthenticatedPtyConn {
                                read_half,
                                write_half,
                                outcome,
                            })
                            .await;
                    }
                });
            }
        })
    };

    let mut active_conn: Option<ActivePtyConn> = None;
    let mut running_pty: Option<RunningPty> = None;
    let mut chunk_rx: Option<mpsc::UnboundedReceiver<(u64, Bytes)>> = None;
    let mut exit_rx: Option<oneshot::Receiver<Option<i32>>> = None;

    let mut exited_worker_seq: Option<u64> = None;
    let mut last_acked_seq: u64 = 0;
    let mut lingering_deadline: Option<Instant> = None;

    loop {
        tokio::select! {
            Some(new_conn) = auth_rx.recv() => {
                if let Some(old) = active_conn.take() {
                    old.close();
                }
                let handshake_last_acked = new_conn.outcome.last_acked_worker_seq;
                if handshake_last_acked > last_acked_seq {
                    last_acked_seq = handshake_last_acked;
                }
                lingering_deadline = None;

                let conn = ActivePtyConn::from_authenticated(new_conn);
                // 既に不在中終了していた場合、既 Ack 済みなら即終了し、未 Ack なら再送する。
                if let Some(exit_seq) = exited_worker_seq {
                    if last_acked_seq >= exit_seq {
                        conn.close_gracefully().await;
                        break;
                    }
                    let exit_code = *shared.exit_code.lock().unwrap_or_else(|e| e.into_inner());
                    let frame = RawControlFrame {
                        req_id: None,
                        kind: "pty_exited".to_owned(),
                        payload: json!({
                            "worker_seq": exit_seq,
                            "exit_code": exit_code,
                        }),
                    };
                    let _ = conn.send_json(&frame).await;
                }
                active_conn = Some(conn);
            }

            maybe_frame = async {
                match active_conn.as_mut() {
                    Some(conn) => conn.inbound_rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                match maybe_frame {
                    Some(Ok(frame)) => {
                        match frame.codec {
                            FrameCodec::BinaryPtyInput => {
                                if let Some(pty) = running_pty.as_ref() {
                                    let _ = pty.write_input(&frame.payload);
                                }
                            }
                            FrameCodec::JsonControl => {
                                let raw: RawControlFrame = match serde_json::from_slice(&frame.payload) {
                                    Ok(parsed) => parsed,
                                    Err(err) => {
                                        if let Some(conn) = active_conn.as_ref() {
                                            send_pty_cmd_response(conn, None, false, Some("invalid_frame"), Some(err.to_string()), None).await;
                                        }
                                        continue;
                                    }
                                };
                                match parse_worker_command(&raw) {
                                    CommandParseResult::Unknown(unknown_kind) => {
                                        if let Some(conn) = active_conn.as_ref() {
                                            send_pty_cmd_response(
                                                conn,
                                                raw.req_id,
                                                false,
                                                Some("unsupported_capability"),
                                                Some(format!("unsupported command: {unknown_kind}")),
                                                None,
                                            ).await;
                                        }
                                    }
                                    CommandParseResult::InvalidPayload(msg) => {
                                        if let Some(conn) = active_conn.as_ref() {
                                            send_pty_cmd_response(conn, raw.req_id, false, Some("invalid_params"), Some(msg), None).await;
                                        }
                                    }
                                    CommandParseResult::Command(cmd) => {
                                        match *cmd {
                                            WorkerCommand::StartPty {
                                                pty_id,
                                                workspace_id,
                                                shell,
                                                cwd,
                                                cols,
                                                rows,
                                            } => {
                                                let session_id = raw
                                                    .payload
                                                    .get("session_id")
                                                    .and_then(Value::as_str)
                                                    .map(str::trim)
                                                    .filter(|s| !s.is_empty())
                                                    .map(str::to_owned);
                                                match spawn_local_pty(
                                                    pty_id,
                                                    workspace_id,
                                                    session_id,
                                                    shell,
                                                    cwd,
                                                    cols,
                                                    rows,
                                                    Arc::clone(&shared),
                                                ) {
                                                    Ok((pty, rx, ex_rx, snapshot)) => {
                                                        running_pty = Some(pty);
                                                        chunk_rx = Some(rx);
                                                        exit_rx = Some(ex_rx);
                                                        if let Some(conn) = active_conn.as_ref() {
                                                            send_pty_cmd_response(
                                                                conn,
                                                                raw.req_id,
                                                                true,
                                                                None,
                                                                None,
                                                                serde_json::to_value(&snapshot).ok(),
                                                            ).await;
                                                        }
                                                    }
                                                    Err(msg) => {
                                                        if let Some(conn) = active_conn.as_ref() {
                                                            send_pty_cmd_response(conn, raw.req_id, false, Some("pty_error"), Some(msg), None).await;
                                                        }
                                                    }
                                                }
                                            }
                                            WorkerCommand::ResizePty { cols, rows } => {
                                                let res = match running_pty.as_ref() {
                                                    Some(pty) => pty.resize(cols, rows),
                                                    None => Err("PTY not started".to_owned()),
                                                };
                                                if let Ok((c, r)) = res {
                                                    if let Some(info) = shared.info.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                                                        info.cols = c;
                                                        info.rows = r;
                                                    }
                                                    if let Some(conn) = active_conn.as_ref() {
                                                        send_pty_cmd_response(conn, raw.req_id, true, None, None, None).await;
                                                    }
                                                } else if let Err(msg) = res
                                                    && let Some(conn) = active_conn.as_ref()
                                                {
                                                    send_pty_cmd_response(conn, raw.req_id, false, Some("pty_error"), Some(msg), None).await;
                                                }
                                            }
                                            WorkerCommand::Ack { up_to_worker_seq } => {
                                                if up_to_worker_seq > last_acked_seq {
                                                    last_acked_seq = up_to_worker_seq;
                                                }
                                                if let Some(exit_seq) = exited_worker_seq
                                                    && last_acked_seq >= exit_seq
                                                {
                                                    break;
                                                }
                                            }
                                            WorkerCommand::PrepareDetach => {
                                                if let Some(conn) = active_conn.take() {
                                                    send_pty_cmd_response(&conn, raw.req_id, true, None, None, None).await;
                                                    conn.close_gracefully().await;
                                                }
                                                if exited_worker_seq.is_some_and(|s| last_acked_seq < s)
                                                    && lingering_deadline.is_none()
                                                {
                                                    lingering_deadline =
                                                        Some(Instant::now() + config.lingering_ttl);
                                                }
                                            }
                                            WorkerCommand::Shutdown | WorkerCommand::RetireIdle => {
                                                if let Some(pty) = running_pty.take() {
                                                    pty.terminate();
                                                }
                                                if let Some(conn) = active_conn.take() {
                                                    send_pty_cmd_response(&conn, raw.req_id, true, None, None, None).await;
                                                    conn.close_gracefully().await;
                                                }
                                                break;
                                            }
                                            _ => {
                                                if let Some(conn) = active_conn.as_ref() {
                                                    send_pty_cmd_response(
                                                        conn,
                                                        raw.req_id,
                                                        false,
                                                        Some("unsupported_capability"),
                                                        Some("command is not supported by PtyHost".to_owned()),
                                                        None,
                                                    ).await;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            FrameCodec::BinaryPtyChunk => {}
                        }
                    }
                    other => {
                        if let Some(Err(err)) = other {
                            tracing::warn!(
                                worker_id = %config.worker_id,
                                error = %err,
                                "PTY worker IPC reader error; closing active connection"
                            );
                        }
                        // デーモン切断: シェルと 64 KiB スクロールバックは維持する。
                        if let Some(conn) = active_conn.take() {
                            conn.close();
                        }
                        if exited_worker_seq.is_some_and(|s| last_acked_seq < s)
                            && lingering_deadline.is_none()
                        {
                            lingering_deadline = Some(Instant::now() + config.lingering_ttl);
                        }
                    }
                }
            }

            maybe_chunk = async {
                match chunk_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                match maybe_chunk {
                    Some((pty_seq, bytes)) => {
                        if let Some(conn) = active_conn.as_ref() {
                            let encoded = encode_pty_chunk(pty_seq, &bytes);
                            if !conn.send_frame(FrameCodec::BinaryPtyChunk, encoded).await
                                && let Some(old) = active_conn.take()
                            {
                                old.close();
                            }
                        }
                    }
                    None => {
                        chunk_rx = None;
                    }
                }
            }

            exit_res = async {
                match exit_rx.as_mut() {
                    Some(rx) => rx.await,
                    None => std::future::pending().await,
                }
            } => {
                exit_rx = None;
                let exit_code = exit_res.ok().flatten();
                shared.exited.store(true, Ordering::Release);
                shared.root_pid.store(0, Ordering::Release);
                *shared.exit_code.lock().unwrap_or_else(|e| e.into_inner()) = exit_code;
                if let Some(info) = shared.info.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                    info.alive = false;
                }
                if let Some(pty) = running_pty.take() {
                    pty.release_io();
                }

                // 終了通知の前に残留チャンクをすべて掃き出す。
                if let Some(rx) = chunk_rx.as_mut() {
                    let mut channel_closed = false;
                    loop {
                        match rx.try_recv() {
                            Ok((pty_seq, bytes)) => {
                                if let Some(conn) = active_conn.as_ref() {
                                    let encoded = encode_pty_chunk(pty_seq, &bytes);
                                    if !conn.send_frame(FrameCodec::BinaryPtyChunk, encoded).await
                                        && let Some(old) = active_conn.take()
                                    {
                                        old.close();
                                    }
                                }
                            }
                            Err(mpsc::error::TryRecvError::Empty) => break,
                            Err(mpsc::error::TryRecvError::Disconnected) => {
                                channel_closed = true;
                                break;
                            }
                        }
                    }
                    if channel_closed {
                        chunk_rx = None;
                    }
                }

                let seq = latest_lifecycle_seq.fetch_add(1, Ordering::AcqRel) + 1;
                exited_worker_seq = Some(seq);
                if let Some(conn) = active_conn.as_ref() {
                    let frame = RawControlFrame {
                        req_id: None,
                        kind: "pty_exited".to_owned(),
                        payload: json!({
                            "worker_seq": seq,
                            "exit_code": exit_code,
                        }),
                    };
                    let _ = conn.send_json(&frame).await;
                }
                lingering_deadline = Some(Instant::now() + config.lingering_ttl);
            }

            _ = async {
                match lingering_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            } => {
                break;
            }
        }
    }

    accept_task.abort();
    if let Some(pty) = running_pty.take() {
        pty.terminate();
    }
    if let Some(conn) = active_conn.take() {
        conn.close();
    }
    Ok(())
}

#[allow(clippy::type_complexity, clippy::too_many_arguments)]
fn spawn_local_pty(
    pty_id: String,
    workspace_id: String,
    session_id: Option<String>,
    shell: Option<String>,
    cwd: String,
    cols: u16,
    rows: u16,
    shared: Arc<PtySharedState>,
) -> Result<
    (
        RunningPty,
        mpsc::UnboundedReceiver<(u64, Bytes)>,
        oneshot::Receiver<Option<i32>>,
        PtyAttachSnapshot,
    ),
    String,
> {
    let raw_cwd = PathBuf::from(&cwd);
    if !raw_cwd.is_dir() {
        return Err(format!("invalid PTY working directory: {cwd}"));
    }
    let canonical_cwd = std::fs::canonicalize(&raw_cwd)
        .map(strip_windows_verbatim_prefix)
        .unwrap_or(raw_cwd);
    let resolved_shell = resolve_pty_shell(shell.as_deref()).map_err(|err| err.to_string())?;
    let (clamped_cols, clamped_rows) = clamp_pty_size(cols, rows);

    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: clamped_rows,
            cols: clamped_cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|err| format!("failed to open PTY: {err}"))?;

    let mut cmd = CommandBuilder::new(&resolved_shell);
    cmd.cwd(&canonical_cwd);
    for var in PLAN_CLI_STRIPPED_ENV_VARS {
        cmd.env_remove(var);
    }

    let mut child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|err| format!("failed to spawn PTY shell '{resolved_shell}': {err}"))?;
    let root_pid = child.process_id().unwrap_or(0);
    drop(pair.slave);

    let reader = pair
        .master
        .try_clone_reader()
        .map_err(|err| format!("failed to clone PTY reader: {err}"))?;
    let writer = pair
        .master
        .take_writer()
        .map_err(|err| format!("failed to take PTY writer: {err}"))?;
    let killer = child.clone_killer();

    let info = PtyInfo {
        pty_id: pty_id.clone(),
        workspace_id,
        session_id,
        cwd: canonical_cwd.to_string_lossy().into_owned(),
        shell: resolved_shell,
        cols: clamped_cols,
        rows: clamped_rows,
        alive: true,
        created_at_ms: unix_time_ms(),
    };
    *shared.info.lock().unwrap_or_else(|e| e.into_inner()) = Some(info.clone());
    shared.root_pid.store(root_pid, Ordering::Release);

    let (writer_tx, writer_rx) = std_mpsc::sync_channel::<WriterCmd>(WRITER_QUEUE_CAPACITY);
    let (chunk_tx, chunk_rx) = mpsc::unbounded_channel::<(u64, Bytes)>();
    let (reader_done_tx, reader_done_rx) = std_mpsc::sync_channel::<()>(1);
    let (exit_tx, exit_rx) = oneshot::channel::<Option<i32>>();

    thread::Builder::new()
        .name(format!("pty-w-wr-{pty_id}"))
        .spawn(move || {
            let mut writer = writer;
            while let Ok(cmd) = writer_rx.recv() {
                match cmd {
                    WriterCmd::Write(data) => {
                        if writer.write_all(&data).is_err() || writer.flush().is_err() {
                            break;
                        }
                    }
                    WriterCmd::Shutdown => break,
                }
            }
        })
        .map_err(|err| format!("failed to spawn PTY writer thread: {err}"))?;

    let shared_for_reader = Arc::clone(&shared);
    thread::Builder::new()
        .name(format!("pty-w-rd-{pty_id}"))
        .spawn(move || {
            let mut reader = reader;
            let mut buf = [0u8; READ_BUFFER_BYTES];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let chunk = Bytes::copy_from_slice(&buf[..n]);
                        let pty_seq = shared_for_reader
                            .latest_pty_seq
                            .fetch_add(1, Ordering::AcqRel)
                            + 1;
                        {
                            let mut sb = shared_for_reader
                                .scrollback
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            sb.push(&chunk);
                        }
                        let _ = chunk_tx.send((pty_seq, chunk));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let _ = reader_done_tx.try_send(());
        })
        .map_err(|err| format!("failed to spawn PTY reader thread: {err}"))?;

    thread::Builder::new()
        .name(format!("pty-w-wt-{pty_id}"))
        .spawn(move || {
            let exit_code = match child.wait() {
                Ok(status) => i32::try_from(status.exit_code()).ok(),
                Err(_) => None,
            };
            let deadline = StdInstant::now() + READER_DRAIN_TIMEOUT;
            let remaining = deadline.saturating_duration_since(StdInstant::now());
            let _ = reader_done_rx.recv_timeout(remaining);
            let _ = exit_tx.send(exit_code);
        })
        .map_err(|err| format!("failed to spawn PTY waiter thread: {err}"))?;

    let snapshot = PtyAttachSnapshot {
        info,
        worker_pid: std::process::id(),
        root_pid: (root_pid != 0).then_some(root_pid),
        scrollback: Vec::new(),
        latest_pty_seq: 0,
        exited: false,
        exit_code: None,
    };

    let running = RunningPty {
        master: Mutex::new(Some(pair.master)),
        writer_tx: Mutex::new(Some(writer_tx)),
        killer: Mutex::new(Some(killer)),
    };

    Ok((running, chunk_rx, exit_rx, snapshot))
}

async fn send_pty_cmd_response(
    conn: &ActivePtyConn,
    req_id: Option<u64>,
    ok: bool,
    error_code: Option<&str>,
    message: Option<String>,
    payload: Option<Value>,
) {
    let resp = CommandResponse {
        req_id,
        ok,
        error_code: error_code.map(str::to_owned),
        message,
        payload,
    };
    let frame = RawControlFrame {
        req_id,
        kind: "command_response".to_owned(),
        payload: serde_json::to_value(resp).unwrap_or(Value::Null),
    };
    let _ = conn.send_json(&frame).await;
}
