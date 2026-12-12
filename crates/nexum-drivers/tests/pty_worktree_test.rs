//! Issue #14: ローカル PTY 管理および Git worktree 非同期ラッパーの統合テスト。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use nexum_core::id::new_id;
use nexum_core::security::strip_windows_verbatim_prefix;
use nexum_drivers::pty::{
    PTY_MAX_COLS, PTY_MAX_ROWS, PTY_MAX_WRITE_BYTES, PTY_SCROLLBACK_LIMIT, PtyError,
    PtyLifecycleEvent, PtyManager, ScrollbackRingBuffer,
};
use nexum_drivers::worktree::{
    GitWorktreeManager, MAX_WORKTREE_DIFF_BYTES, WorktreeError, parse_worktree_porcelain,
};
use tokio::sync::broadcast::error::RecvError;
use tokio::time::{Instant, timeout};

/// テスト終了時に一時ディレクトリを確実に削除する RAII ガード。
struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("nexum-drv-test-{label}-{}", new_id("tmp")));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self { path: dir }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn run_git_sync(cwd: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .output()
        .expect("spawn git");
    assert!(
        output.status.success(),
        "git {:?} failed: stdout={}, stderr={}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn init_test_git_repo(dir: &Path) {
    run_git_sync(dir, &["init"]);
    run_git_sync(dir, &["config", "user.name", "Nexum Test"]);
    run_git_sync(dir, &["config", "user.email", "nexum-test@example.invalid"]);
    fs::write(dir.join("README.md"), "nexum worktree test\n").expect("write README");
    run_git_sync(dir, &["add", "README.md"]);
    run_git_sync(dir, &["commit", "-m", "chore: initial commit"]);
}

fn normalize_cmp(path: &Path) -> String {
    let norm = fs::canonicalize(path)
        .map(strip_windows_verbatim_prefix)
        .unwrap_or_else(|_| strip_windows_verbatim_prefix(path.to_path_buf()));
    #[cfg(windows)]
    {
        norm.to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        norm.to_string_lossy().into_owned()
    }
}

#[tokio::test]
async fn git_worktree正常系_検出と一覧と新規既存ブランチ作成と削除が動作する() {
    let temp = TempDirGuard::new("wt-ok");
    let repo_dir = temp.path().join("repo");
    let non_git_dir = temp.path().join("non-git");
    let worktrees_root = temp.path().join("worktrees");
    fs::create_dir_all(&repo_dir).expect("create repo_dir");
    fs::create_dir_all(&non_git_dir).expect("create non_git_dir");
    init_test_git_repo(&repo_dir);

    let manager = GitWorktreeManager::new();
    let ws_id = "ws_test_01";

    // Git リポジトリ検出
    assert!(
        manager
            .is_git_repository(&repo_dir)
            .await
            .expect("is_git_repository repo")
    );
    assert!(
        !manager
            .is_git_repository(&non_git_dir)
            .await
            .expect("is_git_repository non-git")
    );

    // 初期 worktree 一覧にメイン worktree が含まれる
    let initial = manager
        .list_worktrees(&repo_dir)
        .await
        .expect("list initial worktrees");
    assert_eq!(initial.len(), 1);
    assert!(initial[0].is_main);
    assert_eq!(
        normalize_cmp(Path::new(&initial[0].path)),
        normalize_cmp(&repo_dir)
    );

    // 新規ブランチ worktree 作成（create_branch: true）
    let created_new = manager
        .create_worktree(
            &repo_dir,
            &worktrees_root,
            ws_id,
            "feature/issue-14-new",
            Some("HEAD"),
            true,
        )
        .await
        .expect("create new branch worktree");
    assert!(!created_new.is_main);
    assert_eq!(created_new.branch.as_deref(), Some("feature/issue-14-new"));
    let expected_ws_dir = normalize_cmp(&worktrees_root.join(ws_id));
    assert!(
        normalize_cmp(Path::new(&created_new.path)).starts_with(&expected_ws_dir),
        "created worktree must be confined under <worktrees_root>/<workspace_id>: {}",
        created_new.path
    );

    // 既存ブランチ worktree 作成（create_branch: false）
    run_git_sync(&repo_dir, &["branch", "feature/existing-branch"]);
    let created_existing = manager
        .create_worktree(
            &repo_dir,
            &worktrees_root,
            ws_id,
            "feature/existing-branch",
            None,
            false,
        )
        .await
        .expect("create existing branch worktree");
    assert!(!created_existing.is_main);
    assert_eq!(
        created_existing.branch.as_deref(),
        Some("feature/existing-branch")
    );
    assert!(normalize_cmp(Path::new(&created_existing.path)).starts_with(&expected_ws_dir));

    let after_create = manager
        .list_worktrees(&repo_dir)
        .await
        .expect("list after create");
    assert_eq!(after_create.len(), 3);
    assert!(
        after_create.iter().any(|wt| wt.path == created_new.path),
        "list_worktrees path must match create_worktree path exactly: created={}, listed={:?}",
        created_new.path,
        after_create.iter().map(|w| &w.path).collect::<Vec<_>>()
    );
    assert!(
        after_create
            .iter()
            .any(|wt| wt.path == created_existing.path),
        "list_worktrees path must match create_worktree path exactly: created={}, listed={:?}",
        created_existing.path,
        after_create.iter().map(|w| &w.path).collect::<Vec<_>>()
    );

    // 管理下 worktree の削除
    manager
        .remove_worktree(
            &repo_dir,
            &worktrees_root,
            ws_id,
            Path::new(&created_new.path),
            false,
        )
        .await
        .expect("remove created_new");
    manager
        .remove_worktree(
            &repo_dir,
            &worktrees_root,
            ws_id,
            Path::new(&created_existing.path),
            false,
        )
        .await
        .expect("remove created_existing");

    let after_remove = manager
        .list_worktrees(&repo_dir)
        .await
        .expect("list after remove");
    assert_eq!(after_remove.len(), 1);
    assert!(after_remove[0].is_main);
}

#[tokio::test]
async fn git_worktreeセキュリティ異常系_不正ブランチとbase_refとメイン削除と境界外削除を拒否する() {
    let temp = TempDirGuard::new("wt-sec");
    let repo_dir = temp.path().join("repo");
    let worktrees_root = temp.path().join("worktrees");
    let outside_dir = temp.path().join("outside-dir");
    fs::create_dir_all(&repo_dir).expect("create repo_dir");
    fs::create_dir_all(&outside_dir).expect("create outside_dir");
    init_test_git_repo(&repo_dir);

    let manager = GitWorktreeManager::new();
    let ws_a = "ws_alpha";
    let ws_b = "ws_beta";

    // 先頭 `-` や `..` を含むブランチ名を拒否
    for bad_branch in ["-evil", "--upload-pack=x", "feat/../escape"] {
        let err = manager
            .create_worktree(&repo_dir, &worktrees_root, ws_a, bad_branch, None, true)
            .await
            .expect_err("invalid branch must be rejected");
        assert!(
            matches!(err, WorktreeError::InvalidBranchName(_)),
            "expected InvalidBranchName for {bad_branch:?}, got {err:?}"
        );
    }

    // 先頭 `-` の base_ref を拒否
    let err_ref = manager
        .create_worktree(
            &repo_dir,
            &worktrees_root,
            ws_a,
            "feature/safe-branch",
            Some("-evil-ref"),
            true,
        )
        .await
        .expect_err("invalid base_ref must be rejected");
    assert!(matches!(err_ref, WorktreeError::InvalidBaseRef(_)));

    // メイン worktree の削除要求を拒否（通常パス・`/` 区切り・Windows `\\?\` 混在パスすべて）
    let err_main = manager
        .remove_worktree(&repo_dir, &worktrees_root, ws_a, &repo_dir, true)
        .await
        .expect_err("main worktree removal must be rejected");
    assert!(matches!(
        err_main,
        WorktreeError::CannotRemoveMainWorktree(_)
    ));

    let repo_dir_slash = PathBuf::from(repo_dir.to_string_lossy().replace('\\', "/"));
    let err_main_slash = manager
        .remove_worktree(&repo_dir, &worktrees_root, ws_a, &repo_dir_slash, true)
        .await
        .expect_err("main worktree removal with slash separator must be rejected");
    assert!(matches!(
        err_main_slash,
        WorktreeError::CannotRemoveMainWorktree(_)
    ));

    #[cfg(windows)]
    {
        let canonical_repo = strip_windows_verbatim_prefix(
            fs::canonicalize(&repo_dir).expect("canonicalize repo_dir"),
        );
        let verbatim_repo = PathBuf::from(format!(r"\\?\{}", canonical_repo.display()));
        let err_main_verbatim = manager
            .remove_worktree(&repo_dir, &worktrees_root, ws_a, &verbatim_repo, true)
            .await
            .expect_err("main worktree removal with verbatim prefix must be rejected");
        assert!(matches!(
            err_main_verbatim,
            WorktreeError::CannotRemoveMainWorktree(_)
        ));
    }

    // 管理外ディレクトリ（<worktrees_root>/<workspace_id> 外）の削除要求を PathDenied で拒否
    let err_outside = manager
        .remove_worktree(&repo_dir, &worktrees_root, ws_a, &outside_dir, true)
        .await
        .expect_err("outside path removal must be rejected");
    assert!(matches!(err_outside, WorktreeError::PathDenied(_)));

    // 別ワークスペース配下の worktree に対する削除要求も PathDenied で拒否
    let wt_b = manager
        .create_worktree(
            &repo_dir,
            &worktrees_root,
            ws_b,
            "feature/ws-b-branch",
            None,
            true,
        )
        .await
        .expect("create wt_b");
    let err_cross_ws = manager
        .remove_worktree(
            &repo_dir,
            &worktrees_root,
            ws_a,
            Path::new(&wt_b.path),
            true,
        )
        .await
        .expect_err("cross-workspace removal must be rejected");
    assert!(matches!(err_cross_ws, WorktreeError::PathDenied(_)));

    // 後始末として本来のワークスペースからは削除できる
    manager
        .remove_worktree(
            &repo_dir,
            &worktrees_root,
            ws_b,
            Path::new(&wt_b.path),
            true,
        )
        .await
        .expect("cleanup wt_b");
}

#[test]
fn porcelainパーサーのエッジケース_detachedと空白パスとlockedとprunableを解析する() {
    let raw = "\
worktree /srv/repos/main project
HEAD aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
branch refs/heads/main

worktree /srv/worktrees/ws_1/detached space
HEAD bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
detached
locked user lock reason

worktree /srv/worktrees/ws_1/old branch
HEAD cccccccccccccccccccccccccccccccccccccccc
branch refs/heads/fix/space-test
prunable gitdir file points to non-existent location
";

    let parsed = parse_worktree_porcelain(raw);
    assert_eq!(parsed.len(), 3);

    assert_eq!(parsed[0].path, "/srv/repos/main project");
    assert!(parsed[0].is_main);
    assert_eq!(parsed[0].branch.as_deref(), Some("main"));
    assert!(!parsed[0].is_detached);

    assert_eq!(parsed[1].path, "/srv/worktrees/ws_1/detached space");
    assert!(!parsed[1].is_main);
    assert!(parsed[1].is_detached);
    assert_eq!(parsed[1].branch, None);

    assert_eq!(parsed[2].path, "/srv/worktrees/ws_1/old branch");
    assert!(!parsed[2].is_main);
    assert!(!parsed[2].is_detached);
    assert_eq!(parsed[2].branch.as_deref(), Some("fix/space-test"));
}

#[test]
fn スクロールバックリングバッファの64kib境界と超過切り詰めを検証する() {
    let mut ring = ScrollbackRingBuffer::with_default_limit();
    assert_eq!(ring.capacity(), PTY_SCROLLBACK_LIMIT);

    // ちょうど 64 KiB
    let full = vec![b'1'; PTY_SCROLLBACK_LIMIT];
    ring.push(&full);
    assert_eq!(ring.len(), PTY_SCROLLBACK_LIMIT);
    assert_eq!(ring.snapshot().len(), PTY_SCROLLBACK_LIMIT);

    // 10 バイト追加で先頭 10 バイトが破棄され末尾が保持される
    ring.push(b"0123456789");
    assert_eq!(ring.len(), PTY_SCROLLBACK_LIMIT);
    let snap = ring.snapshot();
    assert_eq!(&snap[snap.len() - 10..], b"0123456789");
    assert_eq!(&snap[..10], b"1111111111");

    // 64 KiB を超える単一チャンク書き込みで末尾 64 KiB のみ保持される
    let mut huge = vec![b'A'; 1024];
    huge.extend(vec![b'B'; PTY_SCROLLBACK_LIMIT]);
    ring.push(&huge);
    assert_eq!(ring.len(), PTY_SCROLLBACK_LIMIT);
    assert!(ring.snapshot().iter().all(|&b| b == b'B'));
}

#[test]
fn pty不正シェル名と入力64kib超過を拒否する() {
    let temp = TempDirGuard::new("pty-invalid");
    let manager = PtyManager::new();

    for bad_shell in [
        "/bin/sh",
        "C:\\Windows\\System32\\cmd.exe",
        "cmd /c whoami",
        "python",
        "../sh",
    ] {
        let err = manager
            .create_pty(
                "ws_test".to_owned(),
                temp.path().to_path_buf(),
                80,
                24,
                Some(bad_shell.to_owned()),
            )
            .expect_err("disallowed shell must be rejected");
        assert!(
            matches!(err, PtyError::InvalidShell(_)),
            "expected InvalidShell for {bad_shell:?}, got {err:?}"
        );
    }

    // 64 KiB を 1 バイト超える書き込みは存在確認より前に拒否される
    let oversized = vec![b'x'; PTY_MAX_WRITE_BYTES + 1];
    let err_write = manager
        .write_input("pty_nonexistent", &oversized)
        .expect_err("oversized write must be rejected");
    assert_eq!(
        err_write,
        PtyError::InputTooLarge {
            len: PTY_MAX_WRITE_BYTES + 1,
            max: PTY_MAX_WRITE_BYTES,
        }
    );
}

/// エコーバック文字列と評価後の出力が異なるシェルコマンドと期待マーカーを返す。
fn eval_command_and_marker(shell: &str) -> (String, &'static str) {
    let marker = "NEXUM_PTY_EVAL_OK_98765";
    let cmd = match shell {
        "pwsh" | "powershell" => "Write-Output (\"NEXUM_PTY_\" + \"EVAL_OK_98765\")\r\n".to_owned(),
        "cmd" => "echo NEXUM_PTY_%COMPUTERNAME:~0,0%EVAL_OK_98765\r\n".to_owned(),
        _ => "printf '%s%s\\n' NEXUM_PTY_ EVAL_OK_98765\n".to_owned(),
    };
    assert!(
        !cmd.contains(marker),
        "test command must not contain literal marker to rule out echo-back"
    );
    (cmd, marker)
}

/// PTY 出力に指定マーカーが現れるまで待機する（Windows ConPTY の DSR 問い合わせにも対応）。
async fn wait_for_pty_marker(
    manager: &PtyManager,
    pty_id: &str,
    shell: &str,
    attachment: &mut nexum_drivers::pty::PtyAttachment,
    cmd_line: &str,
    marker: &str,
) {
    let mut collected = Vec::new();
    collected.extend_from_slice(&attachment.scrollback);
    let mut dsr_replied = false;
    if collected.windows(4).any(|w| w == b"\x1b[6n") {
        let _ = manager.write_input(pty_id, b"\x1b[1;1R");
        dsr_replied = true;
    }

    manager
        .write_input(pty_id, cmd_line.as_bytes())
        .expect("write eval command");

    let deadline = Instant::now() + Duration::from_secs(15);
    while !String::from_utf8_lossy(&collected).contains(marker) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for marker in PTY live output (shell={shell}); got: {:?}",
            String::from_utf8_lossy(&collected)
        );
        match timeout(remaining, attachment.output_rx.recv()).await {
            Ok(Ok(chunk)) => {
                collected.extend_from_slice(&chunk);
                if !dsr_replied && collected.windows(4).any(|w| w == b"\x1b[6n") {
                    let _ = manager.write_input(pty_id, b"\x1b[1;1R");
                    dsr_replied = true;
                    let _ = manager.write_input(pty_id, cmd_line.as_bytes());
                }
            }
            Ok(Err(RecvError::Lagged(_))) => continue,
            Ok(Err(RecvError::Closed)) => {
                panic!("PTY output channel closed before marker arrived")
            }
            Err(_) => panic!(
                "timed out waiting for PTY output (shell={shell}); got ({} bytes): {:?}",
                collected.len(),
                String::from_utf8_lossy(&collected)
            ),
        }
    }
}

