//! ローカル PTY (`portable-pty`) 管理モジュール。
//!
//! - シェル指定ホワイトリスト検証および OS 標準シェル解決
//! - 64 KiB インメモリ・スクロールバックリングバッファ
//! - 専用 OS スレッドによる非同期ブリッジ（Tokio ワーカースレッド非ブロック）
//! - スナップショット取得と `broadcast` 購読の原子的 `attach`
//! - Windows ConPTY / Unix PTY 双方でのデッドロック・ハンドルリーク防止

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use nexum_contracts::{ErrorCode, PtyInfo};
use nexum_core::id::{new_id, unix_time_ms};
pub use nexum_core::security::ALLOWED_PTY_SHELLS;
use nexum_core::security::{strip_windows_verbatim_prefix, validate_pty_shell};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use tokio::sync::{broadcast, watch};

/// PTY ごとのインメモリ・スクロールバック上限（64 KiB）。
pub const PTY_SCROLLBACK_LIMIT: usize = 64 * 1024;

/// 1 回の `write_input` 呼び出しで許可する最大入力サイズ（64 KiB）。
pub const PTY_MAX_WRITE_BYTES: usize = 64 * 1024;

/// PTY 列数の最小値。
pub const PTY_MIN_COLS: u16 = 1;

/// PTY 列数の最大値。
pub const PTY_MAX_COLS: u16 = 500;

/// PTY 行数の最小値。
pub const PTY_MIN_ROWS: u16 = 1;

/// PTY 行数の最大値。
pub const PTY_MAX_ROWS: u16 = 300;

const OUTPUT_BROADCAST_CAPACITY: usize = 256;
const LIFECYCLE_BROADCAST_CAPACITY: usize = 128;
const WRITER_QUEUE_CAPACITY: usize = 256;
const READ_BUFFER_BYTES: usize = 4096;
const READER_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);
const SHUTDOWN_WAIT_TIMEOUT: Duration = Duration::from_secs(3);

/// PTY サイズを安全範囲（`cols: 1..=500`, `rows: 1..=300`）へクランプする。
///
/// 0 指定時は最小値 1 にクランプされるため、WebSocket の一時的な 0x0 リサイズでも
/// エラーにならず安全に処理できる。
pub fn clamp_pty_size(cols: u16, rows: u16) -> (u16, u16) {
    (
        cols.clamp(PTY_MIN_COLS, PTY_MAX_COLS),
        rows.clamp(PTY_MIN_ROWS, PTY_MAX_ROWS),
    )
}

/// PTY 管理エラー。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PtyError {
    InvalidShell(String),
    InvalidCwd(String),
    NotFound(String),
    AlreadyExited(String),
    InputTooLarge { len: usize, max: usize },
    SpawnFailed(String),
    Io(String),
}

impl PtyError {
    /// JSON-RPC の構造化エラーコードへ写像する。
    pub fn error_code(&self) -> ErrorCode {
        match self {
            Self::InvalidShell(_) | Self::InvalidCwd(_) | Self::InputTooLarge { .. } => {
                ErrorCode::InvalidParams
            }
            Self::NotFound(_) => ErrorCode::NotFound,
            Self::AlreadyExited(_) => ErrorCode::Conflict,
            Self::SpawnFailed(_) | Self::Io(_) => ErrorCode::PtyError,
        }
    }
}

impl fmt::Display for PtyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidShell(shell) => write!(f, "disallowed PTY shell: {shell}"),
            Self::InvalidCwd(cwd) => write!(f, "invalid PTY working directory: {cwd}"),
            Self::NotFound(id) => write!(f, "PTY not found: {id}"),
            Self::AlreadyExited(id) => write!(f, "PTY has already exited: {id}"),
            Self::InputTooLarge { len, max } => {
                write!(f, "PTY input size {len} exceeds maximum {max} bytes")
            }
            Self::SpawnFailed(msg) => write!(f, "failed to spawn PTY: {msg}"),
            Self::Io(msg) => write!(f, "PTY I/O error: {msg}"),
        }
    }
}

