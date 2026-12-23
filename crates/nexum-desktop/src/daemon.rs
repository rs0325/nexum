//! `nexumd` の稼働検出・自動起動・軽量ループバック HTTP/1.1 通信。

use std::fs;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nexum_contracts::{
    DaemonRuntimeInfo, HealthResponse, JSONRPC_VERSION, JsonRpcRequest, JsonRpcResponse,
    NexumBootstrapConfig, SystemInfoResult, SystemShutdownParams,
};
use nexum_core::daemon_lock::{
    EXIT_CODE_LOCK_CONFLICT, EXIT_CODE_PORT_IN_USE, probe_daemon_data_dir_lock,
};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::brand::{BrandConfig, simver};
use crate::state::current_epoch_ms;

/// 既存デーモン確認時の HTTP タイムアウト。
const HEALTH_CHECK_TIMEOUT: Duration = Duration::from_millis(500);

/// 既定ポート占有検知時の TCP プローブタイムアウト。
const PORT_CONFLICT_PROBE_TIMEOUT: Duration = Duration::from_millis(180);

/// 自動起動直後の高速ヘルスチェックポーリング間隔。
const STARTUP_FAST_POLL_INTERVAL: Duration = Duration::from_millis(5);

/// 高速ポーリングを行う初期回数（20 回 × 5 ms = 100 ms）。
const STARTUP_FAST_POLL_ATTEMPTS: usize = 20;

/// 初期高速ポーリング以降のヘルスチェックポーリング間隔。
const STARTUP_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// 自動起動時の最大待機時間。
const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);

/// 明示終了 RPC 送信時のタイムアウト。
const SHUTDOWN_RPC_TIMEOUT: Duration = Duration::from_secs(2);

/// 一般デーモン RPC 呼び出し時のタイムアウト。
const DAEMON_RPC_TIMEOUT: Duration = Duration::from_secs(3);

/// ループバック HTTP レスポンスの最大許容サイズ（256 KiB）。
const MAX_RESPONSE_BYTES: usize = 256 * 1024;

/// `daemon.json` の最大許容サイズ（16 KiB）。
pub(crate) const MAX_DAEMON_JSON_BYTES: u64 = 16 * 1024;

/// `daemon.token` の最大許容サイズ（4 KiB）。
pub(crate) const MAX_DAEMON_TOKEN_BYTES: u64 = 4 * 1024;

/// `data_dir_canon` 配下の通常ファイルを正規化パス・サイズ上限付きで安全に読み取る。
///
/// シンボリックリンクで `data_dir` 外を指すパスや、通常ファイル以外・サイズ超過ファイルは拒否する。
pub(crate) fn read_confined_regular_file(
    data_dir_canon: &Path,
    path: &Path,
    max_bytes: u64,
) -> Option<String> {
    use std::io::Read;

    let canon = fs::canonicalize(path).ok()?;
    if !canon.starts_with(data_dir_canon) {
        return None;
    }
    let meta = fs::metadata(&canon).ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }

    let file = fs::File::open(&canon).ok()?;
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if (bytes.len() as u64) > max_bytes {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// Windows でバックグラウンド起動時にコンソールウィンドウを表示しないフラグ。
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 既存デーモン確認時のプローブ結果。
#[derive(Debug, Clone)]
pub(crate) enum ExistingDaemonProbe {
    AbsentOrUnreachable,
    Matching {
        bootstrap: NexumBootstrapConfig,
        pid: u32,
    },
    VersionMismatch {
        bootstrap: NexumBootstrapConfig,
        running_version: String,
        pid: u32,
    },
}

/// 停止完了待機時のポーリング間隔。
const SHUTDOWN_WAIT_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// 停止完了確認時の軽量ヘルスチェックタイムアウト。
const SHUTDOWN_HEALTH_PROBE_TIMEOUT: Duration = Duration::from_millis(150);

/// 未準備子プロセスを `kill()` した後の最大回収待機時間。
const CHILD_REAP_TIMEOUT: Duration = Duration::from_secs(2);

/// 未準備子プロセスの回収待機ポーリング間隔。
const CHILD_REAP_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Windows 環境で `daemon.json` 削除後に OS プロセス／ファイルハンドル解放を待つ猶予時間。
#[cfg(target_os = "windows")]
const WINDOWS_HANDLE_RELEASE_GRACE: Duration = Duration::from_millis(250);

/// デーモン接続確立結果。
#[derive(Debug, Clone)]
pub struct DaemonSession {
    pub bootstrap: NexumBootstrapConfig,
    pub daemon_spawned: bool,
}

/// 隔離データディレクトリ指定時は稼働中の既定デーモン（既定ポート）と衝突しないよう一時ポート `0` を返す。
pub fn daemon_port_override_for_data_dir(brand: &BrandConfig, data_dir: &Path) -> Option<u16> {
    if crate::state::is_isolated_data_dir(data_dir, brand) {
        Some(0)
    } else {
        None
    }
}

/// 指定ポートが IPv4 / IPv6 ループバック上で既に他プロセスに占有されているかを短タイムアウトで検知する。
async fn is_loopback_port_in_use(port: u16) -> bool {
    if port == 0 {
        return false;
    }
    let v4 = SocketAddr::from(([127, 0, 0, 1], port));
    let v6 = SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port));
    let (res_v4, res_v6) = tokio::join!(
        tokio::time::timeout(PORT_CONFLICT_PROBE_TIMEOUT, TcpStream::connect(v4)),
        tokio::time::timeout(PORT_CONFLICT_PROBE_TIMEOUT, TcpStream::connect(v6)),
    );
    matches!(res_v4, Ok(Ok(_))) || matches!(res_v6, Ok(Ok(_)))
}

