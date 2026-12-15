// ファイルビューア・統合ブラウザー専用の自作 SVG アイコン（本リポジトリ MIT）。
// 共通 `Icon` に無い図形とブランド色付きアイコンだけをここに置く。

const STROKE_PATHS = {
  wrap: "M4 6h16M4 12h13a3 3 0 0 1 0 6h-4M15 16l-2 2 2 2M4 18h5",
  maximize: "M14 4h6v6M10 20H4v-6M20 4l-7 7M4 20l7-7",
  restore: "M4 14h6v6M20 10h-6V4M10 14l-6 6M14 10l6-6",
  tree: "M5 4v16M5 8h5M5 16h5M12 6h7v4h-7zM12 14h7v4h-7z",
  externalLink: "M14 4h6v6M20 4l-9 9M18 14v5a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1V7a1 1 0 0 1 1-1h5",
  globe: "M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18ZM3 12h18M12 3c2.5 2.6 3.8 5.6 3.8 9s-1.3 6.4-3.8 9c-2.5-2.6-3.8-5.6-3.8-9S9.5 5.6 12 3Z",
  arrowLeft: "M19 12H5M11 6l-6 6 6 6",
  arrowRight: "M5 12h14M13 6l6 6-6 6",
  link: "M10 14a4 4 0 0 0 5.7 0l3-3a4 4 0 0 0-5.7-5.7l-1 1M14 10a4 4 0 0 0-5.7 0l-3 3a4 4 0 0 0 5.7 5.7l1-1",
  expandCollapse: "M8 9l4-4 4 4M8 15l4 4 4-4",
} as const;

export type FileViewerIconName = keyof typeof STROKE_PATHS;

export function FileViewerIcon({ name }: { name: FileViewerIconName }) {
  return (
    <svg viewBox="0 0 24 24" aria-hidden="true">
      <path d={STROKE_PATHS[name]} />
    </svg>
  );
}

/** 外部エディタ（`EditorKind`）とエクスプローラーの選択肢アイコン。 */
export function EditorIcon({ kind }: { kind: EditorKind | "explorer" }) {
  switch (kind) {
    case "vscode":
      return (
        <svg viewBox="0 0 24 24" aria-hidden="true" className="fv-brand-icon">
          <path fill="#0065a9" stroke="none" d="M17 2.5 21.5 4.7v14.6L17 21.5 7.6 13l-4.1 3.1L2 15.3V8.7l1.5-.8L7.6 11z" />
          <path fill="#007acc" stroke="none" d="M17 2.5v19L7.6 13 17 6.9z" />
          <path fill="#1f9cf0" stroke="none" d="M17 2.5 21.5 4.7v2.5L17 6.9 7.6 13 3.5 9.8l4.1-1.8z" />
        </svg>
      );
    case "intellij":
      return (
        <svg viewBox="0 0 24 24" aria-hidden="true" className="fv-brand-icon">
          <path fill="#fe315d" stroke="none" d="M2 2h12L2 14z" />
          <path fill="#f97a12" stroke="none" d="M22 2v12L10 2z" />
          <path fill="#087cfa" stroke="none" d="M2 22V10l12 12z" />
          <path fill="#21d789" stroke="none" d="M22 22H10l12-12z" />
          <path fill="#000" stroke="none" d="M5 5h14v14H5z" />
          <path fill="#fff" stroke="none" d="M7 16h5v1.2H7zM7.4 7.5h1.4v5.8H7.4zM10.3 7.5h3.2v1.1h-1v4.7h-1.2V8.6h-1z" />
        </svg>
      );
    case "cursor":
      return (
        <svg viewBox="0 0 24 24" aria-hidden="true" className="fv-brand-icon">
          <path fill="#1e1e1e" stroke="none" d="M12 2 21 7v10l-9 5-9-5V7z" />
          <path fill="#e6e6e6" stroke="none" d="M12 4.3 19 8.2v7.6L12 12z" />
          <path fill="#9a9a9a" stroke="none" d="M5 8.2 12 12v7.7L5 15.8z" />
        </svg>
      );
    case "zed":
      return (
        <svg viewBox="0 0 24 24" aria-hidden="true" className="fv-brand-icon">
          <path fill="#084ccf" stroke="none" d="M3 3h18v18H3z" />
          <path fill="#fff" stroke="none" d="M7 7h10v2l-7 6h7v2H7v-2l7-6H7z" />
        </svg>
      );
    case "explorer":
      return (
        <svg viewBox="0 0 24 24" aria-hidden="true" className="fv-brand-icon">
          <path fill="#e8a317" stroke="none" d="M2 6a1 1 0 0 1 1-1h6l2 2h10a1 1 0 0 1 1 1v11a1 1 0 0 1-1 1H3a1 1 0 0 1-1-1z" />
          <path fill="#ffcb3d" stroke="none" d="M2 10h20v9a1 1 0 0 1-1 1H3a1 1 0 0 1-1-1z" />
        </svg>
      );
  }
}

