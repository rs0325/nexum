import "./diff-viewer.css";
import type { WorktreeDiffResult } from "@nexum/rpc-types";
import { useEffect, useId, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import { useCore } from "../core-store";
import { parseUnifiedDiff, type DiffFile } from "./diffParser";

/** デーモンが返す差分本文の上限（512 KiB）。 */
const DIFF_LIMIT_BYTES = 512 * 1024;

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
  return `${(bytes / 1024 / 1024).toFixed(1)} MiB`;
}

function DiffFileView({ file, anchorId }: { file: DiffFile; anchorId: string }) {
  return (
    <section className="diff-file" id={anchorId}>
      <header className="diff-file-header mono">{file.path}</header>
      <table className="diff-table mono">
        <tbody>
          {file.rows.map((row, rowIndex) => (
            <tr key={rowIndex} className="diff-row" data-kind={row.kind}>
              <td className="diff-line-no">{row.oldLine}</td>
              <td className="diff-line-no">{row.newLine}</td>
              <td className="diff-code">
                <span className="diff-sign" aria-hidden="true">
                  {row.kind === "add" ? "+" : row.kind === "del" ? "-" : " "}
                </span>
                {row.text}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </section>
  );
}

/** worktree の Unstaged / Staged 差分をファイル統計と 2 列行番号付きで表示する Dock パネル。 */
export default function DiffViewerPanel({ workspaceId, worktreePath }: { workspaceId: string; worktreePath?: string }) {
  const { t } = useTranslation();
  const { store } = useCore();
  const [staged, setStaged] = useState(false);
  const [reloadKey, setReloadKey] = useState(0);
  const [result, setResult] = useState<WorktreeDiffResult | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const anchorPrefix = useId();

  useEffect(() => {
    let active = true;
    setLoading(true);
    setError(null);
    store
      .loadWorktreeDiff({ workspace_id: workspaceId, staged, ...(worktreePath ? { worktree_path: worktreePath } : {}) })
      .then(
        (diff) => active && setResult(diff),
        (err: unknown) => active && setError(err instanceof Error ? err.message : String(err)),
      )
      .finally(() => active && setLoading(false));
    return () => {
      active = false;
    };
  }, [store, workspaceId, worktreePath, staged, reloadKey]);

  const files = useMemo(() => (result ? parseUnifiedDiff(result.diff_text) : []), [result]);
  const anchors = useMemo(
    () => new Map(files.map((file, index) => [file.path, `${anchorPrefix}-file-${index}`])),
    [files, anchorPrefix],
  );

  return (
    <div className="diff-panel">
      <header className="diff-toolbar">
        <div className="segmented" role="group" aria-label={t("diff.mode")}>
          <button type="button" aria-pressed={!staged} onClick={() => setStaged(false)}>
            {t("diff.unstaged")}
          </button>
          <button type="button" aria-pressed={staged} onClick={() => setStaged(true)}>
            {t("diff.staged")}
          </button>
        </div>
        <span className="diff-path mono">{result?.worktree_path ?? worktreePath}</span>
        <button
          type="button"
          className="icon-button"
          aria-label={t("diff.reload")}
          title={t("diff.reload")}
          disabled={loading}
          onClick={() => setReloadKey((key) => key + 1)}
        >
          <Icon name="refresh" />
        </button>
      </header>
      {!error && result?.truncated && (
        <div className="diff-banner" role="status">
          {t("diff.truncated", { limit: formatBytes(DIFF_LIMIT_BYTES), total: formatBytes(result.total_bytes) })}
        </div>
      )}
      {error ? (
        <div className="panel-placeholder" role="alert">
          <p className="mono">{t("diff.loadFailed", { message: error })}</p>
        </div>
      ) : !result ? (
        <p className="panel-placeholder">{t("diff.loading")}</p>
      ) : result.files.length === 0 ? (
        <p className="panel-placeholder">{t("diff.empty")}</p>
      ) : (
        <div className="diff-body">
          <ul className="diff-stats" aria-label={t("diff.files")}>
            {result.files.map((file) => (
              <li key={file.path}>
                <button
                  type="button"
                  className="diff-stat mono"
                  onClick={() => document.getElementById(anchors.get(file.path) ?? "")?.scrollIntoView({ block: "start" })}
                >
                  <span className="diff-stat-path">{file.path}</span>
                  {file.is_binary ? (
                    <span className="tag">{t("diff.binary")}</span>
                  ) : (
                    <>
                      <span className="diff-stat-add">+{file.additions}</span>
                      <span className="diff-stat-del">-{file.deletions}</span>
                    </>
                  )}
                </button>
              </li>
            ))}
          </ul>
          {files.map((file, index) => (
            <DiffFileView key={`${file.path}:${index}`} file={file} anchorId={`${anchorPrefix}-file-${index}`} />
          ))}
        </div>
      )}
    </div>
  );
}