impl std::error::Error for PtyError {}

/// PTY ライフサイクル通知イベント（`nexumd` の `DaemonEvent::PtyExited` 配信用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PtyLifecycleEvent {
    Exited {
        pty_id: String,
        exit_code: Option<i32>,
    },
}

/// リソースモニター向けの稼働 PTY プロセス追跡情報。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackedPtyEntry {
    pub info: PtyInfo,
    pub root_pid: Option<u32>,
    /// ワーカー PID および ConPTY シェル PID 等の複数ルート PID（重複排除済み）。
    pub root_pids: Vec<u32>,
    /// 将来のセッション紐づき PTY 拡張用（現行の独立ターミナルは `None`）。
    pub session_id: Option<String>,
}

impl TrackedPtyEntry {
    /// `root_pids` と後方互換の `root_pid` を統合した重複排除済みルート PID 一覧を返す。
    pub fn effective_root_pids(&self) -> Vec<u32> {
        let mut pids = Vec::with_capacity(self.root_pids.len() + 1);
        for &pid in &self.root_pids {
            if pid != 0 && !pids.contains(&pid) {
                pids.push(pid);
            }
        }
        if let Some(pid) = self.root_pid
            && pid != 0
            && !pids.contains(&pid)
        {
            pids.push(pid);
        }
        pids
    }
}

/// `PtyManager::attach` が返すアタッチハンドル。
///
/// `scrollback` と `output_rx` は同一ロック下で原子的に取得されるため、
/// スナップショットとライブストリームの間で出力欠損が発生しない。
pub struct PtyAttachment {
    pub info: PtyInfo,
    pub scrollback: Bytes,
    pub output_rx: broadcast::Receiver<Bytes>,
    pub exit_rx: watch::Receiver<Option<Option<i32>>>,
}

/// 固定上限のインメモリ・スクロールバックリングバッファ。
#[derive(Debug, Clone)]
pub struct ScrollbackRingBuffer {
    buf: VecDeque<u8>,
    capacity: usize,
}

impl ScrollbackRingBuffer {
    /// 指定上限バイト数でリングバッファを生成する。
    pub fn new(capacity: usize) -> Self {
        Self {
            buf: VecDeque::with_capacity(capacity.min(PTY_SCROLLBACK_LIMIT)),
            capacity,
        }
    }

    /// 既定上限（64 KiB）でリングバッファを生成する。
    pub fn with_default_limit() -> Self {
        Self::new(PTY_SCROLLBACK_LIMIT)
    }

    /// 出力バイト列を追記する。上限超過時は先頭から破棄して直近 `capacity` バイトのみ保持する。
    pub fn push(&mut self, data: &[u8]) {
        if self.capacity == 0 || data.is_empty() {
            return;
        }

        if data.len() >= self.capacity {
            self.buf.clear();
            let start = data.len() - self.capacity;
            self.buf.extend(&data[start..]);
            return;
        }

        let total = self.buf.len() + data.len();
        if total > self.capacity {
            let overflow = total - self.capacity;
            self.buf.drain(..overflow);
        }
        self.buf.extend(data);
    }

    /// 現在保持している全バイト列のスナップショットを返す。
    pub fn snapshot(&self) -> Bytes {
        let mut out = BytesMut::with_capacity(self.buf.len());
        let (front, back) = self.buf.as_slices();
        out.extend_from_slice(front);
        out.extend_from_slice(back);
        out.freeze()
    }

