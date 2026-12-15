import "./local-path-browser.css";
import type { FsBrowseEntry, FsBrowseLocalParams, FsBrowseLocalResult, FsQuickRoot } from "@nexum/rpc-types";
import { useEffect, useRef, useState, type KeyboardEvent as ReactKeyboardEvent } from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import type { FileDialogFilter } from "../desktop-dialog";
import { formatUserErrorMessage } from "../errors/formatUserError";
import { useLatestRequest } from "../panels/remoteShared";
import { Icon } from "./icons";

interface Crumb {
  label: string;
  path: string;
}

/** 絶対パスをクリック可能なパンくずへ分解する（`/`・`C:\` を先頭要素にする）。 */
export function breadcrumbs(path: string): Crumb[] {
  const separator = path.includes("\\") ? "\\" : "/";
  const crumbs: Crumb[] = [];
  let current = "";
  if (path.startsWith("/")) {
    current = "/";
    crumbs.push({ label: "/", path: "/" });
  }
  for (const part of path.split(/[\\/]/).filter(Boolean)) {
    if (current === "" && /^[a-zA-Z]:$/.test(part)) {
      current = `${part}${separator}`;
      crumbs.push({ label: current, path: current });
      continue;
    }
    current = current === "" || current.endsWith(separator) ? `${current}${part}` : `${current}${separator}${part}`;
    crumbs.push({ label: part, path: current });
  }
  return crumbs;
}

function joinChild(parent: string, name: string): string {
  const separator = parent.includes("\\") ? "\\" : "/";
  return parent.endsWith(separator) ? `${parent}${name}` : `${parent}${separator}${name}`;
}

/** `.ssh` のようなドットで始まる区切りを含むパスか。 */
const hasHiddenSegment = (path: string) => /(?:^|[\\/])\.[^\\/.]/.test(path);

export interface LocalPathBrowserModalProps {
  mode: "directory" | "file";
  title: string;
  /** 最初に開くパス。空ならデーモンのホームディレクトリ。 */
  initialPath: string;
  filters?: FileDialogFilter[];
  browse: (params: FsBrowseLocalParams) => Promise<FsBrowseLocalResult>;
  onSelect: (path: string) => void;
  onClose: () => void;
}

/**
 * `fs.browse_local` でデーモン側のフォルダを辿る Web 用の参照モーダル（遅延チャンク）。
 * 親の `<form>` や下層モーダルに影響しないよう、`document.body` へポータル描画し、
 * 送信ボタンを持たず、Escape は capture 段階で止めてこのモーダルだけを閉じる。
 */