/// 既存稼働中の `nexumd` を再利用し、未起動または旧版であれば自動起動・入替する。
pub async fn ensure_daemon_running(
    brand: &BrandConfig,
    data_dir: &Path,
) -> io::Result<DaemonSession> {
    let expected_version = simver();
    if let ExistingDaemonProbe::Matching { bootstrap, .. } =
        probe_existing_daemon_for_brand(data_dir, expected_version, &brand.daemon_name).await
    {
        return Ok(DaemonSession {
            bootstrap,
            daemon_spawned: false,
        });
    }

    let binary = resolve_daemon_binary(brand)?;
    let port_override = daemon_port_override_for_data_dir(brand, data_dir);
    ensure_daemon_running_with_binary_for_brand(
        &binary,
        data_dir,
        port_override,
        expected_version,
        &brand.daemon_name,
        brand.default_daemon_port,
        STARTUP_TIMEOUT,
    )
    .await
}

/// 指定バイナリとタイムアウトでデーモンの再利用・旧版入替または自動起動を行う（結合テストからも利用可能）。
pub async fn ensure_daemon_running_with_binary(
    binary: &Path,
    data_dir: &Path,
    port_override: Option<u16>,
    expected_version: &str,
    timeout: Duration,
) -> io::Result<DaemonSession> {
    let brand = BrandConfig::load();
    ensure_daemon_running_with_binary_for_brand(
        binary,
        data_dir,
        port_override,
        expected_version,
        &brand.daemon_name,
        brand.default_daemon_port,
        timeout,
    )
    .await
}

/// 同一 `data_dir` の `daemon.lock` が保持されている間、ポート競合判定もスポーンも行わずに
/// 既存デーモンの起動完了またはロック解放まで待機する。
///
/// - `Ok(Some(session))`: 既存デーモンへ接続合流した。
/// - `Ok(None)`: ロックが解放された（または旧版停止が完了した）ため新規スポーンへ進める。
/// - `Err(TimedOut)` 等: タイムアウトまたは旧版停止失敗（外部プロセスは自己管理外のため kill しない）。
async fn wait_for_locked_daemon(
    data_dir: &Path,
    expected_version: &str,
    expected_daemon_name: &str,
    deadline: Instant,
    timeout: Duration,
) -> io::Result<Option<DaemonSession>> {
    let mut attempts = 0usize;
    while Instant::now() < deadline {
        match probe_existing_daemon_for_brand(data_dir, expected_version, expected_daemon_name)
            .await
        {
            ExistingDaemonProbe::Matching { bootstrap, .. } => {
                return Ok(Some(DaemonSession {
                    bootstrap,
                    daemon_spawned: false,
                }));
            }
            ExistingDaemonProbe::VersionMismatch {
                bootstrap,
                running_version,
                pid,
            } => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                stop_running_daemon_and_wait_for_pid(
                    data_dir,
                    Some(&bootstrap),
                    Some(pid),
                    true,
                    remaining,
                )
                .await
                .map_err(|err| {
                    io::Error::new(
                        err.kind(),
                        format!(
                            "failed to stop outdated daemon (running_version={running_version}, expected_version={expected_version}, pid={pid}): {err}"
                        ),
                    )
                })?;
                if let ExistingDaemonProbe::Matching { bootstrap, .. } =
                    probe_existing_daemon_for_brand(
                        data_dir,
                        expected_version,
                        expected_daemon_name,
                    )
                    .await
                {
                    return Ok(Some(DaemonSession {
                        bootstrap,
                        daemon_spawned: false,
                    }));
                }
                return Ok(None);
            }
            ExistingDaemonProbe::AbsentOrUnreachable => {}
        }

        if !probe_daemon_data_dir_lock(data_dir)? {
            return Ok(None);
        }

        let interval = if attempts < STARTUP_FAST_POLL_ATTEMPTS {
            STARTUP_FAST_POLL_INTERVAL
        } else {
            STARTUP_POLL_INTERVAL
        };
        attempts = attempts.saturating_add(1);
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        tokio::time::sleep(interval.min(remaining)).await;
    }

    if let ExistingDaemonProbe::Matching { bootstrap, .. } =
        probe_existing_daemon_for_brand(data_dir, expected_version, expected_daemon_name).await
    {
        return Ok(Some(DaemonSession {
            bootstrap,
            daemon_spawned: false,
        }));
    }

    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!(
            "timed out after {:?} waiting for lock-holding daemon in {}",
            timeout,
            data_dir.display()
        ),
    ))
}

/// 自身が起動した未準備子プロセスを停止し、有界時間内で終了回収する。
async fn reap_unready_child(child: &mut Child) -> io::Result<()> {
    if child.try_wait()?.is_some() {
        return Ok(());
    }
    match child.kill() {
        Ok(()) => {
            let reap_deadline = Instant::now() + CHILD_REAP_TIMEOUT;
            while Instant::now() < reap_deadline {
                if child.try_wait()?.is_some() {
                    return Ok(());
                }
                tokio::time::sleep(CHILD_REAP_POLL_INTERVAL).await;
            }
            if child.try_wait()?.is_some() {
                return Ok(());
            }
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "unready daemon child (pid={}) did not exit within {:?} after kill",
                    child.id(),
                    CHILD_REAP_TIMEOUT
                ),
            ))
        }
        Err(kill_err) => {
            if child.try_wait()?.is_some() {
                Ok(())
            } else {
                Err(io::Error::new(
                    kill_err.kind(),
                    format!(
                        "failed to kill unready daemon child (pid={}): {kill_err}",
                        child.id()
                    ),
                ))
            }
        }
    }
}