    /// 現在の保持バイト数を返す。
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// バッファが空かどうかを返す。
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// 上限バイト数を返す。
    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

/// シェル指定をホワイトリスト検証し、実行する正規化シェル識別子を解決する。
///
/// - `Some(raw)`: 大文字小文字を正規化したうえで既知識別子ホワイトリストのみ許可する。
///   パス区切り・空白・制御文字・任意実行ファイルは `PtyError::InvalidShell` で拒否する。
/// - `None`: OS に応じた標準シェルを自動選択する。
pub fn resolve_pty_shell(shell: Option<&str>) -> Result<String, PtyError> {
    match shell {
        Some(raw) => {
            if raw.is_empty()
                || raw.contains('/')
                || raw.contains('\\')
                || raw.chars().any(|c| c.is_whitespace() || c.is_control())
            {
                return Err(PtyError::InvalidShell(raw.to_owned()));
            }
            let normalized = raw.to_ascii_lowercase();
            validate_pty_shell(Some(&normalized))
                .map_err(|_| PtyError::InvalidShell(raw.to_owned()))?;
            Ok(normalized)
        }
        None => Ok(detect_default_shell()),
    }
}

fn detect_default_shell() -> String {
    #[cfg(windows)]
    {
        for candidate in ["pwsh", "powershell", "cmd"] {
            if is_command_in_path(candidate) {
                return candidate.to_owned();
            }
        }
        "cmd".to_owned()
    }

    #[cfg(not(windows))]
    {
        if let Ok(env_shell) = std::env::var("SHELL") {
            let path = Path::new(&env_shell);
            if path.is_file()
                && let Some(file_name) = path.file_name().and_then(|s| s.to_str())
            {
                let normalized = file_name.to_ascii_lowercase();
                if ALLOWED_PTY_SHELLS.contains(&normalized.as_str()) {
                    return normalized;
                }
            }
        }
        "sh".to_owned()
    }
}

#[cfg(windows)]
fn is_command_in_path(command: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    let exts: Vec<String> = std::env::var("PATHEXT")
        .unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".to_owned())
        .split(';')
        .filter(|ext| !ext.is_empty())
        .map(|ext| ext.to_ascii_lowercase())
        .collect();

    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() || !dir.is_absolute() {
            continue;
        }
        let direct = dir.join(command);
        if direct.is_file() {
            return true;
        }
        for ext in &exts {
            let with_ext = dir.join(format!("{command}{ext}"));
            if with_ext.is_file() {
                return true;
            }
        }
    }
    false
}

enum WriterCmd {
    Write(Bytes),
    Shutdown,
}

struct OutputState {
    scrollback: ScrollbackRingBuffer,
    output_tx: broadcast::Sender<Bytes>,
}

struct PtyEntry {
    pty_id: String,
    info: Mutex<PtyInfo>,
    output: Arc<Mutex<OutputState>>,
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    writer_tx: Mutex<Option<mpsc::SyncSender<WriterCmd>>>,
    killer: Mutex<Option<Box<dyn ChildKiller + Send + Sync>>>,
    exit_tx: watch::Sender<Option<Option<i32>>>,
    exit_rx: watch::Receiver<Option<Option<i32>>>,
    root_pid: AtomicU32,
    terminating: AtomicBool,
    exited: AtomicBool,
    lifecycle_tx: broadcast::Sender<PtyLifecycleEvent>,
}

