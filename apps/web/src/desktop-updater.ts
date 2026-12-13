import { useSyncExternalStore } from "react";

/** トップバーの更新ピルを表示する段階（更新あり・適用処理中）。 */
export const UPDATE_PILL_PHASES: readonly UpdaterPhase[] = [
  "available",
  "downloading",
  "verifying",
  "shutting_down_daemon",
  "installing",
  "restarting",
];

/** 誤操作で閉じられないよう、モーダルの閉じる操作を無効化する段階。 */
export const LOCKED_PHASES: readonly UpdaterPhase[] = ["shutting_down_daemon", "installing", "restarting"];

let snapshot: UpdaterStateSnapshot | null = null;
let detach: (() => void) | null = null;
let startupChecked = false;
let resetEpoch = 0;
let publishSeq = 0;
const listeners = new Set<() => void>();

function bridge(): NexumUpdaterBridge | null {
  return typeof window === "undefined" ? null : (window.__NEXUM_UPDATER__ ?? null);
}

function publish(next: UpdaterStateSnapshot): void {
  publishSeq += 1;
  snapshot = next;
  for (const listener of listeners) listener();
}

function attach(updater: NexumUpdaterBridge): void {
  detach ??= updater.onStateChange(publish);
}

/**
 * ブリッジ操作の応答をストアへ反映する。リセットを跨いだ応答は破棄して `null` を返す。
 * `keepNewer` なら待機中に別の状態が反映されていた場合に上書きせず、その最新状態を返す。
 */
async function run(
  action: (updater: NexumUpdaterBridge) => Promise<UpdaterStateSnapshot>,
  keepNewer = false,
): Promise<UpdaterStateSnapshot | null> {
  const updater = bridge();
  if (!updater) return null;
  attach(updater);
  const epoch = resetEpoch;
  const seq = publishSeq;
  const next = await action(updater);
  if (epoch !== resetEpoch) return null;
  if (keepNewer && seq !== publishSeq) return snapshot;
  publish(next);
  return next;
}

/** アップデータ状態の購読。ブリッジが無い環境ではブリッジへ触れず何もしない。 */
export function subscribeUpdater(listener: () => void): () => void {
  const updater = bridge();
  if (!updater) return () => {};
  attach(updater);
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

/** 直近のアップデータ状態。ブリッジが無い環境、または未取得なら `null`。 */
export function getUpdaterSnapshot(): UpdaterStateSnapshot | null {
  return snapshot;
}

export function useUpdater(): UpdaterStateSnapshot | null {
  return useSyncExternalStore(subscribeUpdater, getUpdaterSnapshot);
}

export const refreshUpdaterState = () => run((updater) => updater.getState(), true);
export const checkForUpdates = () => run((updater) => updater.check());
export const downloadAndInstallUpdate = () => run((updater) => updater.downloadAndInstall());

/**
 * 起動後に 1 回だけ状態を取得し、`enabled` かつ `idle` のときバックグラウンドで更新を確認する。
 * 失敗は表示せず、状態はモーダルを開いたときに確認・再試行できる。
 */
export async function checkForUpdatesOnStartup(): Promise<void> {
  if (startupChecked || !bridge()) return;
  startupChecked = true;
  try {
    const state = await refreshUpdaterState();
    if (state?.enabled && state.status === "idle") await checkForUpdates();
  } catch {
    // 起動時の確認失敗は通知しない。
  }
}

/** 更新ピルを表示すべき状態か。 */
export function shouldShowUpdatePill(state: UpdaterStateSnapshot | null): boolean {
  return state !== null && state.enabled && UPDATE_PILL_PHASES.includes(state.status);
}

/** ダウンロード進捗率（0〜100）。総バイト数が不明なら `null`。 */
export function downloadPercent(state: UpdaterStateSnapshot): number | null {
  if (!state.totalBytes) return null;
  return Math.min(100, Math.floor((state.downloadedBytes / state.totalBytes) * 100));
}

/** テスト専用の状態リセット。 */
export function resetDesktopUpdaterForTest(): void {
  detach?.();
  detach = null;
  snapshot = null;
  startupChecked = false;
  resetEpoch += 1;
  listeners.clear();
}
