import type { FsListDirEntry } from "@nexum/rpc-types";
import { useEffect, useRef, useState, type MouseEvent as ReactMouseEvent, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import type { RpcCaller } from "../daemon-client";
import { formatUserErrorMessage } from "../errors/formatUserError";
import { classifyFileKind } from "./fileKind";
import { ancestorDirs, comparable } from "./fileLinkParser";
import { FileTypeIcon, FileViewerIcon } from "./fileViewerIcons";

interface DirState {
  entries: FsListDirEntry[];
  loading: boolean;
  error: string | null;
}

export interface FileTreePaneProps {
  rpc: RpcCaller;
  workspaceId: string;
  sessionId?: string;
  /** ツリーのルート（`fs.read_file` の `root_path`）。 */
  rootPath: string;
  /** 表示中ファイル。祖先ディレクトリを自動展開してハイライトする。 */
  activePath: string;
  /** パンくず等から移動を要求されたディレクトリ。祖先を展開してスクロールする（`seq` 更新で同じパスも再要求）。 */
  revealRequest: RevealRequest | null;
  onOpenFile: (path: string) => void;
  onEntryContextMenu?: (event: ReactMouseEvent, entry: FsListDirEntry) => void;
}

export interface RevealRequest {
  path: string;
  seq: number;
}

/** 循環ディレクトリ・深い symlink 連鎖でも再帰を打ち切る展開深さの上限。 */
const MAX_DEPTH = 32;

const sortEntries = (entries: FsListDirEntry[]) =>
  [...entries].sort((a, b) =>
    a.kind === b.kind ? a.name.localeCompare(b.name) : a.kind === "directory" ? -1 : 1,
  );

/** `fs.list_dir` による遅延展開・名前フィルタ付きの右側ファイルツリー。 */
export function FileTreePane({
  rpc,
  workspaceId,
  sessionId,
  rootPath,
  activePath,
  revealRequest,
  onOpenFile,
  onEntryContextMenu,
}: FileTreePaneProps) {
  const { t } = useTranslation();
  // ディレクトリ状態・展開・要求済みはすべて `comparable` キーで持ち、`\` / `/` や大小文字の揺れを吸収する。
  const [dirs, setDirs] = useState<Map<string, DirState>>(() => new Map());
  const [expanded, setExpanded] = useState<Set<string>>(() => new Set());
  const [filter, setFilter] = useState("");
  const requested = useRef(new Set<string>());
  const generation = useRef(0);
  const listRef = useRef<HTMLDivElement>(null);
  const rootKey = comparable(rootPath);

  const load = (path: string) => {
    const key = comparable(path);
    if (requested.current.has(key)) return;
    requested.current.add(key);
    const gen = generation.current;
    setDirs((prev) => new Map(prev).set(key, { entries: [], loading: true, error: null }));
    rpc("fs.list_dir", { workspace_id: workspaceId, ...(sessionId ? { session_id: sessionId } : {}), path, include_hidden: false })
      .then((result) => {
        if (gen !== generation.current) return;
        setDirs((prev) => new Map(prev).set(key, { entries: sortEntries(result.entries), loading: false, error: null }));
      })
      .catch((error: unknown) => {
        if (gen !== generation.current) return;
        requested.current.delete(key);
        const message = formatUserErrorMessage(error);
        setDirs((prev) => new Map(prev).set(key, { entries: [], loading: false, error: message }));
      });
  };

  const expandTo = (path: string, includeSelf: boolean) => {
    const chain = ancestorDirs(path, rootPath);
    if (includeSelf) chain.push(path);
    setExpanded((prev) => {
      const next = new Set(prev);
      for (const dir of chain) next.add(comparable(dir));
      return next;
    });
    for (const dir of chain) load(dir);
  };

  // ルート・スコープが変わったらキャッシュを捨て、世代を進めて旧 `fs.list_dir` 応答を破棄する。
  useEffect(() => {
    generation.current += 1;
    requested.current.clear();
    setDirs(new Map());
    setExpanded(new Set());
    load(rootPath);
  }, [rootPath, workspaceId, sessionId]);

  useEffect(() => {
    expandTo(activePath, false);
  }, [activePath, rootPath, workspaceId, sessionId]);

  useEffect(() => {
    if (revealRequest) expandTo(revealRequest.path, true);
  }, [revealRequest]);

  const scrollKey = comparable(revealRequest?.path ?? activePath);
  useEffect(() => {
    const rows = listRef.current?.querySelectorAll<HTMLElement>("[data-tree-path]") ?? [];
    for (const row of rows) {
      if (comparable(row.dataset.treePath ?? "") === scrollKey) {
        row.scrollIntoView?.({ block: "nearest" });
        break;
      }
    }
  }, [scrollKey, revealRequest, dirs]);

  const toggle = (entry: FsListDirEntry) => {
    const key = comparable(entry.path);
    if (expanded.has(key)) {
      setExpanded((prev) => {
        const next = new Set(prev);
        next.delete(key);
        return next;
      });
      return;
    }
    setExpanded((prev) => new Set(prev).add(key));
    load(entry.path);
  };

  const anyExpanded = [...expanded].some((key) => key !== rootKey);
  const toggleAll = () => {
    if (anyExpanded) {
      setExpanded(new Set([rootKey]));
      return;
    }
    const known = [...dirs.values()].flatMap((state) => state.entries).filter((entry) => entry.kind === "directory");
    setExpanded(new Set([rootKey, ...known.map((entry) => comparable(entry.path))]));
    for (const entry of known) load(entry.path);
  };

  const query = filter.trim().toLowerCase();
  const activeKey = comparable(activePath);
  const revealKey = revealRequest ? comparable(revealRequest.path) : null;

  /** フィルタ中は名前一致のファイルと、読み込み済みの子孫に一致を含むディレクトリだけを残す。 */
  const matches = (entry: FsListDirEntry, ancestors: ReadonlySet<string>): boolean => {
    if (!query || entry.name.toLowerCase().includes(query)) return true;
    const key = comparable(entry.path);
    if (entry.kind !== "directory" || ancestors.size > MAX_DEPTH || ancestors.has(key)) return false;
    const nested = new Set(ancestors).add(key);
    return (dirs.get(key)?.entries ?? []).some((child) => matches(child, nested));
  };

  const renderDir = (path: string, depth: number, ancestors: ReadonlySet<string>): ReactNode => {
    const key = comparable(path);
    if (depth > MAX_DEPTH || ancestors.has(key)) return null;
    const state = dirs.get(key);
    if (!state) return null;
    const lineage = new Set(ancestors).add(key);
    if (state.loading && state.entries.length === 0) {
      return (
        <div className="fv-tree-note" style={{ paddingLeft: depth * 14 + 8 }}>
          {t("fileViewer.loading")}
        </div>
      );
    }
    if (state.error) {
      return (
        <div className="fv-tree-note fv-tree-error" role="alert" style={{ paddingLeft: depth * 14 + 8 }}>
          {state.error}{" "}
          <button type="button" className="button" onClick={() => load(path)}>
            {t("recovery.retryLoad")}
          </button>
        </div>
      );
    }
    const visible = state.entries.filter((entry) => matches(entry, lineage));
    if (visible.length === 0 && depth === 0) {
      return <div className="fv-tree-note">{t("fileViewer.emptyDir")}</div>;
    }
    return visible.map((entry) => {
      const entryKey = comparable(entry.path);
      const directory = entry.kind === "directory";
      const open = directory && (expanded.has(entryKey) || (query !== "" && dirs.has(entryKey)));
      const active = !directory && entryKey === activeKey;
      return (
        <div key={entry.path} role="none">
          <button
            type="button"
            role="treeitem"
            aria-expanded={directory ? open : undefined}
            aria-selected={active}
            className="fv-tree-row"
            data-active={active ? "true" : undefined}
            data-revealed={entryKey === revealKey ? "true" : undefined}
            data-tree-path={entry.path}
            data-hidden-entry={entry.is_hidden ? "true" : undefined}
            style={{ paddingLeft: depth * 14 + 6 }}
            title={entry.relative_path}
            onClick={() => (directory ? toggle(entry) : onOpenFile(entry.path))}
            onContextMenu={directory || !onEntryContextMenu ? undefined : (event) => onEntryContextMenu(event, entry)}
          >
            <span className="fv-tree-chevron" aria-hidden="true">
              {directory && <Icon name={open ? "chevronDown" : "chevronRight"} />}
            </span>
            {directory ? null : <FileTypeIcon name={entry.name} />}
            <span className="fv-tree-name" data-file-kind={classifyFileKind(entry.name, { isDir: directory })}>
              {entry.name}
            </span>
          </button>
          {open && <div role="group">{renderDir(entry.path, depth + 1, lineage)}</div>}
        </div>
      );
    });
  };

  return (
    <aside className="fv-tree" data-file-tree-pane="true">
      <div className="fv-tree-search">
        <Icon name="search" />
        <input
          type="search"
          value={filter}
          placeholder={t("fileViewer.searchFiles")}
          aria-label={t("fileViewer.searchFiles")}
          onChange={(event) => setFilter(event.target.value)}
        />
        <button
          type="button"
          className="fv-icon-btn"
          title={anyExpanded ? t("fileViewer.collapseAll") : t("fileViewer.expandAll")}
          aria-label={anyExpanded ? t("fileViewer.collapseAll") : t("fileViewer.expandAll")}
          onClick={toggleAll}
        >
          <FileViewerIcon name="expandCollapse" />
        </button>
      </div>
      <div className="fv-tree-list" role="tree" ref={listRef}>
        {renderDir(rootPath, 0, new Set())}
      </div>
    </aside>
  );
}