impl PtyEntry {
    fn snapshot_info(&self) -> PtyInfo {
        self.info.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn tracked_root_pid(&self) -> Option<u32> {
        if self.exited.load(Ordering::Acquire) {
            return None;
        }
        let pid = self.root_pid.load(Ordering::Acquire);
        (pid != 0).then_some(pid)
    }

    fn mark_exited(&self, exit_code: Option<i32>) {
        if self.exited.swap(true, Ordering::AcqRel) {
            return;
        }
        self.root_pid.store(0, Ordering::Release);

        {
            let mut info = self.info.lock().unwrap_or_else(|e| e.into_inner());
            info.alive = false;
        }

        self.release_killer_handle();
        self.release_io_handles();
        let _ = self.exit_tx.send(Some(exit_code));
        let _ = self.lifecycle_tx.send(PtyLifecycleEvent::Exited {
            pty_id: self.pty_id.clone(),
            exit_code,
        });
    }

    fn release_killer_handle(&self) {
        let killer = self.killer.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(killer);
    }

    fn release_io_handles(&self) {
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

    fn terminate(&self) -> bool {
        if self.exited.load(Ordering::Acquire) || self.terminating.swap(true, Ordering::AcqRel) {
            return false;
        }

        // killer はロック外で実行するため先に取り出す
        let mut killer = self.killer.lock().unwrap_or_else(|e| e.into_inner()).take();
        let had_killer = killer.is_some();
        if let Some(ref mut k) = killer {
            let _ = k.kill();
        }
        drop(killer);

        // Windows ConPTY で reader がブロックし続けないよう writer と master を確実に閉じる
        self.release_io_handles();
        had_killer
    }
}

struct PtyManagerInner {
    entries: Mutex<HashMap<String, Arc<PtyEntry>>>,
    lifecycle_tx: broadcast::Sender<PtyLifecycleEvent>,
}

impl Drop for PtyManagerInner {
    fn drop(&mut self) {
        let entries: Vec<Arc<PtyEntry>> = {
            let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            guard.values().cloned().collect()
        };
        shutdown_entries(&entries);
    }
}

/// ローカル PTY ライフサイクルマネージャ。
#[derive(Clone)]
pub struct PtyManager {
    inner: Arc<PtyManagerInner>,
}

impl Default for PtyManager {
    fn default() -> Self {
        Self::new()
    }
}

impl PtyManager {
    /// 新しい `PtyManager` を生成する。
    pub fn new() -> Self {
        let (lifecycle_tx, _) = broadcast::channel(LIFECYCLE_BROADCAST_CAPACITY);
        Self {
            inner: Arc::new(PtyManagerInner {
                entries: Mutex::new(HashMap::new()),
                lifecycle_tx,
            }),
        }
    }

    /// 全 PTY のライフサイクル通知チャネルを購読する。
    pub fn subscribe_lifecycle(&self) -> broadcast::Receiver<PtyLifecycleEvent> {
        self.inner.lifecycle_tx.subscribe()
    }

    /// 新しいローカル PTY を起動して登録する。
    pub fn create_pty(
        &self,
        workspace_id: String,
        cwd: PathBuf,
        cols: u16,
        rows: u16,
        shell: Option<String>,
    ) -> Result<PtyInfo, PtyError> {
        self.create_pty_with_session(workspace_id, None, cwd, cols, rows, shell)
    }

    /// 任意のセッション ID 紐づけ付きで新しいローカル PTY を起動して登録する。
    pub fn create_pty_with_session(
        &self,
        workspace_id: String,
        session_id: Option<String>,
        cwd: PathBuf,
        cols: u16,
        rows: u16,
        shell: Option<String>,
    ) -> Result<PtyInfo, PtyError> {
        let canonical_cwd = validate_pty_cwd(&cwd)?;
        let resolved_shell = resolve_pty_shell(shell.as_deref())?;
        let (clamped_cols, clamped_rows) = clamp_pty_size(cols, rows);

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: clamped_rows,
                cols: clamped_cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|err| PtyError::SpawnFailed(err.to_string()))?;

        let mut cmd = CommandBuilder::new(&resolved_shell);
        cmd.cwd(&canonical_cwd);

        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|err| PtyError::SpawnFailed(format!("{resolved_shell}: {err}")))?;
        let root_pid = child.process_id().unwrap_or(0);

        // 親プロセス側の slave ハンドルは即座に解放し、子プロセス終了時に EOF が届くようにする
        drop(pair.slave);

        let reader = match pair.master.try_clone_reader() {
            Ok(r) => r,
            Err(err) => {
                drop(pair.master);
                cleanup_failed_child(child);
                return Err(PtyError::SpawnFailed(format!("clone reader: {err}")));
            }
        };
        let writer = match pair.master.take_writer() {
            Ok(w) => w,
            Err(err) => {
                drop(reader);
                drop(pair.master);
                cleanup_failed_child(child);
                return Err(PtyError::SpawnFailed(format!("take writer: {err}")));
            }
        };
        let killer = child.clone_killer();

        let pty_id = new_id("pty");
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

        let (output_tx, _) = broadcast::channel(OUTPUT_BROADCAST_CAPACITY);
        let output = Arc::new(Mutex::new(OutputState {
            scrollback: ScrollbackRingBuffer::with_default_limit(),
            output_tx,
        }));
        let (exit_tx, exit_rx) = watch::channel(None);
        let (writer_tx, writer_rx) = mpsc::sync_channel::<WriterCmd>(WRITER_QUEUE_CAPACITY);
        let (reader_done_tx, reader_done_rx) = mpsc::sync_channel::<()>(1);

        let entry = Arc::new(PtyEntry {
            pty_id: pty_id.clone(),
            info: Mutex::new(info.clone()),
            output: Arc::clone(&output),
            master: Mutex::new(Some(pair.master)),
            writer_tx: Mutex::new(Some(writer_tx)),
            killer: Mutex::new(Some(killer)),
            exit_tx,
            exit_rx,
            root_pid: AtomicU32::new(root_pid),
            terminating: AtomicBool::new(false),
            exited: AtomicBool::new(false),
            lifecycle_tx: self.inner.lifecycle_tx.clone(),
        });

        if let Err(err) = spawn_writer_thread(pty_id.clone(), writer, writer_rx) {
            drop(reader);
            entry.release_killer_handle();
            entry.release_io_handles();
            cleanup_failed_child(child);
            return Err(err);
        }
        if let Err(err) =
            spawn_reader_thread(pty_id.clone(), reader, Arc::clone(&output), reader_done_tx)
        {
            entry.release_killer_handle();
            entry.release_io_handles();
            cleanup_failed_child(child);
            return Err(err);
        }
        if let Err(err) =
            spawn_waiter_thread(pty_id.clone(), child, Arc::clone(&entry), reader_done_rx)
        {
            let _ = entry.terminate();
            return Err(err);
        }

        {
            let mut entries = self.inner.entries.lock().unwrap_or_else(|e| e.into_inner());
            entries.insert(pty_id, entry);
        }

        Ok(info)
    }