async fn ensure_daemon_running_with_binary_for_brand(
    binary: &Path,
    data_dir: &Path,
    port_override: Option<u16>,
    expected_version: &str,
    expected_daemon_name: &str,
    default_daemon_port: u16,
    timeout: Duration,
) -> io::Result<DaemonSession> {
    let deadline = Instant::now() + timeout;

    match probe_existing_daemon_for_brand(data_dir, expected_version, expected_daemon_name).await {
        ExistingDaemonProbe::Matching { bootstrap, .. } => {
            return Ok(DaemonSession {
                bootstrap,
                daemon_spawned: false,
            });
        }
        ExistingDaemonProbe::VersionMismatch {
            bootstrap,
            running_version,
            pid,
        } => {
            // 手動インストーラ更新やアップデート直後に旧版が残存していた場合も、
            // 稼働中ワーカーを中断させずに新版へ無停止バトンタッチするため preserve_workers=true を指定する。
            // 判定時の pid を固定し、既に別プロセスが新版へ交代済みであれば新版を誤停止しない。
            let remaining = deadline.saturating_duration_since(Instant::now());
            stop_running_daemon_and_wait_for_pid(
                data_dir,
                Some(&bootstrap),
                Some(pid),
                true,
                remaining,
            )
            .await
            .map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!(
                        "failed to stop outdated daemon (running_version={running_version}, expected_version={expected_version}, pid={pid}): {err}"
                    ),
                )
            })?;
            if let ExistingDaemonProbe::Matching { bootstrap, .. } =
                probe_existing_daemon_for_brand(data_dir, expected_version, expected_daemon_name)
                    .await
            {
                return Ok(DaemonSession {
                    bootstrap,
                    daemon_spawned: false,
                });
            }
        }
        ExistingDaemonProbe::AbsentOrUnreachable => {
            // 同一 data_dir の daemon.lock が保持中であれば、初期化中または終了処理中の既存デーモンを待機する。
            if probe_daemon_data_dir_lock(data_dir)?
                && let Some(session) = wait_for_locked_daemon(
                    data_dir,
                    expected_version,
                    expected_daemon_name,
                    deadline,
                    timeout,
                )
                .await?
            {
                return Ok(session);
            }
        }
    }

    // ロック未保持を確認した後にのみ、他アプリによる既定ポート占有を検知して一時ポートへフォールバックする。
    let mut effective_port = port_override;
    if effective_port.is_none()
        && !probe_daemon_data_dir_lock(data_dir)?
        && is_loopback_port_in_use(default_daemon_port).await
    {
        effective_port = Some(0);
    }

    let mut child = spawn_daemon_process(binary, data_dir, effective_port)?;
    let mut ephemeral_fallback_tried = effective_port == Some(0);

    let mut attempts = 0usize;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            if status.code() == Some(i32::from(EXIT_CODE_LOCK_CONFLICT)) {
                // 同時起動競合で別 nexumd が先に daemon.lock を獲得したため --port 0 リトライせず合流待機する。
                if let Some(session) = wait_for_locked_daemon(
                    data_dir,
                    expected_version,
                    expected_daemon_name,
                    deadline,
                    timeout,
                )
                .await?
                {
                    return Ok(session);
                }
                if let ExistingDaemonProbe::Matching { bootstrap, .. } =
                    probe_existing_daemon_for_brand(
                        data_dir,
                        expected_version,
                        expected_daemon_name,
                    )
                    .await
                {
                    return Ok(DaemonSession {
                        bootstrap,
                        daemon_spawned: false,
                    });
                }
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "daemon exited with lock conflict (code {EXIT_CODE_LOCK_CONFLICT}) and lock-holding daemon did not become ready in {}",
                        data_dir.display()
                    ),
                ));
            }

            if status.code() == Some(i32::from(EXIT_CODE_PORT_IN_USE))
                && !ephemeral_fallback_tried
                && !probe_daemon_data_dir_lock(data_dir)?
            {
                ephemeral_fallback_tried = true;
                child = spawn_daemon_process(binary, data_dir, Some(0))?;
                attempts = 0;
                continue;
            }

            return Err(io::Error::other(format!(
                "daemon process exited prematurely with status {status}"
            )));
        }
        if let ExistingDaemonProbe::Matching { bootstrap, pid } =
            probe_existing_daemon_for_brand(data_dir, expected_version, expected_daemon_name).await
        {
            return Ok(DaemonSession {
                bootstrap,
                daemon_spawned: pid == child.id(),
            });
        }
        let interval = if attempts < STARTUP_FAST_POLL_ATTEMPTS {
            STARTUP_FAST_POLL_INTERVAL
        } else {
            STARTUP_POLL_INTERVAL
        };
        attempts = attempts.saturating_add(1);
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        tokio::time::sleep(interval.min(remaining)).await;
    }

    // タイムアウト直前に準備完了していた場合の最終確認を行う。
    if let ExistingDaemonProbe::Matching { bootstrap, pid } =
        probe_existing_daemon_for_brand(data_dir, expected_version, expected_daemon_name).await
    {
        return Ok(DaemonSession {
            bootstrap,
            daemon_spawned: pid == child.id(),
        });
    }

    // 自身が起動した未準備 child が生存している場合は daemon.lock / ポートのリークを防ぐため有界待機で停止・回収する。
    if let Err(reap_err) = reap_unready_child(&mut child).await {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "timed out after {:?} waiting for daemon health in {} (cleanup error: {reap_err})",
                timeout,
                data_dir.display()
            ),
        ));
    }

    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!(
            "timed out after {:?} waiting for daemon health in {}",
            timeout,
            data_dir.display()
        ),
    ))
}

