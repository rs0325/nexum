import "./path-picker.css";
import type { FsBrowseLocalParams, FsBrowseLocalResult } from "@nexum/rpc-types";
import { lazy, Suspense, useEffect, useId, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { useCore } from "../core-store";
import {
  isDesktopDialogAvailable,
  isDesktopDialogUnavailableError,
  pickDesktopDirectory,
  pickDesktopFile,
  type FileDialogFilter,
} from "../desktop-dialog";
import { Icon } from "./icons";

const LocalPathBrowserModal = lazy(() => import("./LocalPathBrowserModal"));

export type PathPickerMode = "directory" | "file";

const DRIVE_PATTERN = /^[a-zA-Z]:/;

/** 絶対パス（Unix `/`・`~`・Windows ドライブ・UNC）か。 */
export function isAbsolutePath(path: string): boolean {
  return /^(?:[/\\~]|[a-zA-Z]:)/.test(path);
}

function normalize(path: string): string {
  const slashed = path.replace(/[\\/]+/g, "/");
  return slashed.length > 1 ? slashed.replace(/\/+$/, "") || "/" : slashed;
}

/**
 * `path` が `root` 配下なら `/` 区切りの相対パスを返し、配下外または `..` を含む場合は `null` を返す。
 * 区切り文字の違いと連続区切りを吸収し、Windows のドライブ付きパスは大文字小文字を区別せず比較する。
 */
export function relativizePath(root: string, path: string): string | null {
  const base = normalize(root.trim());
  const target = normalize(path.trim());
  const fold = (value: string) => (DRIVE_PATTERN.test(base) ? value.toLowerCase() : value);
  if (fold(target) === fold(base)) return ".";
  const prefix = base.endsWith("/") ? base : `${base}/`;
  if (!fold(target).startsWith(fold(prefix))) return null;
  const relative = target.slice(prefix.length);
  return relative.split("/").includes("..") ? null : relative;
}

/** ワークスペース相対パスを `root` 基準の絶対パスへ戻す（ダイアログの初期位置用）。 */
function joinRoot(root: string, relative: string): string {
  const windows = DRIVE_PATTERN.test(root) || root.includes("\\");
  const separator = windows ? "\\" : "/";
  const tail = windows ? relative.replace(/\//g, "\\") : relative;
  return `${root.replace(/[\\/]+$/, "")}${separator}${tail}`;
}

/** 第 2 参照ボタン（例: フォルダ参照に並べるファイル参照）の設定。 */
export interface PathPickerSecondaryAction {
  mode: PathPickerMode;
  /** ボタンの表示文言。アクセシブル名にも使う。 */
  label: string;
  /** ダイアログタイトル。省略時は `mode` に応じた既定文言。 */
  title?: string;
  filters?: FileDialogFilter[];
  /** 省略時は親の `defaultPath`。 */
  defaultPath?: string;
}

interface BrowseTarget {
  mode: PathPickerMode;
  title: string;
  filters?: FileDialogFilter[];
  defaultPath?: string;
}

interface BrowserRequest extends BrowseTarget {
  initialPath: string;
}

export interface PathPickerInputProps {
  /** 入力欄のラベル。`<label htmlFor>` で入力欄だけへ紐付ける。 */
  label: string;
  labelClassName?: string;
  /** 外枠の追加クラス（`rp-wide`・`hs-field` など）。 */
  fieldClassName?: string;
  /** Harness Studio のグリッドで全幅にする。 */
  wide?: boolean;
  mode: PathPickerMode;
  value: string;
  /** 手入力と参照確定の双方で呼ばれる。参照のキャンセル時は呼ばれない。 */
  onChange: (path: string) => void;
  /** `value` が空のときの参照開始位置（例: `~/.ssh`、ワークスペースのルート）。 */
  defaultPath?: string;
  /** `mode === "file"` 時の拡張子フィルタ。 */
  filters?: FileDialogFilter[];
  /** 指定時、配下で選ばれた絶対パスを `/` 区切りの相対パスへ変換して渡す。 */
  relativeToRoot?: string;
  /** `true` なら `relativeToRoot` 配下外の選択を反映せず警告する。`false` なら絶対パスのまま渡す。 */
  requireWithinRoot?: boolean;
  placeholder?: string;
  required?: boolean;
  disabled?: boolean;
  mono?: boolean;
  /** 参照ボタンの表示文言（既定: 「参照…」）。 */
  browseLabel?: string;
  /** ネイティブダイアログ・Web モーダルのタイトル（既定: `mode` に応じた文言）。 */
  dialogTitle?: string;
  /** 指定時、別モードの参照ボタンを並べる。 */
  secondaryAction?: PathPickerSecondaryAction;
  /** Web モーダルの一覧取得。省略時はデーモンの `fs.browse_local` を呼ぶ。 */
  browseLocal?: (params: FsBrowseLocalParams) => Promise<FsBrowseLocalResult>;
}

/**
 * 手入力・貼り付けに「参照…」ボタンを添えたパス入力欄。
 * デスクトップでは OS ネイティブダイアログを開き、ブラウザ・リモート PWA やダイアログ失敗時は
 * 遅延ロードの `LocalPathBrowserModal`（`fs.browse_local`）で選ばせる。
 */
export function PathPickerInput({
  label,
  labelClassName,
  fieldClassName,
  wide,
  mode,
  value,
  onChange,
  defaultPath,
  filters,
  relativeToRoot,
  requireWithinRoot,
  placeholder,
  required,
  disabled,
  mono = true,
  browseLabel,
  dialogTitle,
  secondaryAction,
  browseLocal,
}: PathPickerInputProps) {
  const { t } = useTranslation();
  const { connection } = useCore();
  const inputId = useId();
  const mountedRef = useRef(true);
  const [busy, setBusy] = useState(false);
  const [browser, setBrowser] = useState<BrowserRequest | null>(null);
  const [outsideRoot, setOutsideRoot] = useState(false);
  const defaultTitle = (target: PathPickerMode) =>
    t(target === "directory" ? "pathPicker.selectDirectory" : "pathPicker.selectFile");
  const primary: BrowseTarget = { mode, title: dialogTitle ?? defaultTitle(mode), filters, defaultPath };

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const startPath = (fallback: string | undefined): string => {
    const current = value.trim();
    if (!current) return fallback ?? relativeToRoot ?? "";
    return relativeToRoot && !isAbsolutePath(current) ? joinRoot(relativeToRoot, current) : current;
  };

  const apply = (picked: string) => {
    if (relativeToRoot) {
      const relative = relativizePath(relativeToRoot, picked);
      if (relative === null && requireWithinRoot) {
        setOutsideRoot(true);
        return;
      }
      onChange(relative ?? picked);
    } else {
      onChange(picked);
    }
    setOutsideRoot(false);
  };

  const browse = async (target: BrowseTarget) => {
    const start = startPath(target.defaultPath) || undefined;
    if (isDesktopDialogAvailable()) {
      setBusy(true);
      try {
        const options = { title: target.title, defaultPath: start };
        const result =
          target.mode === "directory"
            ? await pickDesktopDirectory(options)
            : await pickDesktopFile({ ...options, filters: target.filters });
        if (mountedRef.current && !result.canceled && result.path) apply(result.path);
        return;
      } catch (err) {
        // シェル側のコマンド未登録時だけ Web ブラウザへ切り替え、多重起動・権限拒否などでは何もしない。
        if (!isDesktopDialogUnavailableError(err)) return;
      } finally {
        if (mountedRef.current) setBusy(false);
      }
      if (!mountedRef.current) return;
    }
    setBrowser({ ...target, initialPath: start ?? "" });
  };

  const secondary: BrowseTarget | null = secondaryAction
    ? {
        mode: secondaryAction.mode,
        title: secondaryAction.title ?? defaultTitle(secondaryAction.mode),
        filters: secondaryAction.filters,
        defaultPath: secondaryAction.defaultPath ?? defaultPath,
      }
    : null;

  return (
    <div className={["path-picker-field", fieldClassName].filter(Boolean).join(" ")} data-wide={wide || undefined}>
      <label htmlFor={inputId} className={labelClassName}>
        {label}
      </label>
      <div className="path-picker-row">
        <input
          id={inputId}
          className={mono ? "mono" : undefined}
          value={value}
          placeholder={placeholder}
          required={required}
          disabled={disabled}
          onChange={(e) => {
            setOutsideRoot(false);
            onChange(e.target.value);
          }}
        />
        <button
          type="button"
          className="button path-picker-button"
          aria-label={t("pathPicker.browseFor", { label })}
          title={t("pathPicker.browseFor", { label })}
          disabled={disabled || busy}
          onClick={() => void browse(primary)}
        >
          <Icon name="folder" />
          {browseLabel ?? t("pathPicker.browse")}
        </button>
        {secondaryAction && secondary && (
          <button
            type="button"
            className="button path-picker-button"
            disabled={disabled || busy}
            onClick={() => void browse(secondary)}
          >
            <Icon name={secondary.mode === "directory" ? "folder" : "file"} />
            {secondaryAction.label}
          </button>
        )}
      </div>
      {outsideRoot && (
        <p className="path-picker-warning" role="alert">
          {t("pathPicker.outsideRoot", { root: relativeToRoot })}
        </p>
      )}
      {browser !== null && (
        <Suspense fallback={null}>
          <LocalPathBrowserModal
            mode={browser.mode}
            title={browser.title}
            initialPath={browser.initialPath}
            filters={browser.filters}
            browse={browseLocal ?? ((params) => connection.callRpc("fs.browse_local", params))}
            onSelect={(picked) => {
              setBrowser(null);
              apply(picked);
            }}
            onClose={() => setBrowser(null)}
          />
        </Suspense>
      )}
    </div>
  );
}