    /// 登録済み PTY 一覧を返す（`workspace_id` 指定時は一致するもののみ抽出）。
    pub fn list_ptys(&self, workspace_id: Option<&str>) -> Vec<PtyInfo> {
        let entries: Vec<Arc<PtyEntry>> = {
            let guard = self.inner.entries.lock().unwrap_or_else(|e| e.into_inner());
            guard.values().cloned().collect()
        };

        let mut list: Vec<PtyInfo> = entries
            .into_iter()
            .map(|entry| entry.snapshot_info())
            .filter(|info| match workspace_id {
                Some(ws) => info.workspace_id == ws,
                None => true,
            })
            .collect();
        list.sort_by_key(|info| info.created_at_ms);
        list
    }

    /// リソースモニター向けに稼働 PTY 一覧とルート OS PID を返す。
    pub fn list_tracked_ptys(&self, workspace_id: Option<&str>) -> Vec<TrackedPtyEntry> {
        let entries: Vec<Arc<PtyEntry>> = {
            let guard = self.inner.entries.lock().unwrap_or_else(|e| e.into_inner());
            guard.values().cloned().collect()
        };

        let mut list: Vec<TrackedPtyEntry> = entries
            .into_iter()
            .filter_map(|entry| {
                let info = entry.snapshot_info();
                if let Some(ws) = workspace_id
                    && info.workspace_id != ws
                {
                    return None;
                }
                let root_pid = entry.tracked_root_pid();
                let root_pids = root_pid.into_iter().collect();
                let session_id = info.session_id.clone();
                Some(TrackedPtyEntry {
                    info,
                    root_pid,
                    root_pids,
                    session_id,
                })
            })
            .collect();
        list.sort_by_key(|entry| entry.info.created_at_ms);
        list
    }

    /// 指定 ID の PTY 情報を取得する。
    pub fn get_pty(&self, pty_id: &str) -> Option<PtyInfo> {
        let entry = self.find_entry(pty_id)?;
        Some(entry.snapshot_info())
    }

