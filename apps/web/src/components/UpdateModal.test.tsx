import type { PtyInfo, SessionSummary } from "@nexum/rpc-types";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import type { ReactElement } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { CoreProvider, CoreStore } from "../core-store";
import type { DaemonConnection, RpcCaller } from "../daemon-client";
import { getUpdaterSnapshot, resetDesktopUpdaterForTest } from "../desktop-updater";
import "../i18n";
import UpdateModal, { releasesUrl } from "./UpdateModal";

const brand = vi.hoisted(() => ({
  appName: "Forked",
  daemonName: "forkedd",
  cliName: "forked",
  repoUrl: "https://example.com/forked",
  defaultDaemonPort: 1,
  version: "1.1",
}));
vi.mock("virtual:nexum-brand", () => ({ default: brand }));

function state(overrides: Partial<UpdaterStateSnapshot> = {}): UpdaterStateSnapshot {
  return {
    enabled: true,
    canAutoInstall: true,
    status: "available",
    currentVersion: "1.1.0",
    availableVersion: "1.2.0",
    releaseNotes: "- 高速化\n- 不具合修正",
    pubDate: "2026-12-01T00:00:00Z",
    downloadedBytes: 0,
    totalBytes: null,
    errorMessage: null,
    checkedAtEpochMs: 1,
    ...overrides,
  };
}

function installBridge(initial: UpdaterStateSnapshot) {
  let push: (snapshot: UpdaterStateSnapshot) => void = () => {};
  const bridge = {
    getState: vi.fn(async () => initial),
    check: vi.fn(async () => state()),
    downloadAndInstall: vi.fn(async () => state({ status: "downloading" })),
    onStateChange: vi.fn((cb: (snapshot: UpdaterStateSnapshot) => void) => {
      push = cb;
      return () => {};
    }),
  };
  window.__NEXUM_UPDATER__ = bridge;
  return { bridge, push: (snapshot: UpdaterStateSnapshot) => act(() => push(snapshot)) };
}

interface Workload {
  sessions?: SessionSummary["status"][];
  ptys?: boolean[];
}

function session(index: number, status: SessionSummary["status"]): SessionSummary {
  return {
    session_id: `s${index}`,
    workspace_id: "w1",
    driver_id: "mock",
    title: `S${index}`,
    status,
    target: { kind: "local", working_dir: "/w" },
    sort_order: 0,
    project_sort_order: 0,
    created_at_ms: 1,
    updated_at_ms: 1,
  };
}

function pty(index: number, alive: boolean): PtyInfo {
  return { pty_id: `p${index}`, workspace_id: "w1", cwd: "/w", shell: "bash", cols: 80, rows: 24, alive, created_at_ms: 1 };
}

/** 稼働中のセッション・PTY をハイドレーションしたストアで包んで描画する。 */
async function renderWithCore(element: ReactElement, { sessions = [], ptys = [] }: Workload = {}) {
  const rpc = (async (method: string) =>
    ({
      "workspace.list": { workspaces: [] },
      "driver.list": { drivers: [] },
      "session.list": { sessions: sessions.map((status, i) => session(i, status)) },
      "attention.list": { items: [] },
      "pty.list": { ptys: ptys.map((alive, i) => pty(i, alive)) },
    })[method]) as RpcCaller;
  const store = new CoreStore(rpc);
  store.onEnvelope({ seq_id: 1, timestamp_ms: 1, event: { type: "connected", server_version: "1.2", current_seq_id: 1 } });
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 0));
  });
  const value = { store, connection: {} as DaemonConnection };
  return render(<CoreProvider value={value}>{element}</CoreProvider>);
}

async function renderModal(initial: UpdaterStateSnapshot, onClose = vi.fn(), workload?: Workload) {
  const fake = installBridge(initial);
  const view = await renderWithCore(<UpdateModal onClose={onClose} />, workload);
  await act(async () => {});
  return { ...fake, view, onClose };
}

