import {
  createElement,
  useEffect,
  useMemo,
  useState,
  type CSSProperties,
  type ReactNode,
} from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import { copyToClipboard } from "./clipboardFormatters";

export interface MermaidBlockProps {
  source: string;
  streaming?: boolean;
}

/**
 * 厳格ホワイトリスト方式で許可する SVG 要素マップ（小文字キー → 正規 SVG タグ名）。
 * `<script>`, `<foreignObject>`, `<animate>`, `<set>`, `<animateTransform>`, `<animateMotion>`,
 * `<image>`, `<feImage>`, `<iframe>`, `<object>`, `<embed>` 等は構造的に除外する。
 */
const ALLOWED_SVG_TAG_MAP: Record<string, string> = {
  svg: "svg",
  g: "g",
  path: "path",
  rect: "rect",
  circle: "circle",
  ellipse: "ellipse",
  line: "line",
  polyline: "polyline",
  polygon: "polygon",
  text: "text",
  tspan: "tspan",
  textpath: "textPath",
  defs: "defs",
  marker: "marker",
  symbol: "symbol",
  use: "use",
  clippath: "clipPath",
  mask: "mask",
  lineargradient: "linearGradient",
  radialgradient: "radialGradient",
  stop: "stop",
  title: "title",
  desc: "desc",
  style: "style",
  a: "a",
  pattern: "pattern",
  switch: "switch",
};

const URL_ATTR_LOCAL_NAMES = new Set(["href", "src", "action", "formaction"]);
const SAFE_FRAGMENT_RE = /^#[A-Za-z0-9_:-]+$/;

const SVG_ATTR_MAP: Record<string, string> = {
  class: "className",
  "xlink:href": "xlinkHref",
  "xmlns:xlink": "xmlnsXlink",
  "xml:space": "xmlSpace",
  "xml:lang": "xmlLang",
  "stroke-width": "strokeWidth",
  "stroke-dasharray": "strokeDasharray",
  "stroke-dashoffset": "strokeDashoffset",
  "stroke-linecap": "strokeLinecap",
  "stroke-linejoin": "strokeLinejoin",
  "stroke-miterlimit": "strokeMiterlimit",
  "stroke-opacity": "strokeOpacity",
  "fill-opacity": "fillOpacity",
  "fill-rule": "fillRule",
  "clip-path": "clipPath",
  "clip-rule": "clipRule",
  "font-family": "fontFamily",
  "font-size": "fontSize",
  "font-weight": "fontWeight",
  "font-style": "fontStyle",
  "text-anchor": "textAnchor",
  "dominant-baseline": "dominantBaseline",
  "alignment-baseline": "alignmentBaseline",
  "marker-start": "markerStart",
  "marker-mid": "markerMid",
  "marker-end": "markerEnd",
  "stop-color": "stopColor",
  "stop-opacity": "stopOpacity",
  "color-interpolation-filters": "colorInterpolationFilters",
  "pointer-events": "pointerEvents",
  "shape-rendering": "shapeRendering",
  "text-rendering": "textRendering",
  "vector-effect": "vectorEffect",
  "letter-spacing": "letterSpacing",
  "word-spacing": "wordSpacing",
  "baseline-shift": "baselineShift",
  tabindex: "tabIndex",
  "viewbox": "viewBox",
  "preserveaspectratio": "preserveAspectRatio",
  "markerwidth": "markerWidth",
  "markerheight": "markerHeight",
  "markerunits": "markerUnits",
  "refx": "refX",
  "refy": "refY",
  "gradientunits": "gradientUnits",
  "gradienttransform": "gradientTransform",
  "patternunits": "patternUnits",
  "patterntransform": "patternTransform",
  "clippathunits": "clipPathUnits",
  "maskunits": "maskUnits",
  "spreadmethod": "spreadMethod",
  "startoffset": "startOffset",
};

function decodeCssEscapes(input: string): string {
  return input
    .replace(/\r\n|\r|\f/g, "\n")
    .replace(/\\([0-9a-fA-F]{1,6})[\t\n ]?/g, (_, hex: string) => {
      const code = Number.parseInt(hex, 16);
      if (!Number.isFinite(code) || code === 0 || code > 0x10ffff) return "";
      return String.fromCodePoint(code);
    })
    .replace(/\\([^\n])/g, "$1");
}

