import { formatUserErrorMessage } from "./errors/formatUserError";

/** OS ネイティブダイアログの拡張子フィルタ（拡張子は先頭ドットなし）。 */
export interface FileDialogFilter {
  name: string;
  extensions: string[];
}

/** デスクトップシェルの参照ダイアログ結果。キャンセル時は `{ canceled: true, path: null }`。 */
export interface PickPathResult {
  canceled: boolean;
  path: string | null;
}

export interface PickDirectoryOptions {
  title?: string;
  defaultPath?: string;
}

export interface PickFileOptions extends PickDirectoryOptions {
  filters?: FileDialogFilter[];
}

function internals(): TauriInternals | null {
  const value = typeof window === "undefined" ? undefined : window.__TAURI_INTERNALS__;
  return typeof value?.invoke === "function" ? value : null;
}

/** Tauri v2 デスクトップシェルの IPC ブリッジが利用可能か。ブラウザ・リモート PWA では `false`。 */
export function isDesktopDialogAvailable(): boolean {
  return internals() !== null;
}

/** 同時に開けるネイティブダイアログは 1 つまで。画面内の他の参照ボタンとも共有する。 */
let dialogInFlight = false;

async function invokeDialog(command: string, args: Record<string, unknown>): Promise<PickPathResult> {
  const bridge = internals();
  if (!bridge) throw new Error("desktop dialog bridge unavailable");
  if (dialogInFlight) return { canceled: true, path: null };
  dialogInFlight = true;
  try {
    return await bridge.invoke<PickPathResult>(command, args);
  } catch (err) {
    // Web への切替判定に使う未登録エラー以外は、OS・Tauri の生文言を表示用文言へ置き換えて投げ直す。
    if (isDesktopDialogUnavailableError(err)) throw err;
    throw new Error(formatUserErrorMessage(err));
  } finally {
    dialogInFlight = false;
  }
}

/**
 * Web の参照モーダルへ切り替えるべき失敗か。ブリッジ未定義とシェル側のコマンド未登録だけを対象とし、
 * 多重起動（busy）や権限拒否などダイアログ自体は存在する失敗では `false` を返す。
 */
export function isDesktopDialogUnavailableError(error: unknown): boolean {
  const message = error instanceof Error ? error.message : String(error);
  return /desktop dialog bridge unavailable|command \S+ not found|unknown command/i.test(message);
}

/**
 * OS ネイティブのフォルダ選択ダイアログを開く。別のダイアログが開いている間は即キャンセル扱いで返す。
 * ブリッジが無い環境、またはシェル側にコマンドが登録されていない場合は reject する。
 * その他の失敗は内部値を除いた表示用文言の `Error` で reject する。
 */
export function pickDesktopDirectory({ title, defaultPath }: PickDirectoryOptions = {}): Promise<PickPathResult> {
  return invokeDialog("desktop_pick_directory", { title, defaultPath });
}

/**
 * OS ネイティブのファイル選択ダイアログを開く。別のダイアログが開いている間は即キャンセル扱いで返す。
 * ブリッジが無い環境、またはシェル側にコマンドが登録されていない場合は reject する。
 * その他の失敗は内部値を除いた表示用文言の `Error` で reject する。
 */
export function pickDesktopFile({ title, defaultPath, filters = [] }: PickFileOptions = {}): Promise<PickPathResult> {
  return invokeDialog("desktop_pick_file", { title, defaultPath, filters });
}
