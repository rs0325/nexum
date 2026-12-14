import type { TFunction } from "i18next";
import { useEffect, useRef, useSyncExternalStore } from "react";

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

/** 初回マウント後の起動時自動確認までの遅延。初期描画・ブートストラップ接続と競合させない。 */
export const AUTO_UPDATE_STARTUP_DELAY_MS = 5_000;

/** 定期自動確認の周期、およびフォアグラウンド復帰時の再確認に必要な経過時間。 */
export const AUTO_UPDATE_INTERVAL_MS = 4 * 60 * 60 * 1_000;

/** 自動確認を見送る進行中の段階。 */
export const BUSY_UPDATER_PHASES: readonly UpdaterPhase[] = [
  "checking",
  "downloading",
  "verifying",
  "shutting_down_daemon",
  "installing",
  "restarting",
];

let snapshot: UpdaterStateSnapshot | null = null;
let detach: (() => void) | null = null;
let silentInFlight = false;
let manualInFlight = 0;
let manualOpSeq = 0;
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
  // サイレント確認だけが進行中のとき、シェルが通知する確認中・失敗の状態は既存の更新ありや最新の表示を壊さないよう反映しない。
  detach ??= updater.onStateChange((next) => {
    if (silentInFlight && manualInFlight === 0 && (next.status === "checking" || next.status === "error")) return;
    publish(next);
  });
}

function busy(state: UpdaterStateSnapshot | null): boolean {
  return state !== null && BUSY_UPDATER_PHASES.includes(state.status);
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

/** 手動操作として実行する。実行中と開始の事実を記録し、並行するサイレント確認の結果を反映させない。 */
async function runManual(
  action: (updater: NexumUpdaterBridge) => Promise<UpdaterStateSnapshot>,
): Promise<UpdaterStateSnapshot | null> {
  const epoch = resetEpoch;
  manualInFlight += 1;
  manualOpSeq += 1;
  try {
    return await run(action);
  } finally {
    if (epoch === resetEpoch) manualInFlight -= 1;
  }
}

export const refreshUpdaterState = () => run((updater) => updater.getState(), true);
export const checkForUpdates = () => runManual((updater) => updater.check());
export const downloadAndInstallUpdate = () => runManual((updater) => updater.downloadAndInstall());

/** デスクトップのアップデータブリッジが利用可能か。Web・Remote PWA では常に `false`。 */
export function isDesktopUpdaterAvailable(): boolean {
  return bridge() !== null;
}

/** `"1.4.0"`・`"v1.4.0"` を SimVer 表記 `"v1.4"` へ正規化する。非ゼロのパッチ（`"v1.4.1"`）は保持し、版数が空なら `""` を返す。 */
export function formatSimVer(version: string): string {
  const core = version.trim().replace(/^v/i, "").replace(/^(\d+\.\d+)\.0$/, "$1");
  return core ? `v${core}` : "";
}

/**
 * 通知を伴わないバックグラウンドの更新確認。未取得なら先に状態を取得し、無効・進行中なら確認しない。
 * 確認できた場合だけ結果をストアへ反映して返す。通信失敗・拒否・`error` 応答は例外を投げず `null` を返し、
 * 直前の状態（更新ありを含む）を保持する。`isCancelled` が真になった場合、または手動の確認・適用が並行した場合は
 * 応答を反映せず `null` を返す。
 */
export async function checkForUpdatesSilently(
  options: { isCancelled?: () => boolean } = {},
): Promise<UpdaterStateSnapshot | null> {
  const updater = bridge();
  if (!updater || silentInFlight) return null;
  attach(updater);
  const epoch = resetEpoch;
  const opSeq = manualOpSeq;
  const stale = () =>
    epoch !== resetEpoch ||
    options.isCancelled?.() === true ||
    manualInFlight > 0 ||
    opSeq !== manualOpSeq ||
    busy(snapshot);
  if (stale()) return null;
  silentInFlight = true;
  try {
    if (snapshot === null) {
      const seq = publishSeq;
      const fetched = await updater.getState();
      if (stale()) return null;
      if (seq === publishSeq) publish(fetched);
    }
    if (!snapshot?.enabled || busy(snapshot)) return null;
    const next = await updater.check({ silent: true });
    if (stale() || next.status === "error" || next.status === "checking") return null;
    publish(next);
    return next;
  } catch {
    return null;
  } finally {
    if (epoch === resetEpoch) silentInFlight = false;
  }
}

/**
 * デスクトップ版だけで、マウント 5 秒後・以後 4 時間周期・前回確認から 4 時間以上経って表示へ戻ったときに
 * サイレントな更新確認を行う。`paused` の間と更新の確認・適用中は見送る。Web・Remote PWA では何も登録しない。
 */
export function useAutoUpdateCheck({ paused = false }: { paused?: boolean } = {}): void {
  const pausedRef = useRef(paused);
  pausedRef.current = paused;
  useEffect(() => {
    const updater = bridge();
    if (!updater) return;
    attach(updater);
    let disposed = false;
    let started = false;
    let lastAttemptMs = Number.NEGATIVE_INFINITY;
    let timer: ReturnType<typeof setTimeout>;
    const schedule = (delayMs: number) => {
      clearTimeout(timer);
      timer = setTimeout(attempt, delayMs);
    };
    function attempt() {
      started = true;
      if (!pausedRef.current && !silentInFlight && !busy(snapshot)) {
        lastAttemptMs = Date.now();
        void checkForUpdatesSilently({ isCancelled: () => disposed });
      }
      schedule(AUTO_UPDATE_INTERVAL_MS);
    }
    const onVisibilityChange = () => {
      if (!started || document.visibilityState !== "visible") return;
      const remainingMs = lastAttemptMs + AUTO_UPDATE_INTERVAL_MS - Date.now();
      if (remainingMs <= 0) attempt();
      else schedule(remainingMs);
    };
    schedule(AUTO_UPDATE_STARTUP_DELAY_MS);
    document.addEventListener("visibilitychange", onVisibilityChange);
    return () => {
      disposed = true;
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", onVisibilityChange);
    };
  }, []);
}

/** 更新ピルを表示すべき状態か。更新ありは新しい版数が分かる場合に限る。 */
export function shouldShowUpdatePill(state: UpdaterStateSnapshot | null): boolean {
  return (
    state !== null &&
    state.enabled &&
    UPDATE_PILL_PHASES.includes(state.status) &&
    (state.status !== "available" || formatSimVer(state.availableVersion ?? "").length > 0)
  );
}

/** 更新ピル・モバイルメニューの文言。更新ありは「vX.Y に更新」、適用中は進捗または適用中を示す。 */
export function updatePillLabel(t: TFunction, state: UpdaterStateSnapshot): string {
  const percent = state.status === "downloading" ? downloadPercent(state) : null;
  if (state.status === "available") return t("updater.badgeAvailable", { version: formatSimVer(state.availableVersion ?? "") });
  return percent === null ? t("updater.badgeInstalling") : t("updater.badgeDownloading", { percent });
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
  silentInFlight = false;
  manualInFlight = 0;
  manualOpSeq = 0;
  resetEpoch += 1;
  listeners.clear();
}