type FileBadge = { text: string; tone: string } | "archive" | "image" | "file";

function fileBadge(name: string): FileBadge {
  const ext = /\.([^.\\/]+)$/.exec(name)?.[1]?.toLowerCase() ?? "";
  switch (ext) {
    case "json":
    case "jsonc":
      return { text: "{}", tone: "#e5c07b" };
    case "html":
    case "htm":
      return { text: "#", tone: "#e44d26" };
    case "ts":
    case "tsx":
    case "mts":
    case "cts":
      return { text: "TS", tone: "#3178c6" };
    case "js":
    case "jsx":
    case "mjs":
    case "cjs":
      return { text: "JS", tone: "#d4b830" };
    case "rs":
      return { text: "RS", tone: "#dea584" };
    case "md":
    case "markdown":
      return { text: "M↓", tone: "#519aba" };
    case "css":
    case "scss":
      return { text: "#", tone: "#563d7c" };
    case "py":
      return { text: "PY", tone: "#3572a5" };
    case "toml":
    case "yaml":
    case "yml":
      return { text: "⚙", tone: "#8a8f98" };
    case "zip":
    case "gz":
    case "tgz":
    case "7z":
    case "rar":
    case "tar":
      return "archive";
    case "png":
    case "jpg":
    case "jpeg":
    case "gif":
    case "webp":
    case "bmp":
    case "ico":
    case "svg":
      return "image";
    default:
      return "file";
  }
}

/** ファイルツリー・タブ用の拡張子別アイコン。 */
export function FileTypeIcon({ name }: { name: string }) {
  const badge = fileBadge(name);
  if (badge === "archive") {
    return (
      <svg viewBox="0 0 24 24" aria-hidden="true" className="fv-file-icon" data-file-kind="archive">
        <path fill="#c98a2b" stroke="none" d="M3 6a1 1 0 0 1 1-1h5l2 2h9a1 1 0 0 1 1 1v11a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1z" />
        <path fill="#5c3d12" stroke="none" d="M11 9h2v1.5h-2zM13 10.5h2V12h-2zM11 12h2v1.5h-2zM13 13.5h2V15h-2z" />
      </svg>
    );
  }
  if (badge === "image") {
    return (
      <svg viewBox="0 0 24 24" aria-hidden="true" className="fv-file-icon" data-file-kind="image">
        <path stroke="#a074c4" d="M4 5h16v14H4zM20 16l-5-5-4 4-2-2-5 5" />
      </svg>
    );
  }
  if (badge === "file") {
    return (
      <svg viewBox="0 0 24 24" aria-hidden="true" className="fv-file-icon" data-file-kind="file">
        <path d="M6 3h8l4 4v14H6zM14 3v4h4" />
      </svg>
    );
  }
  return (
    <span className="fv-file-badge" style={{ color: badge.tone }} aria-hidden="true">
      {badge.text}
    </span>
  );
}