/// `<data_dir>/daemon.json` と `daemon.token` を厳格に検証・読み取り、接続情報と PID を返す。
fn read_existing_daemon_metadata(data_dir: &Path) -> Option<(NexumBootstrapConfig, u32)> {
    let data_dir_canon = fs::canonicalize(data_dir).ok()?;
    let info_path = data_dir.join("daemon.json");
    let info_text = read_confined_regular_file(&data_dir_canon, &info_path, MAX_DAEMON_JSON_BYTES)?;
    let info: DaemonRuntimeInfo = serde_json::from_str(&info_text).ok()?;

    // http_url と ws_url のスキーム・ループバック・ホスト・ポート・パスを厳格検証する。
    let http_ep = parse_loopback_http_url(&info.http_url).ok()?;
    let ws_ep = parse_loopback_ws_url(&info.ws_url).ok()?;
    if http_ep.canonical_host != ws_ep.canonical_host || http_ep.port != ws_ep.port {
        return None;
    }

    // token_path が data_dir/daemon.token であることを正規化パスで検証する。
    let expected_token_path = fs::canonicalize(data_dir.join("daemon.token")).ok()?;
    let actual_token_path = fs::canonicalize(Path::new(&info.token_path)).ok()?;
    if !actual_token_path.starts_with(&data_dir_canon) || actual_token_path != expected_token_path {
        return None;
    }

    let token =
        read_confined_regular_file(&data_dir_canon, &actual_token_path, MAX_DAEMON_TOKEN_BYTES)?;
    if !is_valid_bearer_token(&token) {
        return None;
    }

    Some((
        NexumBootstrapConfig {
            daemon_http_url: info.http_url,
            daemon_ws_url: info.ws_url,
            auth_token: token,
            launched_at_epoch_ms: Some(current_epoch_ms()),
        },
        info.pid,
    ))
}

/// 既存稼働デーモンの疎通・認証付き識別（`system.info`）・バージョン一致性をプローブする。
pub(crate) async fn probe_existing_daemon(
    data_dir: &Path,
    expected_version: &str,
) -> ExistingDaemonProbe {
    let brand = BrandConfig::load();
    probe_existing_daemon_for_brand(data_dir, expected_version, &brand.daemon_name).await
}

async fn probe_existing_daemon_for_brand(
    data_dir: &Path,
    expected_version: &str,
    expected_daemon_name: &str,
) -> ExistingDaemonProbe {
    let Some((bootstrap, pid)) = read_existing_daemon_metadata(data_dir) else {
        return ExistingDaemonProbe::AbsentOrUnreachable;
    };

    let Ok(health) = fetch_health(&bootstrap.daemon_http_url, HEALTH_CHECK_TIMEOUT).await else {
        return ExistingDaemonProbe::AbsentOrUnreachable;
    };
    if health.status != "ok" {
        return ExistingDaemonProbe::AbsentOrUnreachable;
    }

    let Ok(info) = fetch_system_info(&bootstrap, HEALTH_CHECK_TIMEOUT).await else {
        return ExistingDaemonProbe::AbsentOrUnreachable;
    };
    if info.daemon_name != expected_daemon_name {
        return ExistingDaemonProbe::AbsentOrUnreachable;
    }

    if health.version == expected_version && info.version == expected_version {
        ExistingDaemonProbe::Matching { bootstrap, pid }
    } else {
        ExistingDaemonProbe::VersionMismatch {
            bootstrap,
            running_version: info.version,
            pid,
        }
    }
}