#[tokio::test]
async fn pty実シェル起動と入出力とスクロールバックとresizeとkillとshutdown_allが正常動作する() {
    let temp = TempDirGuard::new("pty-live");
    let manager = PtyManager::new();
    let mut lifecycle_rx = manager.subscribe_lifecycle();

    let info = manager
        .create_pty(
            "ws_live".to_owned(),
            temp.path().to_path_buf(),
            80,
            24,
            None,
        )
        .expect("create OS default shell PTY");
    assert!(info.alive);
    assert_eq!(info.cols, 80);
    assert_eq!(info.rows, 24);
    assert_eq!(manager.list_ptys(Some("ws_live")).len(), 1);
    assert!(manager.get_pty(&info.pty_id).is_some());

    // resize（通常値 + 上限超過クランプ + 標準サイズ復帰）
    let resized = manager
        .resize(&info.pty_id, 120, 40)
        .expect("resize normal");
    assert_eq!((resized.cols, resized.rows), (120, 40));

    let clamped = manager
        .resize(&info.pty_id, 9999, 9999)
        .expect("resize clamped");
    assert_eq!((clamped.cols, clamped.rows), (PTY_MAX_COLS, PTY_MAX_ROWS));

    let restored = manager
        .resize(&info.pty_id, 80, 24)
        .expect("resize restore");
    assert_eq!((restored.cols, restored.rows), (80, 24));

    // attach してライブ受信を購読（エコーバックと異なる評価出力で実シェル実行を検証）
    let mut attachment = manager.attach(&info.pty_id).expect("attach live");
    let (cmd_line, marker) = eval_command_and_marker(&info.shell);
    wait_for_pty_marker(
        &manager,
        &info.pty_id,
        &info.shell,
        &mut attachment,
        &cmd_line,
        marker,
    )
    .await;

    // 再 attach して 64 KiB スクロールバックスナップショットにも評価結果が残っていることを確認
    let reattached = manager.attach(&info.pty_id).expect("re-attach");
    assert!(
        String::from_utf8_lossy(&reattached.scrollback).contains(marker),
        "scrollback snapshot must contain evaluated marker"
    );

    // kill は連続呼び出し時に最大 1 回のみ Ok(true) を返す厳密な冪等性を持つ
    assert!(manager.kill(&info.pty_id).expect("first kill pty"));
    assert!(!manager.kill(&info.pty_id).expect("second kill pty"));

    let mut exit_rx = attachment.exit_rx;
    timeout(Duration::from_secs(10), async {
        while exit_rx.borrow().is_none() {
            exit_rx.changed().await.expect("exit watch changed");
        }
    })
    .await
    .expect("exit_rx must notify after kill");

    timeout(Duration::from_secs(10), async {
        loop {
            match lifecycle_rx.recv().await {
                Ok(PtyLifecycleEvent::Exited { pty_id, .. }) if pty_id == info.pty_id => break,
                Ok(_) => continue,
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => panic!("lifecycle channel closed"),
            }
        }
    })
    .await
    .expect("lifecycle_rx must receive Exited event");

    let after_kill = manager.get_pty(&info.pty_id).expect("get_pty after kill");
    assert!(!after_kill.alive);

    // 2 つ目の PTY を起動し、shutdown_all で速やかに停止・回収されることを確認
    let second = manager
        .create_pty(
            "ws_live".to_owned(),
            temp.path().to_path_buf(),
            80,
            24,
            None,
        )
        .expect("create second PTY");
    let second_attach = manager.attach(&second.pty_id).expect("attach second");
    let mut second_exit_rx = second_attach.exit_rx;

    tokio::task::spawn_blocking({
        let mgr = manager.clone();
        move || mgr.shutdown_all()
    })
    .await
    .expect("shutdown_all task");

    timeout(Duration::from_secs(10), async {
        while second_exit_rx.borrow().is_none() {
            second_exit_rx.changed().await.expect("second exit changed");
        }
    })
    .await
    .expect("second PTY must exit on shutdown_all");

    assert!(!manager.get_pty(&second.pty_id).expect("get second").alive);
}

