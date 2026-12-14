import { useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import {
  copyToClipboard,
  parseDelimitedText,
  tableToCsv,
  tableToMarkdown,
} from "./clipboardFormatters";

export interface CsvTableBlockProps {
  source: string;
  format: "csv" | "tsv";
  defaultRowLimit?: number;
}

const DEFAULT_ROW_LIMIT = 200;

/** CSV / TSV コードブロックを RFC 4180 パースして整形テーブル描画する。 */
export function CsvTableBlock({
  source,
  format,
  defaultRowLimit = DEFAULT_ROW_LIMIT,
}: CsvTableBlockProps) {
  const { t } = useTranslation();
  const [showSource, setShowSource] = useState(false);
  const [expanded, setExpanded] = useState(false);
  const [copiedKind, setCopiedKind] = useState<"csv" | "md" | null>(null);

  const parsed = useMemo(() => {
    const rows = parseDelimitedText(source, format === "tsv" ? "\t" : ",");
    if (rows.length === 0) {
      return { headers: [] as string[], bodyRows: [] as string[][], columnCount: 0 };
    }
    let columnCount = rows[0].length;
    for (let i = 1; i < rows.length; i += 1) {
      if (rows[i].length > columnCount) {
        columnCount = rows[i].length;
      }
    }
    const headers = Array.from({ length: columnCount }, (_, idx) => rows[0][idx] ?? "");
    return {
      headers,
      bodyRows: rows.slice(1),
      columnCount,
    };
  }, [source, format]);

  const visibleRows = useMemo(() => {
    if (expanded || parsed.bodyRows.length <= defaultRowLimit) {
      return parsed.bodyRows;
    }
    return parsed.bodyRows.slice(0, defaultRowLimit);
  }, [parsed.bodyRows, expanded, defaultRowLimit]);

  const handleCopyCsv = async () => {
    const csvText =
      format === "csv"
        ? source
        : tableToCsv(parsed.headers, parsed.bodyRows);
    const ok = await copyToClipboard(csvText);
    if (ok) {
      setCopiedKind("csv");
      window.setTimeout(() => setCopiedKind((prev) => (prev === "csv" ? null : prev)), 1500);
    }
  };

  const handleCopyMarkdown = async () => {
    const mdText = tableToMarkdown(parsed.headers, parsed.bodyRows);
    const ok = await copyToClipboard(mdText);
    if (ok) {
      setCopiedKind("md");
      window.setTimeout(() => setCopiedKind((prev) => (prev === "md" ? null : prev)), 1500);
    }
  };

  const hasTable = parsed.headers.length > 0;

  return (
    <div className="rm-block rm-csv-block" data-rich-block={format}>
      <div className="rm-block-header">
        <span className="rm-block-lang mono">{format.toUpperCase()}</span>
        {hasTable && (
          <span className="rm-block-meta muted">
            {parsed.bodyRows.length} rows × {parsed.columnCount} cols
          </span>
        )}
        <div className="rm-block-actions">
          <button
            type="button"
            className="rm-action-btn"
            aria-pressed={showSource}
            onClick={() => setShowSource((prev) => !prev)}
          >
            <Icon name={showSource ? "eye" : "code"} />
            <span>{showSource ? t("richMessage.viewRendered") : t("richMessage.viewSource")}</span>
          </button>
          <button type="button" className="rm-action-btn" onClick={() => void handleCopyCsv()}>
            <Icon name={copiedKind === "csv" ? "check" : "copy"} />
            <span>{t("richMessage.copyCsv")}</span>
          </button>
          <button type="button" className="rm-action-btn" onClick={() => void handleCopyMarkdown()}>
            <Icon name={copiedKind === "md" ? "check" : "copy"} />
            <span>{t("richMessage.copyMarkdown")}</span>
          </button>
        </div>
      </div>

      {showSource || !hasTable ? (
        <pre className="rm-code-pre">
          <code>{source}</code>
        </pre>
      ) : (
        <div className="rm-table-scroll">
          <table className="rm-table">
            <thead>
              <tr>
                {parsed.headers.map((header, colIdx) => (
                  <th key={colIdx}>{header}</th>
                ))}
              </tr>
            </thead>
            <tbody>
              {visibleRows.map((row, rowIdx) => (
                <tr key={rowIdx}>
                  {parsed.headers.map((_, colIdx) => (
                    <td key={colIdx}>{row[colIdx] ?? ""}</td>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
          {!expanded && parsed.bodyRows.length > defaultRowLimit && (
            <div className="rm-table-footer">
              <button
                type="button"
                className="rm-action-btn"
                onClick={() => setExpanded(true)}
              >
                {t("richMessage.csvExpandAll", { count: parsed.bodyRows.length })}
              </button>
            </div>
          )}
        </div>
      )}
    </div>
  );
}