/// `<data_dir>/daemon.json` とトークンを厳格に検証・読み取り、`/health` が正常かつバージョン一致なら起動設定を返す。
pub async fn try_connect_existing(
    data_dir: &Path,
    expected_version: &str,
) -> Option<NexumBootstrapConfig> {
    match probe_existing_daemon(data_dir, expected_version).await {
        ExistingDaemonProbe::Matching { bootstrap, .. } => Some(bootstrap),
        ExistingDaemonProbe::AbsentOrUnreachable | ExistingDaemonProbe::VersionMismatch { .. } => {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DaemonJsonClearState {
    StillOwned,
    Cleared,
    ReplacedByOtherPid,
}

/// `<data_dir>/daemon.json` が削除されたか、別 PID に置き換わったかを判定する。
fn daemon_json_clear_state(data_dir: &Path, expected_pid: Option<u32>) -> DaemonJsonClearState {
    let info_path = data_dir.join("daemon.json");
    match fs::symlink_metadata(&info_path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return DaemonJsonClearState::Cleared,
        Err(_) => return DaemonJsonClearState::StillOwned,
        Ok(_) => {}
    }

    let Ok(data_dir_canon) = fs::canonicalize(data_dir) else {
        return DaemonJsonClearState::StillOwned;
    };
    let Some(raw) = read_confined_regular_file(&data_dir_canon, &info_path, MAX_DAEMON_JSON_BYTES)
    else {
        return if matches!(
            fs::symlink_metadata(&info_path),
            Err(err) if err.kind() == io::ErrorKind::NotFound
        ) {
            DaemonJsonClearState::Cleared
        } else {
            DaemonJsonClearState::StillOwned
        };
    };

    match (
        expected_pid,
        serde_json::from_str::<DaemonRuntimeInfo>(&raw),
    ) {
        (Some(old_pid), Ok(info)) if info.pid != old_pid => {
            DaemonJsonClearState::ReplacedByOtherPid
        }
        _ => DaemonJsonClearState::StillOwned,
    }
}

/// 稼働中の `nexumd` へ `system.shutdown` を送信し、`/health` 不達かつ `daemon.json` 削除（＋`daemon.lock` 解放）／別 PID 化まで待機する。
///
/// `preserve_workers` が `true` の場合は稼働中ワーカー（セッション・PTY）をデタッチ維持したまま `nexumd` 本体のみを終了させる。
/// デーモンが未起動・既に不達の場合は `Ok(false)` を返す。停止完了を確認できた場合は `Ok(true)` を返す。
pub async fn stop_running_daemon_and_wait(
    data_dir: &Path,
    fallback_bootstrap: Option<&NexumBootstrapConfig>,
    preserve_workers: bool,
    timeout: Duration,
) -> io::Result<bool> {
    stop_running_daemon_and_wait_for_pid(
        data_dir,
        fallback_bootstrap,
        None,
        preserve_workers,
        timeout,
    )
    .await
}

async fn stop_running_daemon_and_wait_for_pid(
    data_dir: &Path,
    fallback_bootstrap: Option<&NexumBootstrapConfig>,
    target_pid: Option<u32>,
    preserve_workers: bool,
    timeout: Duration,
) -> io::Result<bool> {
    let (bootstrap, expected_pid) = match (target_pid, read_existing_daemon_metadata(data_dir)) {
        // 判定時に特定した旧版 PID と現在の daemon.json の PID が異なる場合は、
        // 既に新版へ交代済みのため shutdown_daemon を送らず終了する。
        (Some(expected), Some((_, disk_pid))) if disk_pid != expected => return Ok(false),
        (Some(expected), Some((cfg, _))) => (cfg, Some(expected)),
        (Some(expected), None) => match fallback_bootstrap {
            Some(cfg) => (cfg.clone(), Some(expected)),
            None => return Ok(false),
        },
        (None, Some((cfg, pid))) => (cfg, Some(pid)),
        (None, None) => match fallback_bootstrap {
            Some(cfg) => (cfg.clone(), None),
            None => return Ok(false),
        },
    };

    if fetch_health(&bootstrap.daemon_http_url, SHUTDOWN_HEALTH_PROBE_TIMEOUT)
        .await
        .is_err()
    {
        return Ok(false);
    }

    if let Err(err) = shutdown_daemon(&bootstrap, preserve_workers).await {
        let health_unreachable =
            fetch_health(&bootstrap.daemon_http_url, SHUTDOWN_HEALTH_PROBE_TIMEOUT)
                .await
                .is_err();
        if !health_unreachable {
            return Err(err);
        }
    }

    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let health_down = fetch_health(&bootstrap.daemon_http_url, SHUTDOWN_HEALTH_PROBE_TIMEOUT)
            .await
            .is_err();
        let clear_state = daemon_json_clear_state(data_dir, expected_pid);
        let ready = match clear_state {
            DaemonJsonClearState::Cleared => {
                health_down && !probe_daemon_data_dir_lock(data_dir).unwrap_or(false)
            }
            DaemonJsonClearState::ReplacedByOtherPid => health_down,
            DaemonJsonClearState::StillOwned => false,
        };
        if ready {
            #[cfg(target_os = "windows")]
            tokio::time::sleep(WINDOWS_HANDLE_RELEASE_GRACE).await;
            return Ok(true);
        }
        tokio::time::sleep(SHUTDOWN_WAIT_POLL_INTERVAL).await;
    }

    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!(
            "timed out after {:?} waiting for daemon shutdown in {}",
            timeout,
            data_dir.display()
        ),
    ))
}

/// 開発ビルド時のフォールバック用デーモンバイナリ名。
#[cfg(target_os = "windows")]
const FALLBACK_DAEMON_BINARY_NAME: &str = "nexumd.exe";
#[cfg(not(target_os = "windows"))]
const FALLBACK_DAEMON_BINARY_NAME: &str = "nexumd";

/// 指定ディレクトリ群からブランド既定デーモンバイナリを第一候補として探索し、
/// 未存在時は開発ビルド用 `nexumd`（Windows は `nexumd.exe`）へフォールバックする。
pub(crate) fn resolve_daemon_binary_in_dirs(
    brand: &BrandConfig,
    search_dirs: &[&Path],
) -> Option<PathBuf> {
    let primary_name = brand.daemon_binary_name();
    if let Some(found) = search_dirs
        .iter()
        .map(|dir| dir.join(&primary_name))
        .find(|path| path.is_file())
    {
        return Some(found);
    }

    if primary_name != FALLBACK_DAEMON_BINARY_NAME
        && let Some(found) = search_dirs
            .iter()
            .map(|dir| dir.join(FALLBACK_DAEMON_BINARY_NAME))
            .find(|path| path.is_file())
    {
        return Some(found);
    }

    None
}

/// `nexumd` バイナリのパスを同一実行ディレクトリ（または開発時の親ディレクトリ）から解決する。
///
/// リリース配布物では `brand.daemon_binary_name()` を第一候補とし、開発ビルド環境で
/// リネーム済みバイナリが未存在の場合は Cargo ターゲット既定の `nexumd[.exe]` へフォールバックする。
pub fn resolve_daemon_binary(brand: &BrandConfig) -> io::Result<PathBuf> {
    let exe_name = brand.daemon_binary_name();
    let current_exe = std::env::current_exe()?;
    let exe_dir = current_exe
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "current_exe has no parent"))?;

    let mut search_dirs = vec![exe_dir];
    if let Some(parent) = exe_dir.parent() {
        search_dirs.push(parent);
    }

    resolve_daemon_binary_in_dirs(brand, &search_dirs).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "could not locate daemon binary '{exe_name}' (or fallback '{FALLBACK_DAEMON_BINARY_NAME}') near {}",
                exe_dir.display()
            ),
        )
    })
}