#[tokio::test]
async fn pty自然終了時のexit_code0と1回限りのイベント発火と終了後操作拒否と清掃を検証する() {
    let temp = TempDirGuard::new("pty-natural-exit");
    let manager = PtyManager::new();
    let mut lifecycle_rx = manager.subscribe_lifecycle();

    let info = manager
        .create_pty(
            "ws_natural".to_owned(),
            temp.path().to_path_buf(),
            80,
            24,
            None,
        )
        .expect("create PTY for natural exit");

    // 稼働中は remove_exited_pty で削除されない
    assert!(!manager.remove_exited_pty(&info.pty_id));

    let mut attachment = manager.attach(&info.pty_id).expect("attach");
    let (cmd_line, marker) = eval_command_and_marker(&info.shell);
    wait_for_pty_marker(
        &manager,
        &info.pty_id,
        &info.shell,
        &mut attachment,
        &cmd_line,
        marker,
    )
    .await;

    // シェルへ exit 0 を送信して自然終了させる
    manager
        .write_input(&info.pty_id, b"exit 0\r\n")
        .expect("send exit 0");

    let mut exit_rx = attachment.exit_rx;
    timeout(Duration::from_secs(15), async {
        while exit_rx.borrow().is_none() {
            exit_rx.changed().await.expect("exit_rx changed");
        }
    })
    .await
    .expect("exit_rx must notify on natural exit");
    assert_eq!(*exit_rx.borrow(), Some(Some(0)));

    let received_exit_code = timeout(Duration::from_secs(10), async {
        loop {
            match lifecycle_rx.recv().await {
                Ok(PtyLifecycleEvent::Exited { pty_id, exit_code }) if pty_id == info.pty_id => {
                    break exit_code;
                }
                Ok(_) => continue,
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => panic!("lifecycle channel closed"),
            }
        }
    })
    .await
    .expect("lifecycle_rx must receive Exited on natural exit");
    assert_eq!(received_exit_code, Some(0));

    // Exited イベントが重複発火しないことを確認
    let duplicate = timeout(Duration::from_millis(150), lifecycle_rx.recv()).await;
    assert!(
        duplicate.is_err(),
        "Exited lifecycle event must fire only once, got {duplicate:?}"
    );

    assert!(!manager.get_pty(&info.pty_id).expect("get exited pty").alive);
    assert!(matches!(
        manager.write_input(&info.pty_id, b"echo after\r\n"),
        Err(PtyError::AlreadyExited(_))
    ));
    assert!(matches!(
        manager.resize(&info.pty_id, 100, 30),
        Err(PtyError::AlreadyExited(_))
    ));
    assert_eq!(manager.kill(&info.pty_id), Ok(false));

    // 終了済みエントリの清掃
    assert!(manager.remove_exited_pty(&info.pty_id));
    assert!(!manager.remove_exited_pty(&info.pty_id));
    assert!(manager.get_pty(&info.pty_id).is_none());
}