    /// PTY のスクロールバックスナップショットとライブ出力ストリームを原子的に購読する。
    pub fn attach(&self, pty_id: &str) -> Result<PtyAttachment, PtyError> {
        let entry = self
            .find_entry(pty_id)
            .ok_or_else(|| PtyError::NotFound(pty_id.to_owned()))?;

        let (scrollback, output_rx) = {
            let state = entry.output.lock().unwrap_or_else(|e| e.into_inner());
            let snapshot = state.scrollback.snapshot();
            let rx = state.output_tx.subscribe();
            (snapshot, rx)
        };

        Ok(PtyAttachment {
            info: entry.snapshot_info(),
            scrollback,
            output_rx,
            exit_rx: entry.exit_rx.clone(),
        })
    }

    /// PTY 標準入力へバイト列を書き込む（1 回あたり最大 64 KiB）。
    pub fn write_input(&self, pty_id: &str, data: &[u8]) -> Result<(), PtyError> {
        if data.len() > PTY_MAX_WRITE_BYTES {
            return Err(PtyError::InputTooLarge {
                len: data.len(),
                max: PTY_MAX_WRITE_BYTES,
            });
        }

        let entry = self
            .find_entry(pty_id)
            .ok_or_else(|| PtyError::NotFound(pty_id.to_owned()))?;

        if entry.exited.load(Ordering::Acquire) {
            return Err(PtyError::AlreadyExited(pty_id.to_owned()));
        }

        let tx = {
            let guard = entry.writer_tx.lock().unwrap_or_else(|e| e.into_inner());
            guard.clone()
        }
        .ok_or_else(|| PtyError::AlreadyExited(pty_id.to_owned()))?;

        tx.try_send(WriterCmd::Write(Bytes::copy_from_slice(data)))
            .map_err(|err| match err {
                mpsc::TrySendError::Full(_) => PtyError::Io("PTY input queue is full".to_owned()),
                mpsc::TrySendError::Disconnected(_) => PtyError::AlreadyExited(pty_id.to_owned()),
            })
    }