export default function LocalPathBrowserModal({
  mode,
  title,
  initialPath,
  filters = [],
  browse,
  onSelect,
  onClose,
}: LocalPathBrowserModalProps) {
  const { t } = useTranslation();
  const request = useLatestRequest();
  const [result, setResult] = useState<FsBrowseLocalResult | null>(null);
  const [pathInput, setPathInput] = useState(initialPath);
  const [showHidden, setShowHidden] = useState(() => hasHiddenSegment(initialPath));
  const extensions = filters.flatMap((filter) => filter.extensions);
  const [filtered, setFiltered] = useState(extensions.length > 0);
  const [selected, setSelected] = useState<FsBrowseEntry | null>(null);
  const currentRef = useRef(initialPath);
  const pathInputRef = useRef<HTMLInputElement>(null);

  const load = (path: string) => {
    void request.run(
      () =>
        browse({
          ...(path ? { path } : {}),
          include_files: mode === "file",
          include_hidden: showHidden,
          ...(mode === "file" && filtered && extensions.length > 0 ? { extensions } : {}),
        }),
      (next) => {
        currentRef.current = next.current_path;
        setResult(next);
        setPathInput(next.current_path);
        setSelected(null);
      },
    );
  };

  useEffect(() => {
    load(currentRef.current);
  }, [showHidden, filtered]);

  useEffect(() => {
    pathInputRef.current?.focus();
  }, []);

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      event.preventDefault();
      event.stopPropagation();
      event.stopImmediatePropagation();
      onClose();
    };
    window.addEventListener("keydown", onKeyDown, { capture: true });
    return () => window.removeEventListener("keydown", onKeyDown, { capture: true });
  }, [onClose]);

  const target =
    mode === "directory" ? (selected?.path ?? result?.current_path) : selected?.kind === "file" ? selected.path : undefined;

  const activate = (entry: FsBrowseEntry) => {
    if (entry.kind === "directory") load(entry.path);
    else onSelect(entry.path);
  };

  const onEntryKeyDown = (event: ReactKeyboardEvent, entry: FsBrowseEntry) => {
    if (event.key !== "Enter") return;
    event.preventDefault();
    activate(entry);
  };

  const quickRoots: FsQuickRoot[] = result?.quick_roots ?? [];
  const home = quickRoots.find((root) => root.kind === "home");
  const filterLabel = filters.map((filter) => `${filter.name} (${filter.extensions.map((ext) => `*.${ext}`).join(", ")})`).join(", ");

  return createPortal(
    <div
      className="lpb-backdrop"
      data-path-browser-modal-root="true"
      onClick={(event) => {
        event.stopPropagation();
        onClose();
      }}
    >
      <section
        className="lpb-modal"
        role="dialog"
        aria-modal="true"
        aria-label={title}
        onClick={(event) => event.stopPropagation()}
        onKeyDown={(event) => event.stopPropagation()}
      >
        <header className="lpb-header">
          <h2>{title}</h2>
          <button type="button" className="icon-button ghost" aria-label={t("common.close")} onClick={onClose}>
            <Icon name="x" />
          </button>
        </header>

        <nav className="lpb-roots" aria-label={t("pathPicker.quickRoots")}>
          {home && (
            <>
              <button type="button" className="button" onClick={() => load(home.path)}>
                {t("pathPicker.home")}
              </button>
              <button type="button" className="button" onClick={() => load(joinChild(home.path, "Desktop"))}>
                {t("pathPicker.desktop")}
              </button>
            </>
          )}
          {quickRoots
            .filter((root) => root.kind !== "home")
            .map((root) => (
              <button key={root.path} type="button" className="button mono" onClick={() => load(root.path)}>
                {root.label}
              </button>
            ))}
        </nav>

        <div className="lpb-toolbar">
          <button
            type="button"
            className="icon-button"
            aria-label={t("pathPicker.parent")}
            title={t("pathPicker.parent")}
            disabled={!result?.parent_path}
            onClick={() => result?.parent_path && load(result.parent_path)}
          >
            ..
          </button>
          <input
            ref={pathInputRef}
            className="mono"
            aria-label={t("pathPicker.pathInput")}
            value={pathInput}
            onChange={(e) => setPathInput(e.target.value)}
            onKeyDown={(event) => {
              if (event.key !== "Enter") return;
              event.preventDefault();
              event.stopPropagation();
              load(pathInput.trim());
            }}
          />
          <button type="button" className="button" onClick={() => load(pathInput.trim())}>
            {t("pathPicker.go")}
          </button>
          <button
            type="button"
            className="icon-button"
            aria-label={t("pathPicker.refresh")}
            title={t("pathPicker.refresh")}
            onClick={() => load(currentRef.current)}
          >
            <Icon name="refresh" />
          </button>
        </div>

        {result && (
          <nav className="lpb-crumbs mono" aria-label={t("pathPicker.breadcrumb")}>
            {breadcrumbs(result.current_path).map((crumb) => (
              <button key={crumb.path} type="button" className="lpb-crumb" onClick={() => load(crumb.path)}>
                {crumb.label}
              </button>
            ))}
          </nav>
        )}

        <div className="lpb-options">
          <label className="lpb-check">
            <input type="checkbox" checked={showHidden} onChange={(e) => setShowHidden(e.target.checked)} />
            {t("pathPicker.showHidden")}
          </label>
          {mode === "file" && extensions.length > 0 && (
            <label className="lpb-check">
              <input type="checkbox" checked={filtered} onChange={(e) => setFiltered(e.target.checked)} />
              {t("pathPicker.filterOnly", { filter: filterLabel })}
            </label>
          )}
        </div>

        {request.failure !== null && (
          <p className="lpb-error" role="alert">
            <strong>{t("pathPicker.error")}</strong>
            <span>{formatUserErrorMessage(request.failure)}</span>
          </p>
        )}

        <ul className="lpb-list" role="listbox" aria-label={t("pathPicker.entries")} aria-busy={request.pending}>
          {request.pending && !result && <li className="lpb-status">{t("pathPicker.loading")}</li>}
          {result?.entries.length === 0 && <li className="lpb-status">{t("pathPicker.empty")}</li>}
          {result?.entries.map((entry) => (
            <li
              key={entry.path}
              role="option"
              tabIndex={0}
              aria-selected={selected?.path === entry.path}
              className="lpb-entry mono"
              data-kind={entry.kind}
              onClick={() => setSelected(entry)}
              onDoubleClick={() => activate(entry)}
              onKeyDown={(event) => onEntryKeyDown(event, entry)}
            >
              <Icon name={entry.kind === "directory" ? "folder" : "file"} />
              {entry.kind === "directory" ? `${entry.name}/` : entry.name}
            </li>
          ))}
          {result?.truncated && (
            <li className="lpb-status">{t("pathPicker.truncated", { count: result.entries.length })}</li>
          )}
        </ul>

        <footer className="lpb-footer">
          <span className="lpb-target mono" title={target}>
            {target ?? t("pathPicker.noSelection")}
          </span>
          <button type="button" className="button" onClick={onClose}>
            {t("pathPicker.cancel")}
          </button>
          <button
            type="button"
            className="button primary"
            disabled={!target}
            onClick={() => target && onSelect(target)}
          >
            {t(mode === "directory" ? "pathPicker.confirmDirectory" : "pathPicker.confirmFile")}
          </button>
        </footer>
      </section>
    </div>,
    document.body,
  );
}