fn spawn_daemon_process(
    binary: &Path,
    data_dir: &Path,
    port_override: Option<u16>,
) -> io::Result<Child> {
    let mut cmd = Command::new(binary);
    cmd.arg("--data-dir")
        .arg(data_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    if let Some(port) = port_override {
        cmd.arg("--port").arg(port.to_string());
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    cmd.spawn()
}

/// `GET /health` を呼び出して応答をデシリアライズする。
pub async fn fetch_health(base_http_url: &str, timeout: Duration) -> io::Result<HealthResponse> {
    let (status, body) =
        loopback_http_request(base_http_url, "GET", "/health", None, None, timeout).await?;
    if status != 200 {
        return Err(io::Error::other(format!(
            "health endpoint returned HTTP {status}"
        )));
    }
    serde_json::from_slice(&body)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, format!("invalid health: {err}")))
}

/// `POST /api/rpc` で認証付き `system.info` を呼び出し、対象プロセスが自ブランドのデーモンかを検証する。
async fn fetch_system_info(
    bootstrap: &NexumBootstrapConfig,
    timeout: Duration,
) -> io::Result<SystemInfoResult> {
    let req = JsonRpcRequest {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        id: Value::from(1),
        method: "system.info".to_owned(),
        params: None,
    };
    let payload = serde_json::to_vec(&req)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;

    let (status, body) = loopback_http_request(
        &bootstrap.daemon_http_url,
        "POST",
        "/api/rpc",
        Some(&bootstrap.auth_token),
        Some(&payload),
        timeout,
    )
    .await?;

    if status != 200 {
        return Err(io::Error::other(format!(
            "system.info returned HTTP {status}"
        )));
    }

    let resp: JsonRpcResponse = serde_json::from_slice(&body).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid system.info response: {err}"),
        )
    })?;
    if let Some(err) = resp.error {
        return Err(io::Error::other(format!(
            "system.info failed: {}",
            err.message
        )));
    }
    let result = resp.result.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "system.info returned empty result",
        )
    })?;
    serde_json::from_value(result).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid system.info result: {err}"),
        )
    })
}

/// `POST /api/rpc` で `system.shutdown` を送信し、デーモンをグレースフル終了させる。
///
/// `preserve_workers` が `true` の場合は稼働中ワーカーを停止せずデタッチしたまま `nexumd` 本体のみを終了する。
pub async fn shutdown_daemon(
    bootstrap: &NexumBootstrapConfig,
    preserve_workers: bool,
) -> io::Result<JsonRpcResponse> {
    let params = serde_json::to_value(SystemShutdownParams {
        preserve_workers: Some(preserve_workers),
    })
    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;
    let req = JsonRpcRequest {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        id: Value::from(1),
        method: "system.shutdown".to_owned(),
        params: Some(params),
    };
    let payload = serde_json::to_vec(&req)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;

    let (status, body) = loopback_http_request(
        &bootstrap.daemon_http_url,
        "POST",
        "/api/rpc",
        Some(&bootstrap.auth_token),
        Some(&payload),
        SHUTDOWN_RPC_TIMEOUT,
    )
    .await?;

    if status != 200 {
        return Err(io::Error::other(format!(
            "system.shutdown returned HTTP {status}"
        )));
    }

    serde_json::from_slice(&body).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid rpc response: {err}"),
        )
    })
}

/// `POST /api/rpc` で認証付き JSON-RPC リクエストを送信し、`result` を指定型へデシリアライズする。
pub async fn call_daemon_rpc<P, R>(
    bootstrap: &NexumBootstrapConfig,
    method: &str,
    params: Option<&P>,
) -> io::Result<R>
where
    P: serde::Serialize,
    R: serde::de::DeserializeOwned,
{
    let params_val = match params {
        Some(p) => Some(
            serde_json::to_value(p)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?,
        ),
        None => None,
    };
    let req = JsonRpcRequest {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        id: Value::from(1),
        method: method.to_owned(),
        params: params_val,
    };
    let payload = serde_json::to_vec(&req)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;

    let (status, body) = loopback_http_request(
        &bootstrap.daemon_http_url,
        "POST",
        "/api/rpc",
        Some(&bootstrap.auth_token),
        Some(&payload),
        DAEMON_RPC_TIMEOUT,
    )
    .await?;

    if status != 200 {
        return Err(io::Error::other(format!(
            "daemon RPC '{method}' returned HTTP {status}"
        )));
    }

    let resp: JsonRpcResponse = serde_json::from_slice(&body).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid rpc response for '{method}': {err}"),
        )
    })?;

    if let Some(err) = resp.error {
        return Err(io::Error::other(format!(
            "daemon RPC '{method}' failed: {}",
            err.message
        )));
    }

    let result = resp.result.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("daemon RPC '{method}' returned empty result"),
        )
    })?;

    serde_json::from_value(result).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("failed to decode rpc result for '{method}': {err}"),
        )
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LoopbackEndpoint {
    connect_addr: String,
    host_header: String,
    canonical_host: String,
    port: u16,
}

fn is_valid_bearer_token(token: &str) -> bool {
    !token.is_empty()
        && token
            .chars()
            .all(|c| !c.is_ascii_control() && !c.is_whitespace())
}