function stripCssComments(input: string): string {
  return input.replace(/\/\*[\s\S]*?\*\//g, "");
}

function isSafeFragmentUrl(value: string): boolean {
  return SAFE_FRAGMENT_RE.test(value.trim());
}

function isSafeAnchorHref(value: string): { safe: boolean; external: boolean } {
  const trimmed = value.trim();
  if (!trimmed || /[\u0000-\u001F\u007F]/.test(trimmed)) {
    return { safe: false, external: false };
  }
  if (SAFE_FRAGMENT_RE.test(trimmed)) {
    return { safe: true, external: false };
  }
  try {
    const parsed = new URL(trimmed);
    if (parsed.protocol === "https:" || parsed.protocol === "http:") {
      return { safe: true, external: true };
    }
    return { safe: false, external: false };
  } catch {
    return { safe: false, external: false };
  }
}

function isUrlAttribute(attr: Attr): boolean {
  const nameLower = attr.name.toLowerCase();
  const localLower = (attr.localName || attr.name).toLowerCase();
  const afterColon = nameLower.includes(":")
    ? nameLower.slice(nameLower.lastIndexOf(":") + 1)
    : nameLower;
  return (
    nameLower === "xlink:href" ||
    URL_ATTR_LOCAL_NAMES.has(nameLower) ||
    URL_ATTR_LOCAL_NAMES.has(localLower) ||
    URL_ATTR_LOCAL_NAMES.has(afterColon)
  );
}

function isEventHandlerAttribute(attr: Attr): boolean {
  const nameLower = attr.name.toLowerCase();
  const localLower = (attr.localName || attr.name).toLowerCase();
  return nameLower.startsWith("on") || localLower.startsWith("on");
}

function hasUnsafeCssConstruct(rawValue: string): boolean {
  const decoded = decodeCssEscapes(stripCssComments(rawValue));
  if (/@import\b/i.test(decoded)) return true;
  if (/expression\s*\(/i.test(decoded)) return true;
  if (/(?:-webkit-)?image-set\s*\(/i.test(decoded)) return true;
  if (/\bbehavior\s*:/i.test(decoded) || /^-moz-binding$/i.test(decoded.trim())) return true;
  if (/-moz-binding\b/i.test(decoded)) return true;

  const urlRegex = /url\s*\(([^)]*)\)/gi;
  let match: RegExpExecArray | null = urlRegex.exec(decoded);
  while (match !== null) {
    const inner = match[1].trim().replace(/^['"]|['"]$/g, "").trim();
    if (!isSafeFragmentUrl(inner)) {
      return true;
    }
    match = urlRegex.exec(decoded);
  }
  // 閉じ括弧のない不完全な url( も遮断する。
  if (/url\s*\(/i.test(decoded.replace(/url\s*\([^)]*\)/gi, ""))) {
    return true;
  }
  return false;
}

function sanitizeCssDeclarations(styleText: string): Array<[string, string]> {
  const cleaned = stripCssComments(styleText);
  const entries: Array<[string, string]> = [];
  for (const decl of cleaned.split(";")) {
    const colonIndex = decl.indexOf(":");
    if (colonIndex <= 0) continue;
    const rawProp = decl.slice(0, colonIndex).trim();
    const rawVal = decl.slice(colonIndex + 1).trim();
    if (!rawProp || !rawVal) continue;

    const decodedProp = decodeCssEscapes(rawProp).trim().toLowerCase();
    if (
      decodedProp === "behavior" ||
      decodedProp === "-moz-binding" ||
      decodedProp.includes("@import")
    ) {
      continue;
    }
    if (hasUnsafeCssConstruct(rawVal)) {
      continue;
    }
    entries.push([rawProp, rawVal]);
  }
  return entries;
}

function sanitizeInlineStyleString(styleText: string): string {
  return sanitizeCssDeclarations(styleText)
    .map(([prop, val]) => `${prop}: ${val}`)
    .join("; ");
}

function parseStyleToReact(styleText: string): CSSProperties | undefined {
  const entries = sanitizeCssDeclarations(styleText);
  if (entries.length === 0) return undefined;
  const result: Record<string, string> = {};
  for (const [rawProp, rawVal] of entries) {
    const camelProp = rawProp.startsWith("--")
      ? rawProp
      : rawProp.replace(/-([a-z])/g, (_, ch: string) => ch.toUpperCase());
    result[camelProp] = rawVal;
  }
  return Object.keys(result).length > 0 ? (result as CSSProperties) : undefined;
}

function scopeSelectorList(selectorText: string, scopeId: string): string {
  const prefix = `#${scopeId}`;
  return selectorText
    .split(",")
    .map((part) => {
      const sel = part.trim();
      if (!sel) return "";
      if (
        sel === prefix ||
        sel.startsWith(`${prefix} `) ||
        sel.startsWith(`${prefix}.`) ||
        sel.startsWith(`${prefix}#`) ||
        sel.startsWith(`${prefix}[`) ||
        sel.startsWith(`${prefix}:`) ||
        sel.startsWith(`${prefix}>`) ||
        sel.startsWith(`${prefix}+`) ||
        sel.startsWith(`${prefix}~`)
      ) {
        return sel;
      }
      if (/^(?::root|html|body)$/i.test(sel)) {
        return prefix;
      }
      return `${prefix} ${sel}`;
    })
    .filter(Boolean)
    .join(", ");
}

/**
 * `<style>` 要素内の CSS をサニタイズし、`#${scopeId}` 配下へセレクタをスコープ限定する。
 * `@import` / `expression(` / `behavior` / `-moz-binding` / `url(#...)` 以外の `url(...)` を除去する。
 */
function sanitizeAndScopeSvgCss(rawCss: string, scopeId: string): string {
  // CSS コメントを除去し、バックスラッシュエスケープを復号して難読化バイパスを無効化する。
  let css = decodeCssEscapes(stripCssComments(rawCss));

  // `@import` ルールを完全に除去する。
  css = css.replace(/@import\b[^;{}]*(?:;|$)/gi, "");

  // `url(#...)` 以外の `url(...)` を除去する。
  css = css.replace(/url\s*\(([^)]*)\)/gi, (full, innerRaw: string) => {
    const inner = innerRaw.trim().replace(/^['"]|['"]$/g, "").trim();
    return isSafeFragmentUrl(inner) ? full : "none";
  });

  // `expression(...)`, `behavior`, `-moz-binding` を含む宣言を除去する。
  css = css.replace(/expression\s*\([^)]*\)/gi, "");
  css = css.replace(/\b(?:behavior|-moz-binding)\s*:[^;{}]*;?/gi, "");

  // ルールブロックを走査してセレクタを `#${scopeId}` 配下へスコープ限定する。
  let output = "";
  let i = 0;
  const len = css.length;

  const processBlock = (startIdx: number, endIdx: number): string => {
    let out = "";
    let cursor = startIdx;
    while (cursor < endIdx) {
      const openBrace = css.indexOf("{", cursor);
      if (openBrace === -1 || openBrace >= endIdx) {
        break;
      }
      const prelude = css.slice(cursor, openBrace).trim();
      let depth = 1;
      let j = openBrace + 1;
      while (j < endIdx && depth > 0) {
        if (css[j] === "{") depth += 1;
        else if (css[j] === "}") depth -= 1;
        j += 1;
      }
      const closeBrace = j - 1;
      const body = css.slice(openBrace + 1, closeBrace);
      cursor = j;

      if (!prelude) continue;

      if (prelude.startsWith("@")) {
        const lowerPrelude = prelude.toLowerCase();
        if (lowerPrelude.startsWith("@media") || lowerPrelude.startsWith("@supports")) {
          const nested = processBlock(openBrace + 1, closeBrace);
          if (nested.trim()) {
            out += `${prelude} { ${nested} }\n`;
          }
        }
        // `@keyframes`, `@font-face`, `@import` 等の危険/不要な @-rule は出力しない。
        continue;
      }

      const safeDecls = sanitizeInlineStyleString(body);
      if (!safeDecls) continue;
      const scopedSelector = scopeSelectorList(prelude, scopeId);
      if (!scopedSelector) continue;
      out += `${scopedSelector} { ${safeDecls}; }\n`;
    }
    return out;
  };

  output = processBlock(i, len);
  return output.trim();
}

function parseSvgDocument(rawSvg: string): Element | null {
  if (typeof DOMParser === "undefined") return null;
  const parser = new DOMParser();
  const xmlDoc = parser.parseFromString(rawSvg, "image/svg+xml");
  const parseError = xmlDoc.querySelector("parsererror");
  if (
    !parseError &&
    xmlDoc.documentElement &&
    xmlDoc.documentElement.tagName.toLowerCase() === "svg"
  ) {
    return xmlDoc.documentElement;
  }
  const htmlDoc = parser.parseFromString(rawSvg, "text/html");
  const svgEl = htmlDoc.querySelector("svg");
  return svgEl ?? null;
}

function sanitizeSvgElementInPlace(root: Element, scopeId?: string): void {
  const candidateScopeId = scopeId || root.getAttribute("id") || "";
  const effectiveScopeId = /^[A-Za-z0-9_-]+$/.test(candidateScopeId)
    ? candidateScopeId
    : "nx-mermaid-scoped";
  if (root.getAttribute("id") !== effectiveScopeId) {
    root.setAttribute("id", effectiveScopeId);
  }

  const toRemove: Element[] = [];
  const allElements = [root, ...Array.from(root.querySelectorAll("*"))];

  for (const el of allElements) {
    const tagLower = el.tagName.toLowerCase();
    const canonicalTag = ALLOWED_SVG_TAG_MAP[tagLower];
    if (!canonicalTag) {
      toRemove.push(el);
      continue;
    }

    if (canonicalTag === "style") {
      const sanitizedCss = sanitizeAndScopeSvgCss(el.textContent ?? "", effectiveScopeId);
      if (!sanitizedCss) {
        toRemove.push(el);
        continue;
      }
      el.textContent = sanitizedCss;
    }

    let hasExternalAnchorHref = false;

    for (const attr of Array.from(el.attributes)) {
      const nameLower = attr.name.toLowerCase();
      if (isEventHandlerAttribute(attr)) {
        el.removeAttribute(attr.name);
        continue;
      }

      if (isUrlAttribute(attr)) {
        const isStandardHref = nameLower === "href" || nameLower === "xlink:href";
        if (!isStandardHref) {
          el.removeAttribute(attr.name);
          continue;
        }
        if (canonicalTag === "use") {
          if (!isSafeFragmentUrl(attr.value)) {
            el.removeAttribute(attr.name);
          }
          continue;
        }
        if (canonicalTag === "a") {
          const check = isSafeAnchorHref(attr.value);
          if (!check.safe) {
            el.removeAttribute(attr.name);
          } else if (check.external) {
            hasExternalAnchorHref = true;
          }
          continue;
        }
        el.removeAttribute(attr.name);
        continue;
      }

      if (nameLower === "style") {
        const cleanStyle = sanitizeInlineStyleString(attr.value);
        if (cleanStyle) {
          el.setAttribute("style", cleanStyle);
        } else {
          el.removeAttribute(attr.name);
        }
        continue;
      }

      // 未知の名前空間付き属性（例: `x:foo`）を遮断する。
      if (
        nameLower.includes(":") &&
        !Object.prototype.hasOwnProperty.call(SVG_ATTR_MAP, nameLower) &&
        nameLower !== "xmlns"
      ) {
        el.removeAttribute(attr.name);
        continue;
      }

      // filter / clip-path / mask / fill / stroke / marker-* / cursor 等の外部 url()・image-set() を遮断する。
      if (hasUnsafeCssConstruct(attr.value)) {
        el.removeAttribute(attr.name);
      }
    }

    if (canonicalTag === "a" && hasExternalAnchorHref) {
      el.setAttribute("target", "_blank");
      el.setAttribute("rel", "noopener noreferrer");
    }
  }

  for (const el of toRemove) {
    el.parentNode?.removeChild(el);
  }
}

/**
 * Mermaid が生成した SVG 文字列を厳格ホワイトリスト方式でサニタイズして返す。
 * 許可タグ以外の要素（`<script>`, `<foreignObject>`, SMIL, `<image>` 等）・
 * イベント属性・危険な URI・危険な CSS をすべて構造的に除去し、`<style>` をスコープ限定する。
 */
export function sanitizeMermaidSvg(rawSvg: string, scopeId?: string): string {
  const svgRoot = parseSvgDocument(rawSvg);
  if (!svgRoot) return "";
  sanitizeSvgElementInPlace(svgRoot, scopeId);
  if (typeof XMLSerializer !== "undefined") {
    return new XMLSerializer().serializeToString(svgRoot);
  }
  return svgRoot.outerHTML;
}

function domNodeToReact(node: Node, key: string): ReactNode {
  if (node.nodeType === 3) {
    return node.textContent;
  }
  if (node.nodeType !== 1) {
    return null;
  }

  const el = node as Element;
  const canonicalTag = ALLOWED_SVG_TAG_MAP[el.tagName.toLowerCase()];
  if (!canonicalTag) {
    return null;
  }

  const props: Record<string, unknown> = { key };
  let hasExternalAnchorHref = false;

  for (const attr of Array.from(el.attributes)) {
    const nameLower = attr.name.toLowerCase();
    if (isEventHandlerAttribute(attr)) continue;

    if (isUrlAttribute(attr)) {
      const isStandardHref = nameLower === "href" || nameLower === "xlink:href";
      if (!isStandardHref) continue;
      if (canonicalTag === "use") {
        if (!isSafeFragmentUrl(attr.value)) continue;
      } else if (canonicalTag === "a") {
        const check = isSafeAnchorHref(attr.value);
        if (!check.safe) continue;
        if (check.external) hasExternalAnchorHref = true;
      } else {
        continue;
      }
    }

    if (nameLower === "style") {
      const styleObj = parseStyleToReact(attr.value);
      if (styleObj) props.style = styleObj;
      continue;
    }

    if (
      nameLower.includes(":") &&
      !Object.prototype.hasOwnProperty.call(SVG_ATTR_MAP, nameLower) &&
      nameLower !== "xmlns"
    ) {
      continue;
    }

    if (hasUnsafeCssConstruct(attr.value)) {
      continue;
    }

    const reactName = SVG_ATTR_MAP[nameLower] ?? attr.name;
    props[reactName] = attr.value;
  }

  if (canonicalTag === "a" && hasExternalAnchorHref) {
    props.target = "_blank";
    props.rel = "noopener noreferrer";
  }

  const children = Array.from(el.childNodes)
    .map((child, idx) => domNodeToReact(child, `${key}-${idx}`))
    .filter((child) => child !== null && child !== undefined);

  return createElement(canonicalTag, props, ...children);
}

let mermaidInitialized = false;
let mermaidRenderSeq = 0;

/**
 * Mermaid コードブロックを動的 `import("mermaid")` により遅延レンダリングする。
 * `securityLevel: "strict"` + ホワイトリスト SVG サニタイズ + Pure React 描画で XSS を構造遮断する。
 */
export default function MermaidBlock({ source, streaming = false }: MermaidBlockProps) {
  const { t } = useTranslation();
  const [renderedState, setRenderedState] = useState<{ svg: string; renderId: string } | null>(null);
  const [errorText, setErrorText] = useState<string | null>(null);
  const [showSource, setShowSource] = useState(false);
  const [copied, setCopied] = useState(false);

  useEffect(() => {
    if (streaming) {
      setRenderedState(null);
      setErrorText(null);
      return;
    }

    let cancelled = false;
    mermaidRenderSeq += 1;
    const renderId = `nx-mermaid-${mermaidRenderSeq}`;
    setErrorText(null);

    void (async () => {
      try {
        const mermaidModule = await import("mermaid");
        const mermaid = mermaidModule.default;
        if (!mermaidInitialized) {
          mermaid.initialize({
            startOnLoad: false,
            securityLevel: "strict",
            htmlLabels: false,
          });
          mermaidInitialized = true;
        }
        const rendered = await mermaid.render(renderId, source);
        if (cancelled) return;
        const clean = sanitizeMermaidSvg(rendered.svg, renderId);
        if (!clean) {
          setErrorText("Empty or invalid SVG output");
          setRenderedState(null);
          return;
        }
        setRenderedState({ svg: clean, renderId });
      } catch (err) {
        if (cancelled) return;
        setRenderedState(null);
        setErrorText(err instanceof Error ? err.message : String(err));
      }
    })();

    return () => {
      cancelled = true;
    };
  }, [source, streaming]);

  const svgReactElement = useMemo(() => {
    if (!renderedState) return null;
    const svgRoot = parseSvgDocument(renderedState.svg);
    if (!svgRoot) return null;
    sanitizeSvgElementInPlace(svgRoot, renderedState.renderId);
    return domNodeToReact(svgRoot, "svg-root");
  }, [renderedState]);

  const handleCopy = async () => {
    const ok = await copyToClipboard(source);
    if (ok) {
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1500);
    }
  };

  return (
    <div className="rm-block rm-mermaid-block" data-mermaid-block-root="true" data-rich-block="mermaid">
      <div className="rm-block-header">
        <span className="rm-block-lang mono">MERMAID</span>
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
          <button type="button" className="rm-action-btn" onClick={() => void handleCopy()}>
            <Icon name={copied ? "check" : "copy"} />
            <span>{t("richMessage.copyCode")}</span>
          </button>
        </div>
      </div>

      {streaming ? (
        <div className="rm-mermaid-pending">
          <p className="muted">{t("richMessage.mermaidPending")}</p>
          <pre className="rm-code-pre">
            <code>{source}</code>
          </pre>
        </div>
      ) : showSource ? (
        <pre className="rm-code-pre">
          <code>{source}</code>
        </pre>
      ) : errorText ? (
        <div className="rm-mermaid-error" role="alert">
          <p className="rm-mermaid-error-title">{t("richMessage.mermaidError")}</p>
          <p className="rm-mermaid-error-detail mono">{errorText}</p>
          <pre className="rm-code-pre">
            <code>{source}</code>
          </pre>
        </div>
      ) : svgReactElement ? (
        <div className="rm-mermaid-canvas">{svgReactElement}</div>
      ) : (
        <div className="rm-mermaid-pending">
          <p className="muted">{t("richMessage.mermaidPending")}</p>
        </div>
      )}
    </div>
  );
}