describe("UpdateModal", () => {
  afterEach(() => {
    cleanup();
    resetDesktopUpdaterForTest();
    delete window.__NEXUM_UPDATER__;
    brand.repoUrl = "https://example.com/forked";
  });

  it("版数比較・公開日・プレーンテキストのリリースノートを表示し、ワンクリックで適用を開始する", async () => {
    const { bridge, view } = await renderModal(
      state({ releaseNotes: '<img src=x onerror="alert(1)"><script>alert(1)</script>' }),
    );
    expect(view.container.querySelector("[data-update-modal-root]")).toBeTruthy();
    expect(screen.getByRole("dialog").getAttribute("aria-label")).toBe("Forked のアップデート");
    expect(screen.getByText("現在 v1.1.0 → 最新 v1.2.0")).toBeTruthy();
    expect(screen.getByText(/^公開日: 2026/)).toBeTruthy();
    const notes = view.container.querySelector("pre.update-notes")!;
    expect(notes.textContent).toBe('<img src=x onerror="alert(1)"><script>alert(1)</script>');
    expect(view.container.querySelector("script, img")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "ダウンロードしてインストール" }));
    await act(async () => {});
    expect(bridge.downloadAndInstall).toHaveBeenCalledTimes(1);
    expect(screen.getByText("アップデートをダウンロードしています…")).toBeTruthy();
  });

  it("不正な公開日は生文字列のまま、空のリリースノートは案内文を表示する", async () => {
    await renderModal(state({ pubDate: "not-a-date", releaseNotes: "  " }));
    expect(screen.getByText("公開日: not-a-date")).toBeTruthy();
    expect(screen.getByText("リリースノートはありません。")).toBeTruthy();
  });

  it("ダウンロード進捗を % とバイト数で示し、総量不明時は不確定表示にする", async () => {
    const { push, view } = await renderModal(
      state({ status: "downloading", downloadedBytes: 1024 * 1024, totalBytes: 4 * 1024 * 1024 }),
    );
    const progress = view.container.querySelector("progress")!;
    expect(progress.getAttribute("value")).toBe("25");
    expect(screen.getByText("25%（1.0 MiB / 4.0 MiB）")).toBeTruthy();

    push(state({ status: "downloading", downloadedBytes: 2048, totalBytes: null }));
    expect(view.container.querySelector("progress")!.hasAttribute("value")).toBe(false);
    expect(screen.getByText("2.0 KiB ダウンロード済み")).toBeTruthy();
  });

  it("署名検証・デーモン停止・インストール・再起動の各段階をブランド名で表示し、停止以降は閉じられない", async () => {
    const onClose = vi.fn();
    const { push } = await renderModal(state({ status: "verifying" }), onClose);
    expect(screen.getByText("Ed25519 署名を検証しています…")).toBeTruthy();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);

    const close = screen.getByRole("button", { name: "閉じる" }) as HTMLButtonElement;
    expect(close.disabled).toBe(false);
    push(state({ status: "shutting_down_daemon" }));
    expect(screen.getByText("forkedd を安全に停止しています…")).toBeTruthy();
    expect(close.disabled).toBe(true);
    expect(close.getAttribute("aria-disabled")).toBe("true");
    fireEvent.keyDown(window, { key: "Escape" });
    fireEvent.click(close);
    fireEvent.click(screen.getByRole("dialog").parentElement!);

    push(state({ status: "installing" }));
    expect(screen.getByText(/インストールしています/)).toBeTruthy();
    push(state({ status: "restarting" }));
    expect(screen.getByText("Forked を再起動しています…")).toBeTruthy();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("稼働中のエージェント・ターミナルがあれば継続実行バナーを示し、デーモン切替中は保護文言に切り替える", async () => {
    const { push } = await renderModal(state(), vi.fn(), { sessions: ["running", "running", "idle"], ptys: [true, false] });
    const notice = screen.getByTestId("update-worker-continuity-notice");
    expect(notice.getAttribute("role")).toBe("status");
    expect(notice.textContent).toBe(
      "稼働中のエージェント 2 件・ターミナル 1 件は中断せずバックグラウンドで継続実行されます。",
    );

    push(state({ status: "shutting_down_daemon" }));
    expect(screen.getByText("稼働中の作業を保護したまま forkedd を切り替えています…")).toBeTruthy();
    expect(screen.queryByText("forkedd を安全に停止しています…")).toBeNull();
  });

  it("稼働中の作業がなければ継続実行バナーを表示しない", async () => {
    await renderModal(state(), vi.fn(), { sessions: ["idle", "stopped"], ptys: [false] });
    expect(screen.queryByTestId("update-worker-continuity-notice")).toBeNull();
  });

  it("ポータブル版は自動適用せず https のリリースページへ案内し、https 以外の URL はリンクにしない", async () => {
    const { bridge, view } = await renderModal(state({ canAutoInstall: false }));
    expect(screen.queryByRole("button", { name: "ダウンロードしてインストール" })).toBeNull();
    expect(screen.getByText(/ポータブル版として実行中/)).toBeTruthy();
    const link = screen.getByRole("link", { name: "リリースページを開く" });
    expect(link.getAttribute("href")).toBe("https://example.com/forked/releases/latest");
    expect(link.getAttribute("target")).toBe("_blank");
    expect(link.getAttribute("rel")).toBe("noopener noreferrer");
    expect(bridge.downloadAndInstall).not.toHaveBeenCalled();
    view.unmount();

    brand.repoUrl = "http://example.com/forked";
    await renderWithCore(<UpdateModal onClose={() => {}} />);
    await act(async () => {});
    expect(screen.queryByRole("link", { name: "リリースページを開く" })).toBeNull();
  });

  it("releasesUrl は https 以外・資格情報付き・不正な URL を拒否する", () => {
    expect(releasesUrl("https://example.com/forked/")).toBe("https://example.com/forked/releases/latest");
    expect(releasesUrl("http://example.com/forked")).toBeNull();
    expect(releasesUrl("javascript:alert(1)")).toBeNull();
    expect(releasesUrl("https://user:pass@example.com/forked")).toBeNull();
    expect(releasesUrl("not a url")).toBeNull();
    expect(releasesUrl("https://")).toBeNull();
    expect(releasesUrl(" https://example.com/forked?tab=readme#top ")).toBe("https://example.com/forked/releases/latest");
  });

  it("エラーは alert で示し、更新が判明していれば再適用、未判明なら再確認する", async () => {
    const { bridge, push } = await renderModal(state({ status: "error", errorMessage: "signature mismatch" }));
    const alert = screen.getByRole("alert");
    expect(alert.textContent).toContain("アップデートに失敗しました");
    expect(alert.textContent).toContain("signature mismatch");
    expect(alert.querySelector(".mono")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "再試行" }));
    await act(async () => {});
    expect(bridge.downloadAndInstall).toHaveBeenCalledTimes(1);

    push(state({ status: "error", availableVersion: null, errorMessage: "offline" }));
    fireEvent.click(screen.getByRole("button", { name: "再試行" }));
    await act(async () => {});
    expect(bridge.check).toHaveBeenCalledTimes(1);
  });

  it("取得済みスナップショットを渡すと状態を再取得せず即時表示し、再確認の結果を共有ストアへ反映する", async () => {
    const { bridge } = installBridge(state({ status: "idle", availableVersion: null }));
    bridge.check.mockResolvedValueOnce(state({ status: "up_to_date", availableVersion: null, releaseNotes: null }));
    await renderWithCore(<UpdateModal initialSnapshot={state()} onClose={() => {}} />);
    expect(screen.getByText("現在 v1.1.0 → 最新 v1.2.0")).toBeTruthy();
    expect(screen.getByRole("button", { name: "ダウンロードしてインストール" })).toBeTruthy();
    expect(screen.queryByText("更新を確認しています…")).toBeNull();
    expect(bridge.getState).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "再確認" }));
    await act(async () => {});
    expect(bridge.check).toHaveBeenCalledTimes(1);
    expect(getUpdaterSnapshot()?.status).toBe("up_to_date");
    expect(screen.getByText("最新バージョン（v1.1.0）を利用中です。")).toBeTruthy();
  });

  it("ポータブル版の更新ありでも再確認ボタンを併設する", async () => {
    const { bridge } = await renderModal(state({ canAutoInstall: false }));
    fireEvent.click(screen.getByRole("button", { name: "再確認" }));
    await act(async () => {});
    expect(bridge.check).toHaveBeenCalledTimes(1);
  });

  it("最新版のときは現在の版と再確認ボタンを表示し、ブリッジの失敗を通知する", async () => {
    const { bridge } = await renderModal(state({ status: "up_to_date", availableVersion: null, releaseNotes: null }));
    expect(screen.getByText("最新バージョン（v1.1.0）を利用中です。")).toBeTruthy();
    expect(screen.queryByText("リリースノート")).toBeNull();
    bridge.check.mockRejectedValueOnce(new Error("window not authorized"));
    fireEvent.click(screen.getByRole("button", { name: "再確認" }));
    await act(async () => {});
    expect(screen.getByRole("alert").textContent).toContain("window not authorized");
  });

  it("更新失敗・ブリッジ失敗の内部値（パス・OS 診断・RPC 接頭辞）を表示せず汎用文言に置き換える", async () => {
    const { bridge, push } = await renderModal(
      state({ status: "error", errorMessage: "failed to replace C:\Users\dev\nexum.exe: os error 5" }),
    );
    let alert = screen.getByRole("alert");
    expect(alert.textContent).toContain("アップデートに失敗しました");
    expect(alert.textContent).toContain("処理に失敗しました。");
    expect(alert.textContent).not.toContain("os error");
    expect(alert.textContent).not.toContain("Users");

    push(state({ status: "up_to_date", availableVersion: null, releaseNotes: null }));
    bridge.check.mockRejectedValueOnce(new Error("invalid_params: missing field `channel` at line 1 column 2"));
    fireEvent.click(screen.getByRole("button", { name: "再確認" }));
    await act(async () => {});
    alert = screen.getByRole("alert");
    expect(alert.textContent).toBe("処理に失敗しました。しばらく待ってから再度お試しください。");
    expect(alert.textContent).not.toContain("invalid_params");
    expect(alert.textContent).not.toContain("missing field");
  });
});