fn parse_loopback_http_url(base_url: &str) -> io::Result<LoopbackEndpoint> {
    let (ep, path) = parse_loopback_endpoint(base_url, "http")?;
    if !path.is_empty() && path != "/" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unexpected path in daemon HTTP URL: {base_url}"),
        ));
    }
    Ok(ep)
}

fn parse_loopback_ws_url(ws_url: &str) -> io::Result<LoopbackEndpoint> {
    let (ep, path) = parse_loopback_endpoint(ws_url, "ws")?;
    if path != "/ws" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("daemon WS URL path must be /ws: {ws_url}"),
        ));
    }
    Ok(ep)
}

/// ループバック URL (`http`/`ws` × `127.0.0.1` / `localhost` / `[::1]`) を厳格解析する。
fn parse_loopback_endpoint<'a>(
    url: &'a str,
    expected_scheme: &str,
) -> io::Result<(LoopbackEndpoint, &'a str)> {
    let prefix = format!("{expected_scheme}://");
    let rest = url.strip_prefix(&prefix).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unsupported daemon URL scheme: {url}"),
        )
    })?;

    if rest.contains(['@', '?', '#'])
        || rest
            .chars()
            .any(|c| c.is_ascii_control() || c.is_whitespace())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("daemon URL contains disallowed characters: {url}"),
        ));
    }

    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };

    let (connect_host, canonical_host, port_str) = if let Some(p) = authority.strip_prefix("[::1]:")
    {
        ("[::1]", "[::1]", p)
    } else if let Some(p) = authority.strip_prefix("127.0.0.1:") {
        ("127.0.0.1", "127.0.0.1", p)
    } else if let Some(p) = authority.strip_prefix("localhost:") {
        ("127.0.0.1", "localhost", p)
    } else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing non-loopback daemon URL: {url}"),
        ));
    };

    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid port in daemon URL: {url}"),
        ));
    }

    let port: u16 = port_str.parse().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid port in daemon URL: {url}"),
        )
    })?;
    if port == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("port must be greater than 0 in daemon URL: {url}"),
        ));
    }

    Ok((
        LoopbackEndpoint {
            connect_addr: format!("{connect_host}:{port}"),
            host_header: format!("{canonical_host}:{port}"),
            canonical_host: canonical_host.to_owned(),
            port,
        },
        path,
    ))
}

async fn loopback_http_request(
    base_url: &str,
    method: &str,
    path: &str,
    bearer_token: Option<&str>,
    body: Option<&[u8]>,
    timeout: Duration,
) -> io::Result<(u16, Vec<u8>)> {
    let ep = parse_loopback_http_url(base_url)?;
    if let Some(token) = bearer_token
        && !is_valid_bearer_token(token)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid bearer token",
        ));
    }
    let body_bytes = body.unwrap_or(&[]);

    tokio::time::timeout(timeout, async move {
        let mut stream = TcpStream::connect(&ep.connect_addr).await?;
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n",
            ep.host_header
        );
        if let Some(token) = bearer_token {
            request.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        if !body_bytes.is_empty() {
            request.push_str("Content-Type: application/json\r\n");
            request.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
        }
        request.push_str("\r\n");

        stream.write_all(request.as_bytes()).await?;
        if !body_bytes.is_empty() {
            stream.write_all(body_bytes).await?;
        }
        stream.flush().await?;

        let mut raw = Vec::new();
        stream
            .take((MAX_RESPONSE_BYTES + 1) as u64)
            .read_to_end(&mut raw)
            .await?;
        if raw.len() > MAX_RESPONSE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "loopback HTTP response exceeded size limit",
            ));
        }
        parse_http_response(&raw)
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "loopback HTTP request timed out"))?
}

fn parse_http_response(raw: &[u8]) -> io::Result<(u16, Vec<u8>)> {
    if raw.len() > MAX_RESPONSE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "loopback HTTP response exceeded size limit",
        ));
    }

    let sep = b"\r\n\r\n";
    let header_end = raw
        .windows(sep.len())
        .position(|w| w == sep)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed HTTP response"))?;

    let header_text = std::str::from_utf8(&raw[..header_end])
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let mut lines = header_text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "empty HTTP status line"))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing HTTP status code"))?
        .parse()
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;

    let mut is_chunked = false;
    let mut content_length: Option<usize> = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name_lower = name.trim().to_ascii_lowercase();
            let value_trimmed = value.trim();
            if name_lower == "transfer-encoding"
                && value_trimmed.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            } else if name_lower == "content-length" {
                let parsed = value_trimmed.parse::<usize>().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "invalid Content-Length header")
                })?;
                content_length = Some(parsed);
            }
        }
    }

    let body_slice = &raw[header_end + sep.len()..];
    let body = if is_chunked {
        decode_chunked_body(body_slice)?
    } else if let Some(len) = content_length {
        if body_slice.len() < len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated HTTP response body",
            ));
        }
        body_slice[..len].to_vec()
    } else {
        body_slice.to_vec()
    };

    Ok((status, body))
}