    /// PTY の端末サイズを安全範囲へクランプして変更する。
    pub fn resize(&self, pty_id: &str, cols: u16, rows: u16) -> Result<PtyInfo, PtyError> {
        let entry = self
            .find_entry(pty_id)
            .ok_or_else(|| PtyError::NotFound(pty_id.to_owned()))?;

        if entry.exited.load(Ordering::Acquire) {
            return Err(PtyError::AlreadyExited(pty_id.to_owned()));
        }

        let (clamped_cols, clamped_rows) = clamp_pty_size(cols, rows);
        {
            let master_guard = entry.master.lock().unwrap_or_else(|e| e.into_inner());
            let Some(master) = master_guard.as_ref() else {
                return Err(PtyError::AlreadyExited(pty_id.to_owned()));
            };
            master
                .resize(PtySize {
                    rows: clamped_rows,
                    cols: clamped_cols,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .map_err(|err| PtyError::Io(err.to_string()))?;
        }

        let mut info = entry.info.lock().unwrap_or_else(|e| e.into_inner());
        info.cols = clamped_cols;
        info.rows = clamped_rows;
        Ok(info.clone())
    }

    /// 指定 PTY を終了させる。すでに終了済みまたは終了処理開始済みの場合は `Ok(false)` を返す。
    pub fn kill(&self, pty_id: &str) -> Result<bool, PtyError> {
        let entry = self
            .find_entry(pty_id)
            .ok_or_else(|| PtyError::NotFound(pty_id.to_owned()))?;

        Ok(entry.terminate())
    }

    /// 終了済み PTY エントリを管理テーブルから削除する。
    ///
    /// 対象が存在しない、またはまだ稼働中の場合は削除せず `false` を返す。
    pub fn remove_exited_pty(&self, pty_id: &str) -> bool {
        let removed = {
            let mut entries = self.inner.entries.lock().unwrap_or_else(|e| e.into_inner());
            let is_exited = entries
                .get(pty_id)
                .is_some_and(|entry| entry.exited.load(Ordering::Acquire));
            if is_exited {
                entries.remove(pty_id)
            } else {
                None
            }
        };
        removed.is_some()
    }

    /// 稼働中の全 PTY を安全に停止・回収する（グレースフル終了用）。
    pub fn shutdown_all(&self) {
        let entries: Vec<Arc<PtyEntry>> = {
            let guard = self.inner.entries.lock().unwrap_or_else(|e| e.into_inner());
            guard.values().cloned().collect()
        };
        shutdown_entries(&entries);
    }

    fn find_entry(&self, pty_id: &str) -> Option<Arc<PtyEntry>> {
        let guard = self.inner.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(pty_id).cloned()
    }
}

fn shutdown_entries(entries: &[Arc<PtyEntry>]) {
    for entry in entries {
        let _ = entry.terminate();
    }

    let deadline = Instant::now() + SHUTDOWN_WAIT_TIMEOUT;
    for entry in entries {
        while !entry.exited.load(Ordering::Acquire) {
            if Instant::now() >= deadline {
                // タイムアウト時も状態整合性とイベント通知を保証する
                entry.mark_exited(None);
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

fn validate_pty_cwd(cwd: &Path) -> Result<PathBuf, PtyError> {
    if cwd.as_os_str().is_empty() {
        return Err(PtyError::InvalidCwd("empty path".to_owned()));
    }
    let canonical = std::fs::canonicalize(cwd)
        .map_err(|err| PtyError::InvalidCwd(format!("{}: {err}", cwd.to_string_lossy())))?;
    if !canonical.is_dir() {
        return Err(PtyError::InvalidCwd(format!(
            "not a directory: {}",
            cwd.to_string_lossy()
        )));
    }
    Ok(strip_windows_verbatim_prefix(canonical))
}

fn spawn_writer_thread(
    pty_id: String,
    mut writer: Box<dyn Write + Send>,
    rx: mpsc::Receiver<WriterCmd>,
) -> Result<(), PtyError> {
    thread::Builder::new()
        .name(format!("nexum-pty-writer-{pty_id}"))
        .spawn(move || {
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    WriterCmd::Write(bytes) => {
                        if writer.write_all(&bytes).is_err() {
                            break;
                        }
                        if writer.flush().is_err() {
                            break;
                        }
                    }
                    WriterCmd::Shutdown => break,
                }
            }
            drop(writer);
        })
        .map(|_| ())
        .map_err(|err| PtyError::SpawnFailed(format!("writer thread: {err}")))
}

fn cleanup_failed_child(mut child: Box<dyn portable_pty::Child + Send + Sync>) {
    let _ = child.kill();
    let _ = child.wait();
}

fn spawn_reader_thread(
    pty_id: String,
    mut reader: Box<dyn Read + Send>,
    output: Arc<Mutex<OutputState>>,
    reader_done_tx: mpsc::SyncSender<()>,
) -> Result<(), PtyError> {
    thread::Builder::new()
        .name(format!("nexum-pty-reader-{pty_id}"))
        .spawn(move || {
            let mut buf = [0u8; READ_BUFFER_BYTES];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let chunk = Bytes::copy_from_slice(&buf[..n]);
                        let mut state = output.lock().unwrap_or_else(|e| e.into_inner());
                        state.scrollback.push(&chunk);
                        let _ = state.output_tx.send(chunk);
                    }
                }
            }
            drop(reader);
            let _ = reader_done_tx.try_send(());
        })
        .map(|_| ())
        .map_err(|err| PtyError::SpawnFailed(format!("reader thread: {err}")))
}

fn spawn_waiter_thread(
    pty_id: String,
    mut child: Box<dyn portable_pty::Child + Send + Sync>,
    entry: Arc<PtyEntry>,
    reader_done_rx: mpsc::Receiver<()>,
) -> Result<(), PtyError> {
    thread::Builder::new()
        .name(format!("nexum-pty-waiter-{pty_id}"))
        .spawn(move || {
            let exit_code = match child.wait() {
                Ok(status) => i32::try_from(status.exit_code()).ok(),
                Err(_) => None,
            };
            drop(child);

            // まず killer と I/O ハンドルを解放して PTY / ConPTY へ EOF を通知し、
            // reader スレッドが末尾出力をドレインし終えるのを短時間待ってから終了通知を発火する
            entry.release_killer_handle();
            entry.release_io_handles();
            let _ = reader_done_rx.recv_timeout(READER_DRAIN_TIMEOUT);

            entry.mark_exited(exit_code);
        })
        .map(|_| ())
        .map_err(|err| PtyError::SpawnFailed(format!("waiter thread: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn クランプ関数が境界外のサイズを安全範囲へ収める() {
        assert_eq!(clamp_pty_size(0, 0), (1, 1));
        assert_eq!(clamp_pty_size(80, 24), (80, 24));
        assert_eq!(clamp_pty_size(999, 999), (500, 300));
    }

    #[test]
    fn シェル解決がホワイトリストの大文字小文字を正規化し不正値を拒否する() {
        assert_eq!(resolve_pty_shell(Some("PWSH")).as_deref(), Ok("pwsh"));
        assert_eq!(resolve_pty_shell(Some("Bash")).as_deref(), Ok("bash"));
        assert_eq!(resolve_pty_shell(Some("cmd")).as_deref(), Ok("cmd"));

        for invalid in [
            "",
            "/bin/sh",
            "C:\\Windows\\System32\\cmd.exe",
            "cmd /c whoami",
            "python",
            "../sh",
            "sh\n",
        ] {
            assert!(
                matches!(
                    resolve_pty_shell(Some(invalid)),
                    Err(PtyError::InvalidShell(_))
                ),
                "expected InvalidShell for {invalid:?}"
            );
        }
    }

    #[test]
    fn スクロールバックリングバッファが64kib境界と超過時切り詰めを正確に処理する() {
        let mut ring = ScrollbackRingBuffer::with_default_limit();
        assert_eq!(ring.capacity(), PTY_SCROLLBACK_LIMIT);
        assert!(ring.is_empty());

        let exact = vec![b'A'; PTY_SCROLLBACK_LIMIT];
        ring.push(&exact);
        assert_eq!(ring.len(), PTY_SCROLLBACK_LIMIT);
        assert_eq!(ring.snapshot().as_ref(), exact.as_slice());

        ring.push(b"TAIL");
        assert_eq!(ring.len(), PTY_SCROLLBACK_LIMIT);
        let snap = ring.snapshot();
        assert!(snap.ends_with(b"TAIL"));
        assert_eq!(&snap[..4], b"AAAA");

        let oversized = [vec![b'X'; 100], vec![b'Z'; PTY_SCROLLBACK_LIMIT]].concat();
        ring.push(&oversized);
        assert_eq!(ring.len(), PTY_SCROLLBACK_LIMIT);
        assert!(ring.snapshot().iter().all(|&b| b == b'Z'));
    }

    #[test]
    fn list_tracked_ptysが稼働中ルートpidを返し終了後にクリアする() {
        let mgr = PtyManager::new();
        let cwd = std::env::temp_dir();
        let info = mgr
            .create_pty("ws_test".to_owned(), cwd, 80, 24, None)
            .expect("create pty");

        let tracked = mgr.list_tracked_ptys(Some("ws_test"));
        assert_eq!(tracked.len(), 1);
        assert_eq!(tracked[0].info.pty_id, info.pty_id);
        assert!(
            tracked[0].root_pid.is_some_and(|pid| pid > 0),
            "expected non-zero root_pid for live PTY: {:?}",
            tracked[0]
        );
        assert!(tracked[0].session_id.is_none());

        assert!(mgr.list_tracked_ptys(Some("ws_other")).is_empty());

        let _ = mgr.kill(&info.pty_id);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let after = mgr.list_tracked_ptys(Some("ws_test"));
            if after
                .first()
                .is_some_and(|e| !e.info.alive && e.root_pid.is_none())
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for PTY to exit and clear root_pid: {after:?}"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
}