#[tokio::test]
async fn git_worktree_diffがunstagedとstagedとバイナリと512kib超過マルチバイトと非gitを正しく処理する()
 {
    let temp = TempDirGuard::new("wt-diff");
    let repo_dir = temp.path().join("repo");
    let non_git_dir = temp.path().join("non-git");
    fs::create_dir_all(&repo_dir).expect("create repo_dir");
    fs::create_dir_all(&non_git_dir).expect("create non_git_dir");
    init_test_git_repo(&repo_dir);

    // 初期コミットにバイナリファイルとテキストファイルを追加
    fs::write(repo_dir.join("notes.txt"), "line1\nline2\nline3\n").expect("write notes.txt");
    fs::write(repo_dir.join("icon.bin"), [0u8, 1, 2, 3, 0, 255]).expect("write icon.bin");
    run_git_sync(&repo_dir, &["add", "notes.txt", "icon.bin"]);
    run_git_sync(&repo_dir, &["commit", "-m", "chore: add fixtures"]);

    let manager = GitWorktreeManager::new();

    // 1. 非 Git ディレクトリは NotGitRepository エラー
    let non_git_err = manager
        .diff_worktree(&non_git_dir, false)
        .await
        .expect_err("non-git dir must fail");
    assert!(matches!(non_git_err, WorktreeError::NotGitRepository(_)));

    // 2. unstaged 変更（テキスト 1 削除・2 追加 + バイナリ変更）
    fs::write(
        repo_dir.join("notes.txt"),
        "line1\nline2-updated\nline3\nline4-added\n",
    )
    .expect("modify notes.txt");
    fs::write(repo_dir.join("icon.bin"), [0u8, 9, 8, 7, 0, 254, 128]).expect("modify icon.bin");

    let unstaged = manager
        .diff_worktree(&repo_dir, false)
        .await
        .expect("diff unstaged");
    assert!(!unstaged.staged);
    assert!(!unstaged.truncated);
    assert!(unstaged.total_bytes > 0);
    assert_eq!(unstaged.diff_text.len() as u64, unstaged.total_bytes);
    assert!(unstaged.diff_text.contains("line2-updated"));
    assert!(unstaged.diff_text.contains("line4-added"));
    assert_eq!(
        normalize_cmp(Path::new(&unstaged.worktree_path)),
        normalize_cmp(&repo_dir)
    );

    let notes_stat = unstaged
        .files
        .iter()
        .find(|f| f.path == "notes.txt")
        .expect("notes.txt stat");
    assert_eq!(notes_stat.additions, 2);
    assert_eq!(notes_stat.deletions, 1);
    assert!(!notes_stat.is_binary);

    let bin_stat = unstaged
        .files
        .iter()
        .find(|f| f.path == "icon.bin")
        .expect("icon.bin stat");
    assert_eq!(bin_stat.additions, 0);
    assert_eq!(bin_stat.deletions, 0);
    assert!(bin_stat.is_binary);

    // まだ stage していないので staged=true は空
    let staged_empty = manager
        .diff_worktree(&repo_dir, true)
        .await
        .expect("diff staged empty");
    assert!(staged_empty.staged);
    assert!(!staged_empty.truncated);
    assert_eq!(staged_empty.total_bytes, 0);
    assert!(staged_empty.diff_text.is_empty());
    assert!(staged_empty.files.is_empty());

    // 3. git add 後は staged=true に差分が現れ、unstaged は空になる
    run_git_sync(&repo_dir, &["add", "notes.txt", "icon.bin"]);
    let staged = manager
        .diff_worktree(&repo_dir, true)
        .await
        .expect("diff staged");
    assert!(staged.staged);
    assert!(!staged.truncated);
    assert!(staged.diff_text.contains("line2-updated"));
    assert_eq!(staged.files.len(), 2);

    let unstaged_after_add = manager
        .diff_worktree(&repo_dir, false)
        .await
        .expect("diff unstaged after add");
    assert_eq!(unstaged_after_add.total_bytes, 0);
    assert!(unstaged_after_add.files.is_empty());

    // 4. 512 KiB 超過のマルチバイト日本語テキスト diff が文字境界を壊さず安全に切り詰められる
    let jp_line = "日本語テスト行あいうえおかきくけこさしすせそ\n";
    let mut big_content = String::with_capacity(MAX_WORKTREE_DIFF_BYTES + 128 * 1024);
    while big_content.len() < MAX_WORKTREE_DIFF_BYTES + 64 * 1024 {
        big_content.push_str(jp_line);
    }
    fs::write(repo_dir.join("notes.txt"), &big_content).expect("write large jp notes.txt");

    let large_diff = manager
        .diff_worktree(&repo_dir, false)
        .await
        .expect("diff large multibyte");
    assert!(large_diff.truncated);
    assert!(large_diff.diff_text.len() <= MAX_WORKTREE_DIFF_BYTES);
    assert!(large_diff.total_bytes > MAX_WORKTREE_DIFF_BYTES as u64);
    assert!(std::str::from_utf8(large_diff.diff_text.as_bytes()).is_ok());
    assert!(!large_diff.diff_text.contains('\u{FFFD}'));
}