fn decode_chunked_body(input: &[u8]) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    let mut saw_terminator = false;
    while pos < input.len() {
        let rem = &input[pos..];
        let line_end = rem
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid chunk header"))?;
        let size_str = std::str::from_utf8(&rem[..line_end])
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        let size_hex = size_str.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        pos += line_end + 2;
        if size == 0 {
            saw_terminator = true;
            break;
        }
        let end = pos
            .checked_add(size)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "chunk size overflow"))?;
        if end > input.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated chunk body",
            ));
        }
        out.extend_from_slice(&input[pos..end]);
        pos = end;
        let next_pos = pos
            .checked_add(2)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "chunk framing overflow"))?;
        if input.get(pos..next_pos) != Some(b"\r\n") {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "missing CRLF after chunk body",
            ));
        }
        pos = next_pos;
    }

    if !saw_terminator {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "missing terminating chunk",
        ));
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_loopback_rejects_invalid_ports_and_normalizes_host() {
        assert!(parse_loopback_http_url("http://127.0.0.1:+47820").is_err());
        assert!(parse_loopback_http_url("http://127.0.0.1:0").is_err());
        assert!(parse_loopback_http_url("http://127.0.0.1:abc").is_err());
        assert!(parse_loopback_http_url("http://evil.example:47820").is_err());
        assert!(parse_loopback_http_url("https://127.0.0.1:47820").is_err());
        assert!(parse_loopback_http_url("http://user@127.0.0.1:47820").is_err());
        assert!(parse_loopback_http_url("http://127.0.0.1:47820?x=1").is_err());
        assert!(parse_loopback_http_url("http://127.0.0.1:47820#frag").is_err());

        let v4 = parse_loopback_http_url("http://127.0.0.1:47820/").expect("ipv4");
        assert_eq!(v4.connect_addr, "127.0.0.1:47820");
        assert_eq!(v4.host_header, "127.0.0.1:47820");

        let local = parse_loopback_http_url("http://localhost:47820").expect("localhost");
        assert_eq!(local.connect_addr, "127.0.0.1:47820");
        assert_eq!(local.host_header, "localhost:47820");

        let v6 = parse_loopback_http_url("http://[::1]:47820").expect("ipv6");
        assert_eq!(v6.connect_addr, "[::1]:47820");
        assert_eq!(v6.host_header, "[::1]:47820");

        let ws = parse_loopback_ws_url("ws://127.0.0.1:47820/ws").expect("ws");
        assert_eq!(ws.canonical_host, "127.0.0.1");
        assert_eq!(ws.port, 47820);
        assert!(parse_loopback_ws_url("ws://127.0.0.1:47820/other").is_err());
        assert!(parse_loopback_ws_url("ws://127.0.0.1:47820/ws?token=abc").is_err());
        assert!(parse_loopback_ws_url("ws://127.0.0.1:47820/ws#h").is_err());
        assert!(parse_loopback_ws_url("wss://127.0.0.1:47820/ws").is_err());
    }

    #[test]
    fn bearer_token_validation_rejects_crlf_and_whitespace() {
        assert!(is_valid_bearer_token("deadbeef01234567"));
        assert!(!is_valid_bearer_token(""));
        assert!(!is_valid_bearer_token("abc\r\nX-Evil: 1"));
        assert!(!is_valid_bearer_token("abc\n"));
        assert!(!is_valid_bearer_token("abc def"));
        assert!(!is_valid_bearer_token("abc\tdef"));
        assert!(!is_valid_bearer_token("abc\0def"));
    }

    #[test]
    fn chunked_decoder_rejects_overflow_and_missing_terminator() {
        let err = decode_chunked_body(b"ffffffffffffffff\r\nabcd\r\n0\r\n\r\n")
            .expect_err("must reject overflow");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let err = decode_chunked_body(b"4\r\nabcd\r\n")
            .expect_err("must reject missing terminating chunk");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

        let err = decode_chunked_body(b"4\r\nab").expect_err("must reject truncated chunk body");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

        let decoded = decode_chunked_body(b"2\r\nhi\r\n0\r\n\r\n").expect("valid chunked body");
        assert_eq!(decoded, b"hi");
    }

    #[test]
    fn http_response_rejects_truncated_content_length_and_oversized_body() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n12345";
        let err = parse_http_response(raw).expect_err("must reject truncated body");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

        let mut oversized = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
        oversized.resize(MAX_RESPONSE_BYTES + 1, b'a');
        let err = parse_http_response(&oversized).expect_err("must reject oversized response");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn resolve_daemon_binary_prefers_brand_name_and_falls_back_to_dev_nexumd() {
        let base =
            std::env::temp_dir().join(format!("nexum-daemon-resolve-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).expect("create temp dir");

        let fork_brand = BrandConfig {
            app_name: "AcmeForge".to_owned(),
            cli_name: "acmeforge".to_owned(),
            daemon_name: "acmeforged".to_owned(),
            bundle_identifier: "com.example.acmeforge".to_owned(),
            repo_url: "https://example.com/acmeforge".to_owned(),
            data_dir_name: "acmeforge".to_owned(),
            default_daemon_port: 48920,
            updater_pubkey: None,
            updater_endpoint: None,
        };

        // どちらも未存在なら None
        assert!(resolve_daemon_binary_in_dirs(&fork_brand, &[base.as_path()]).is_none());

        // 開発ビルド用 nexumd[.exe] のみ存在時はフォールバックで解決する
        let fallback_path = base.join(FALLBACK_DAEMON_BINARY_NAME);
        fs::write(&fallback_path, b"dev").expect("write fallback binary");
        assert_eq!(
            resolve_daemon_binary_in_dirs(&fork_brand, &[base.as_path()]),
            Some(fallback_path.clone())
        );

        // ブランド名バイナリが存在する場合は第一候補として優先する
        let brand_path = base.join(fork_brand.daemon_binary_name());
        fs::write(&brand_path, b"branded").expect("write brand binary");
        assert_eq!(
            resolve_daemon_binary_in_dirs(&fork_brand, &[base.as_path()]),
            Some(brand_path)
        );

        let _ = fs::remove_dir_all(&base);
    }
}
