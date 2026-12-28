import type {
  DriverDescriptor,
  ErrorCode,
  PeerWorkspaceRecord,
  PermissionMode,
  PromptAttachmentInput,
  StagedAttachment,
  SessionSendTurnParams,
  WorkspaceRecord,
  WorktreeInfo,
} from "@nexum/rpc-types";
import {
  Fragment,
  lazy,
  memo,
  startTransition,
  Suspense,
  useCallback,
  useContext,
  useEffect,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent,
} from "react";
import { useTranslation } from "react-i18next";
import {
  AttachmentBar,
  AttachmentFileTile,
  formatByteSize,
  useComposerDropAndPaste,
  useDesktopComposerFileDrop,
  type ComposerAttachmentItem,
  type HostPathAttachmentInput,
} from "../composer/AttachmentBar";
import {
  addSessionAttachment,
  clearSessionComposerAttachments,
  describeAttachmentInput,
  hasSessionAttachmentDraft,
  releaseSessionAttachments,
  removeSessionAttachment,
  replaceSessionAttachments,
  restoreSessionAttachments,
  retainSessionAttachments,
  setSessionAttachError,
  updateSessionAttachment,
  useSessionAttachmentDraft,
  type AttachmentRetainToken,
} from "../composer/attachmentDraftStore";
import {
  ComposerInputModeToggle,
  ComposerMarkdownEditor,
  type ComposerMarkdownEditorHandle,
} from "../composer/ComposerMarkdownEditor";
import { ModelPickerPopover, type ModelPickerOption, type ReasoningLevel } from "../composer/ModelPickerPopover";
import { PermissionModePicker } from "../composer/PermissionModePicker";
import { PromptAutocompletePopover, type PromptAutocompleteHandle } from "../composer/PromptAutocompletePopover";
import { PromptQueueBar } from "../composer/PromptQueueBar";
import { useActiveQueueItemId } from "../composer/promptQueueRunner";
import { setComposerInputMode, usePromptSettings, type MessageViewMode } from "../composer/promptSettingsStore";
import { useVoiceInput } from "../composer/useVoiceInput";
import { Collapsible } from "../components/Collapsible";
import type { ContextMenuItem } from "../components/ContextMenu";
import { Icon } from "../components/icons";
import { buildSelectionMenuItems, captureSelectionGlossary } from "../components/SelectionContextMenu";
import { ModelIcon } from "../components/ModelIcon";
import { isBlockingPendingAttention, sessionTone } from "../components/sessionTone";
import { formatDuration, useNow } from "../components/Sidebar";
import { useAction } from "../components/useAction";
import { DaemonRpcError, DaemonUnauthorizedError } from "../daemon-client/http";
import { formatUserErrorMessage } from "../errors/formatUserError";
import { comparable, isAbsolutePath, samePath } from "../file-viewer/fileLinkParser";
import {
  latestContextUsage,
  parsePeerScopedId,
  selectAnySession,
  selectAnyWorkspace,
  totalUsage,
  useCore,
  useCoreState,
  type AssistantTurnPart,
  type ContextUsage,
  type CoreStore,
  type QueuedPromptItem,
  type SessionNotice,
  type SessionTimeline,
  type ToolCallView,
  type TurnView,
  type UsageView,
} from "../core-store";
import {
  createInlineAnnotator,
  useGlossaryAnchor,
  useSessionGlossary,
  type GlossaryAnnotation,
} from "../glossary/AnnotatedMessageText";
import { useGlossaryStore, type GlossaryModalTab } from "../glossary/glossaryStore";
import { GlossarySelectionToolbar } from "../glossary/GlossarySelectionToolbar";
import { formatCombo, matchesKeybind, useKeybindStore } from "../keybindings/keybindStore";
import {
  computeContextUsagePercent,
  formatCompactTokenCount,
  formatDriverFallbackName,
  formatModelDisplayName,
  formatSessionModelEffort,
  normalizeReasoningLevel,
  resolveContextWindowTokens,
  resolveEffectiveSessionModelEffort,
} from "../model-meta/modelMeta";
import { RichMessageView } from "../rich-message";
import { LocalImagePreview, mediaBlob, VIDEO_PATH } from "../rich-message/LocalImagePreview";
import { classifyImageSource, copyToClipboard, markdownToPlainText } from "../rich-message/clipboardFormatters";
import { isPeerScopedId } from "../core-store/coreStore";
import { LinkActionContext, useLinkMenu, UserMessageBody, type LinkActionContextValue } from "../rich-message/RichMessageView";
import { COMPACT, measure } from "../rich-message/messageWindow";
import type { PaneActions, SessionLinkScope, SessionShellActions } from "../views/dockTypes";

const GlossaryPopover = lazy(() => import("../glossary/GlossaryPopover"));
const LocalPathBrowserModal = lazy(() => import("../components/LocalPathBrowserModal"));

/** `session.stage_attachment` が受け付ける 1 ファイルの上限（デーモン側と同じ 10 MiB）。 */
const MAX_ATTACHMENT_BYTES = 10 * 1024 * 1024;
/** 「今すぐ反映」で現行ターンの停止を待つ上限。 */
const INTERRUPT_WAIT_MS = 5000;
/** 長い会話で自動展開する末尾アイテム数の上限。 */
export const INITIAL_VISIBLE_ITEMS = 24;
const FRAME_ITEMS = 4;
/** 「以前の件数を表示」ボタン 1 回あたりに展開する過去アイテム数。 */
const OLDER_ITEMS_CHUNK = INITIAL_VISIBLE_ITEMS;
const NO_QUEUE: QueuedPromptItem[] = [];
const NO_DRIVERS: DriverDescriptor[] = [];
const NO_STEERS: PendingSteer[] = [];

/** セッション切替・再マウントをまたいで復元するタイムラインのスクロール状態。 */
interface SessionScrollSnapshot {
  stickToBottom: boolean;
  scrollTop: number;
  visibleCount: number;
  totalItems: number;
}

const scrollSnapshotsBySession = new Map<string, SessionScrollSnapshot>();
const boundScrollSnapshotStores = new Map<CoreStore, () => void>();

function bindScrollSnapshotStore(store: CoreStore): void {
  if (boundScrollSnapshotStores.has(store)) return;
  const unsubscribe = store.subscribe(() => {
    if (scrollSnapshotsBySession.size === 0) return;
    const state = store.getState();
    if (!state.hydrated || state.connectionStatus === "hydrating") return;
    for (const sessionId of scrollSnapshotsBySession.keys()) {
      if (!selectAnySession(state, sessionId)) {
        scrollSnapshotsBySession.delete(sessionId);
      }
    }
  });
  boundScrollSnapshotStores.set(store, unsubscribe);
}

function initialVisibleCountForSession(
  timeline: SessionTimeline | undefined,
  totalItems: number,
  saved: SessionScrollSnapshot | undefined,
): number {
  if (saved && !saved.stickToBottom) {
    const addedWhileHidden = Math.max(0, totalItems - saved.totalItems);
    return Math.min(totalItems, saved.visibleCount + addedWhileHidden);
  }
  return visibleBudget(timeline, totalItems, true);
}

/** テスト間でセッション別スクロールスナップショットと `CoreStore` 購読を初期化する。 */
export function resetSessionScrollSnapshotsForTests(): void {
  for (const unsubscribe of boundScrollSnapshotStores.values()) {
    unsubscribe();
  }
  boundScrollSnapshotStores.clear();
  scrollSnapshotsBySession.clear();
}

type PreviewImage = NonNullable<Parameters<typeof RichMessageView>[0]["previewImage"]>;

function isPathWithinRoot(path: string, root: string): boolean {
  const base = comparable(root);
  if (!base) return false;
  const target = comparable(path);
  return target === base || target.startsWith(`${base}/`);
}

/**
 * クリック・右クリックされたファイルパスに対し、現在セッション外かつ同一実行先の
 * 別登録済みワークスペース / Worktree に一致する場合は最長一致するスコープへ解決する。
 */
export function resolveLinkScopeForPath(
  rawPath: string,
  current: {
    workspaceId: string;
    sessionId?: string;
    workspaceRoot?: string;
    fallbackWorkspaceRoot?: string;
  },
  workspaces: Record<string, WorkspaceRecord>,
  peerWorkspaces: Record<string, PeerWorkspaceRecord>,
  worktreesByWorkspace: Record<string, WorktreeInfo[]>,
): SessionLinkScope {
  const defaultScope: SessionLinkScope = {
    workspaceId: current.workspaceId,
    ...(current.sessionId ? { sessionId: current.sessionId } : {}),
    ...(current.workspaceRoot ? { workspaceRoot: current.workspaceRoot } : {}),
  };
  if (!isAbsolutePath(rawPath)) return defaultScope;

  const currentRoots = [
    current.workspaceRoot,
    current.fallbackWorkspaceRoot,
    ...(worktreesByWorkspace[current.workspaceId]?.map((w) => w.path) ?? []),
  ].filter((root): root is string => Boolean(root));

  let bestCurrentRoot: string | null = null;
  let bestCurrentLen = -1;
  for (const root of currentRoots) {
    if (isPathWithinRoot(rawPath, root)) {
      const len = comparable(root).length;
      if (len > bestCurrentLen) {
        bestCurrentLen = len;
        bestCurrentRoot = root;
      }
    }
  }
  if (bestCurrentRoot !== null) {
    return {
      workspaceId: current.workspaceId,
      ...(current.sessionId ? { sessionId: current.sessionId } : {}),
      workspaceRoot: bestCurrentRoot,
    };
  }

  const currentPeer = parsePeerScopedId(current.workspaceId);
  let bestWorkspaceId: string | null = null;
  let bestRoot: string | null = null;
  let bestLen = -1;

  const consider = (wsId: string, candidateRoots: string[]) => {
    for (const root of candidateRoots) {
      if (!root || !isPathWithinRoot(rawPath, root)) continue;
      const len = comparable(root).length;
      if (len > bestLen) {
        bestLen = len;
        bestWorkspaceId = wsId;
        bestRoot = root;
      }
    }
  };

  if (currentPeer) {
    for (const [scopedId, pw] of Object.entries(peerWorkspaces)) {
      if (pw.peer_id !== currentPeer.peerId) continue;
      consider(scopedId, [
        pw.workspace.root_path,
        ...(worktreesByWorkspace[scopedId]?.map((w) => w.path) ?? []),
      ]);
    }
  } else {
    for (const ws of Object.values(workspaces)) {
      consider(ws.workspace_id, [
        ws.root_path,
        ...(worktreesByWorkspace[ws.workspace_id]?.map((w) => w.path) ?? []),
      ]);
    }
  }

  if (bestWorkspaceId && bestRoot) {
    if (bestWorkspaceId === current.workspaceId) {
      return {
        workspaceId: current.workspaceId,
        ...(current.sessionId ? { sessionId: current.sessionId } : {}),
        workspaceRoot: bestRoot,
      };
    }
    return {
      workspaceId: bestWorkspaceId,
      workspaceRoot: bestRoot,
    };
  }

  return defaultScope;
}

const HARNESS_DRIVER_ID = "nexum-harness";

/** 内蔵ハーネスの `provider_id::model_id` 形式のモデル上書きをプロバイダーとモデルへ分解する。 */
function parseHarnessModelOverride(
  driverId: string,
  modelOverride: string | undefined,
): { providerId?: string; modelId?: string } {
  const separator = modelOverride?.indexOf("::") ?? -1;
  if (driverId !== HARNESS_DRIVER_ID || !modelOverride || separator < 0) {
    return { providerId: undefined, modelId: modelOverride };
  }
  return { providerId: modelOverride.slice(0, separator), modelId: modelOverride.slice(separator + 2) };
}

function newId(): string {
  return `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
}

/** 途中送信し、永続化イベントがまだ届いていないユーザー発話。 */
interface PendingSteer {
  attachments: StagedAttachment[];
  id: string;
  sessionId: string;
  prompt: string;
  startedAtMs: number;
  /** 会話全体で何件目のユーザー発話になるか。永続化済みの件数が追いついたら仮表示を終える。 */
  expectedUserOrdinal: number;
}

function countUserMessages(timeline: SessionTimeline | undefined): number {
  let count = 0;
  for (const turn of Object.values(timeline?.turns ?? {})) {
    if (turn.userMessage !== undefined) count += 1;
    for (const part of turn.parts) if (part.kind === "user") count += 1;
  }
  return count;
}

function findLatestTurnId(timeline: SessionTimeline | undefined): string | undefined {
  const items = timeline?.items ?? [];
  for (let i = items.length - 1; i >= 0; i -= 1) {
    const item = items[i];
    if (item.type === "turn") return item.turnId;
  }
  return undefined;
}

function lastSegment(path: string): string {
  return path.split(/[\\/]/).filter(Boolean).pop() ?? path;
}

function readBase64(file: File): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(String(reader.result).replace(/^data:[^,]*,/, ""));
    reader.onerror = () => reject(reader.error ?? new Error("read failed"));
    reader.readAsDataURL(file);
  });
}

function toAttachmentInputs(items: ComposerAttachmentItem[]): PromptAttachmentInput[] {
  return items.flatMap((item): PromptAttachmentInput[] => {
    if (item.stagedId) return [{ source: "staged", attachment_id: item.stagedId }];
    if (item.hostPath) return [{ source: "host_path", path: item.hostPath, kind: item.kind }];
    return [];
  });
}

/** 現行ターンが終わる（`running` でなくなる）と `true`、`timeoutMs` 経過で `false` を返す。 */
function waitUntilIdle(store: CoreStore, sessionId: string, timeoutMs: number): Promise<boolean> {
  return new Promise((resolve) => {
    const finish = (idle: boolean) => {
      clearTimeout(timer);
      unsubscribe();
      resolve(idle);
    };
    const check = () => {
      if (selectAnySession(store.getState(), sessionId)?.status !== "running") finish(true);
    };
    const timer = setTimeout(() => finish(false), timeoutMs);
    const unsubscribe = store.subscribe(check);
    check();
  });
}

function CollapseChevron({ open }: { open: boolean }) {
  return (
    <span className="nx-collapsible-chevron" data-open={open} aria-hidden="true">
      <Icon name="chevronRight" />
    </span>
  );
}

/** 要約の無いツール呼び出しで、引数から内容を示すフィールド（優先順）。 */
const SUMMARY_ARGUMENTS = [
  "toolSummary",
  "description",
  "file_path",
  "path",
  "Path",
  "command",
  "CommandLine",
  "pattern",
  "query",
];

const LARGE_ARGUMENTS_JSON_THRESHOLD = 16_384;
const LARGE_ARGUMENTS_HEAD_SLICE = 4_096;
const SUMMARY_ARGUMENT_PATTERNS = SUMMARY_ARGUMENTS.map(
  (key) => new RegExp(`"${key}"\\s*:\\s*"((?:[^"\\\\]|\\\\.)*)"`),
);

function summarizeLargeArgumentsHead(argumentsJson: string): string | null {
  const head = argumentsJson.slice(0, LARGE_ARGUMENTS_HEAD_SLICE);
  if (!head.trimStart().startsWith("{")) {
    return null;
  }
  for (const pattern of SUMMARY_ARGUMENT_PATTERNS) {
    const match = pattern.exec(head);
    if (!match) continue;
    try {
      const value = JSON.parse(`"${match[1]}"`) as unknown;
      if (typeof value === "string" && /\S/.test(value)) {
        return toOneLinePreview(value, 80);
      }
    } catch {
      // 不正エスケープ等は通常の JSON.parse 経路へフォールバックする
    }
  }
  return null;
}

export function summarizeArguments(argumentsJson: string): string {
  if (argumentsJson.length > LARGE_ARGUMENTS_JSON_THRESHOLD) {
    const fastSummary = summarizeLargeArgumentsHead(argumentsJson);
    if (fastSummary !== null) {
      return fastSummary;
    }
  }
  try {
    const args = JSON.parse(argumentsJson) as Record<string, unknown> | null;
    const value = SUMMARY_ARGUMENTS.map((key) => args?.[key]).find(
      (candidate): candidate is string => typeof candidate === "string" && /\S/.test(candidate),
    );
    return value ? toOneLinePreview(value, 80) : "";
  } catch {
    return "";
  }
}

const CARD_BYTES = 32 * 1024;

function CardText({ text }: { text: string }) {
  const [expanded, setExpanded] = useState(false);
  if (expanded || text.length <= CARD_BYTES / 3) return text;
  const { read } = new TextEncoder().encodeInto(text, new Uint8Array(CARD_BYTES));
  if (read === text.length) return text;
  return (
    <>
      {text.slice(0, read)}…
      <button type="button" onClick={() => setExpanded(true)}>全文を表示</button>
    </>
  );
}

/**
 * 実行中だけ自動で開き、手動で開閉した後はその状態を優先する。
 * `live` でない区間に残った `running` は、完了通知が欠落したものとして中断表示にする。
 */
const ToolCallCard = memo(function ToolCallCard({
  call,
  live,
  waiting,
}: { call: ToolCallView; live: boolean; waiting: boolean }) {
  const { t } = useTranslation();
  const [userOpen, setUserOpen] = useState<boolean | null>(null);
  const isRunning = live && call.status === "running";
  const open = userOpen ?? isRunning;
  const fallbackSummary = useMemo(
    () => (open || call.summary ? "" : summarizeArguments(call.argumentsJson)),
    [open, call.summary, call.argumentsJson],
  );
  const summary = call.summary || fallbackSummary;
  const bodyId = useId();
  const status = call.status === "running" && !live ? "cancelled" : call.status;
  const label = {
    running: "agent.toolRunning",
    ok: "agent.toolOk",
    incomplete: waiting ? "agent.waitingForAnswer" : "agent.toolIncomplete",
    error: "agent.toolError",
    cancelled: "agent.stopReason.cancelled",
  }[status];
  return (
    <div className="tool-card" data-status={status}>
      <button
        type="button"
        className="card-toggle"
        aria-expanded={open}
        aria-controls={bodyId}
        onClick={() => setUserOpen(!open)}
      >
        <CollapseChevron open={open} />
        <span className="tool-name mono">{call.toolName}</span>
        {summary && <span className="tool-summary">{summary}</span>}
        <span className="tool-badge" data-status={status}>
          {t(label)}
        </span>
      </button>
      <Collapsible open={open} id={bodyId} lazy>
        <div className="tool-body">
          <span className="tool-label">{t("agent.toolArguments")}</span>
          <pre className="code"><CardText text={call.argumentsJson} /></pre>
          {call.output && (
            <>
              <span className="tool-label">{t("agent.toolOutput")}</span>
              <pre className="code"><CardText text={call.output} /></pre>
            </>
          )}
        </div>
      </Collapsible>
    </div>
  );
});

/** 進行中の最新思考（`live`）だけ自動で開き、手動で開閉した後はその状態を優先する。 */
const ThoughtCard = memo(function ThoughtCard({ text, live }: { text: string; live: boolean }) {
  const { t } = useTranslation();
  const [userOpen, setUserOpen] = useState<boolean | null>(null);
  const open = userOpen ?? live;
  const bodyId = useId();
  return (
    <div className="thought">
      <button
        type="button"
        className="card-toggle"
        aria-expanded={open}
        aria-controls={bodyId}
        onClick={() => setUserOpen(!open)}
      >
        <CollapseChevron open={open} />
        <span className="thought-label">{t("agent.thinking")}</span>
        {!open && (
          <span className="tool-summary" aria-hidden="true">
            {toOneLinePreview(text, 80)}
          </span>
        )}
      </button>
      <Collapsible open={open} id={bodyId} lazy>
        <div className="thought-body"><CardText text={text} /></div>
      </Collapsible>
    </div>
  );
});

/** セッション全体の一括開閉指示。`version` が変わったときだけ各メッセージの個別状態を上書きする。 */
interface CollapseCommand {
  sessionId: string;
  open: boolean;
  version: number;
  /** 一括折りたたみ時点で存在したアイテム件数。これより前の過去ターンは後から展開表示しても閉じた状態で開始する。 */
  collapsedUpTo: number;
}

const INITIAL_COLLAPSE: CollapseCommand = { sessionId: "", open: true, version: 0, collapsedUpTo: 0 };
const WHITESPACE_CHAR = /\s/;

/** Unicode コードポイント単位で先頭 `maxChars` 文字の 1 行要約を作る（サロゲートペア分割と長文全走査を避ける）。 */
function toOneLinePreview(text: string, maxChars = 140): string {
  let out = "";
  let count = 0;
  let pendingSpace = false;
  let truncated = false;
  for (const ch of text) {
    if (WHITESPACE_CHAR.test(ch)) {
      if (count > 0) pendingSpace = true;
      continue;
    }
    if (pendingSpace) {
      if (count >= maxChars) {
        truncated = true;
        break;
      }
      out += " ";
      count += 1;
      pendingSpace = false;
    }
    if (count >= maxChars) {
      truncated = true;
      break;
    }
    out += ch;
    count += 1;
  }
  return truncated ? `${out}…` : out;
}

/**
 * 個別の開閉状態。マウント後に出た一括指示だけをその値へ揃え、以後は再び個別に切り替えられる。
 * 一括折りたたみ後に後から表示された過去ターンは `initialOpen=false` で閉じ、新規ターンは `initialOpen=true` で開く。
 */
function useCollapseState(command: CollapseCommand | undefined, initialOpen = true) {
  const [open, setOpen] = useState(initialOpen);
  const appliedVersion = useRef(command?.version ?? 0);
  useEffect(() => {
    if (!command || command.version === appliedVersion.current) return;
    appliedVersion.current = command.version;
    setOpen(command.open);
  }, [command]);
  return [open, setOpen] as const;
}

type RegisterTerm = (term: string, contextExcerpt: string) => void;

function useMessageCard(
  initialOpen: boolean,
  command: CollapseCommand | undefined,
  register: RegisterTerm,
  body: string | TurnSegment[],
) {
  const { t } = useTranslation();
  const [open, setOpen] = useCollapseState(command, initialOpen);
  const [override, setMode] = useState<MessageViewMode>();
  const settings = usePromptSettings();
  const mode = override ?? (typeof body === "string" ? "preview" : settings.defaultMessageViewMode);
  const links = useContext(LinkActionContext);
  const { fileHandlers, openMenu, overlay } = useLinkMenu(links);

  function onContextMenu(event: React.MouseEvent<HTMLDivElement>) {
    if (!(event.target instanceof Node) || !event.currentTarget.contains(event.target)) return;
    if (event.defaultPrevented) return;
    if (event.target instanceof HTMLElement && event.target.isContentEditable) return;
    if (event.target instanceof Element && event.target.closest('input, textarea, [contenteditable="true"]')) return;
    const items: ContextMenuItem[] = [];
    const selection = window.getSelection();
    if (selection && !selection.isCollapsed && selection.getRangeAt(0).intersectsNode(event.currentTarget)) {
      const text = selection.toString();
      const timeline = event.currentTarget.closest<HTMLElement>(".timeline");
      if (text.trim() && timeline) {
        const candidate = captureSelectionGlossary(selection, timeline, t);
        items.push(...buildSelectionMenuItems(text, candidate, register, t), { type: "separator", id: "selection-sep" });
      }
    }
    const markdown = typeof body === "string" ? body
      : body.filter((part) => part.kind === "text").map((part) => part.text).join("\n\n");
    const disabled = !markdown.trim();
    openMenu(event, [
      ...items,
      {
        id: "mode",
        label: t(mode === "preview" ? "richMessage.showRaw" : "richMessage.showPreview"),
        onSelect: () => {
          setMode(mode === "preview" ? "raw" : "preview");
          setOpen(true);
        },
      },
      { id: "markdown", label: t("richMessage.copyMarkdown"), disabled, onSelect: () => void copyToClipboard(markdown) },
      { id: "text", label: t("richMessage.copyText"), disabled, onSelect: () => void copyToClipboard(markdownToPlainText(markdown)) },
      { type: "separator", id: "collapse-sep" },
      { id: "collapse", label: t(open ? "richMessage.collapse" : "richMessage.expand"), onSelect: () => setOpen(!open) },
    ]);
  }
  return { open, setOpen, mode, onContextMenu, fileHandlers, overlay, links };
}

function pendingAttachment(item: ComposerAttachmentItem): StagedAttachment {
  return {
    attachment_id: item.stagedId ?? item.id,
    staged_path: item.stagedPath ?? item.hostPath ?? "",
    display_name: item.displayName,
    kind: item.kind,
    mime_type: item.mimeType,
    byte_length: item.byteLength ?? 0,
  };
}

function UserMessage({
  attachments,
  previewImage,
  text,
  editDisabled,
  onEdit,
  register,
  collapseCommand,
  initialOpen = true,
}: {
  attachments?: StagedAttachment[];
  previewImage: PreviewImage;
  text: string;
  editDisabled: boolean;
  onEdit: (text: string) => void;
  register: RegisterTerm;
  collapseCommand?: CollapseCommand;
  initialOpen?: boolean;
}) {
  const { t } = useTranslation();
  const { open, setOpen, mode, onContextMenu, fileHandlers, overlay, links } =
    useMessageCard(initialOpen, collapseCommand, register, text);
  const bodyId = useId();
  const [copied, setCopied] = useState<boolean | null>(null);
  useEffect(() => {
    if (copied === null) return;
    const timer = setTimeout(() => setCopied(null), 1500);
    return () => clearTimeout(timer);
  }, [copied]);
  const hasText = text.trim().length > 0;
  const attachmentNames = attachments?.map((file) => file.display_name).filter(Boolean).join(", ") ?? "";
  const preview = open ? "" : toOneLinePreview(hasText ? text : attachmentNames);
  const previewId = `${bodyId}-preview`;
  return (
    <div className="message" data-role="user" data-collapsed={open ? undefined : "true"} onContextMenu={onContextMenu}>
      <div className="message-header">
        <button
          type="button"
          className="message-toggle"
          aria-expanded={open}
          aria-controls={bodyId}
          aria-label={t(open ? "agent.collapseMessage" : "agent.expandMessage", { role: t("agent.you") })}
          aria-describedby={preview ? previewId : undefined}
          onClick={() => setOpen((value) => !value)}
        >
          <CollapseChevron open={open} />
          <span className="message-role">{t("agent.you")}</span>
          {preview && (
            <span id={previewId} className="message-preview">
              {preview}
            </span>
          )}
        </button>
        {hasText && (
          <div className="message-actions">
            {copied !== null && (
              <span className="message-feedback" role="status">
                {t(copied ? "agent.copied" : "agent.copyFailed")}
              </span>
            )}
            <button
              type="button"
              className="icon-button ghost"
              aria-label={t("composer.copyPrompt")}
              title={t("composer.copyPrompt")}
              onClick={() => void copyToClipboard(text).then(setCopied)}
            >
              <Icon name="copy" />
            </button>
            <button
              type="button"
              className="icon-button ghost"
              aria-label={t("composer.editPrompt")}
              title={t("composer.editPrompt")}
              disabled={editDisabled}
              onClick={() => onEdit(text)}
            >
              <Icon name="edit" />
            </button>
          </div>
        )}
      </div>
      <Collapsible open={open} id={bodyId} lazy>
        {hasText && <UserMessageBody text={text} mode={mode} previewImage={previewImage} />}
        {!!attachments?.length && (
          <div className="message-attachments">
            {attachments.map((file) => {
              const path = file.staged_path;
              const source = classifyImageSource(path);
              const directory = file.kind === "directory";
              const handlers = source.kind === "local" ? fileHandlers({ path: source.path }, directory) : {};
              const media = file.kind === "image" || file.mime_type?.startsWith("video/") || VIDEO_PATH.test(path);
              if (!path || !media || directory) {
                return (
                  <AttachmentFileTile
                    key={file.attachment_id}
                    name={file.display_name}
                    remote={links?.remoteSession || isPeerScopedId(links?.workspaceId)}
                    byteLength={file.byte_length > 0 ? file.byte_length : undefined}
                    path={source.kind === "local" ? source.path : path || file.display_name}
                    directory={directory}
                    {...handlers}
                  />
                );
              }
              return (
                <LocalImagePreview
                  key={file.attachment_id}
                  src={path}
                  alt={file.display_name}
                  previewImage={previewImage}
                  onOpenInFileViewer={handlers.onOpen}
                  onContextMenu={handlers.onContextMenu}
                />
              );
            })}
          </div>
        )}
      </Collapsible>
      {overlay}
    </div>
  );
}

type WorkPart = Extract<AssistantTurnPart, { kind: "thought" | "tool" }>;

/** 表示単位。連続する思考・ツール断片は 1 つの作業区間へ束ね、本文は独立させる。 */
export type TurnSegment =
  | { kind: "text"; index: number; text: string }
  | { kind: "work"; index: number; parts: WorkPart[] };

export function groupTurnParts(parts: AssistantTurnPart[]): TurnSegment[] {
  const segments: TurnSegment[] = [];
  parts.forEach((part, index) => {
    if (part.kind === "text") {
      segments.push({ kind: "text", index, text: part.text });
      return;
    }
    const last = segments[segments.length - 1];
    if (last?.kind === "work") last.parts.push(part);
    else segments.push({ kind: "work", index, parts: [part] });
  });
  return segments;
}

function segmentBudget(segments: TurnSegment[]) {
  let chars = 0;
  let lines = 0;
  let compactBefore = 0;
  for (let i = segments.length - 1; i >= 0; i--) {
    const segment = segments[i];
    if (segment.kind !== "text") continue;
    let size = measure(segment.text, compactBefore ? COMPACT : undefined);
    if (!compactBefore && (chars + size.chars > 24_000 || lines + size.lines > 400)) {
      compactBefore = i + 1;
      size = measure(segment.text, COMPACT);
    }
    chars += size.chars;
    lines += size.lines;
  }
  return { chars, lines, compactBefore };
}

const turnSizes = new WeakMap<TurnView, ReturnType<typeof measure>>();

function turnSize(turn: TurnView) {
  const cached = turnSizes.get(turn);
  if (cached) return cached;
  const size = { chars: 0, lines: 0 };
  for (const epoch of splitTurnEpochs(turn, NO_STEERS)) {
    const user = measure(epoch.userMessage ?? "");
    const assistant = segmentBudget(groupTurnParts(epoch.parts));
    size.chars += user.chars + assistant.chars;
    size.lines += user.lines + assistant.lines;
  }
  turnSizes.set(turn, size);
  return size;
}

/** 末尾から予算に収まる件数を求める。単独で超過するターンも必ず読み進められる。 */
function visibleBudget(timeline: SessionTimeline | undefined, end: number, frame = false) {
  if (!timeline) return 0;
  const max = Math.min(end, frame ? FRAME_ITEMS : INITIAL_VISIBLE_ITEMS);
  let chars = frame ? 16_000 : 48_000;
  let lines = frame ? 300 : 900;
  for (let n = 0; n < max; n++) {
    const item = timeline.items[end - n - 1];
    if (item.type !== "turn") continue;
    const size = turnSize(timeline.turns[item.turnId]);
    chars -= size.chars;
    lines -= size.lines;
    if (chars < 0 || lines < 0) return Math.max(1, n);
  }
  return max;
}

/** ユーザー発話とそれに続くアシスタント出力の区間。 */
interface TurnEpoch {
  userMessage?: string;
  attachments?: StagedAttachment[];
  parts: AssistantTurnPart[];
  startedAtMs?: number;
}

/** 途中送信されたユーザー発話を境界に、ターンを時系列の区間へ分ける。 */
function splitTurnEpochs(turn: TurnView, pendingSteers: PendingSteer[]): TurnEpoch[] {
  const { userMessage, attachments, startedAtMs } = turn;
  if (pendingSteers.length === 0 && !turn.parts.some((part) => part.kind === "user")) {
    return [{ userMessage, attachments, startedAtMs, parts: turn.parts as AssistantTurnPart[] }];
  }
  let current: TurnEpoch = { userMessage, attachments, startedAtMs, parts: [] };
  const epochs = [current];
  for (const part of turn.parts) {
    if (part.kind === "user") {
      current = { userMessage: part.text, attachments: part.attachments, startedAtMs: part.startedAtMs, parts: [] };
      epochs.push(current);
    } else {
      current.parts.push(part);
    }
  }
  for (const steer of pendingSteers) {
    epochs.push({ userMessage: steer.prompt, attachments: steer.attachments, startedAtMs: steer.startedAtMs, parts: [] });
  }
  return epochs;
}

/** `14秒` / `2分15秒`（英語 UI は `14s` / `2m 15s`）。 */
function shortDuration(ms: number, language: string | undefined): string {
  const total = Math.max(0, Math.floor(ms / 1000));
  const minutes = Math.floor(total / 60);
  const seconds = total % 60;
  if (language?.startsWith("ja")) return minutes > 0 ? `${minutes}分${seconds}秒` : `${seconds}秒`;
  return minutes > 0 ? `${minutes}m ${seconds}s` : `${seconds}s`;
}

/** 思考・ツール・本文がまだ届いていない実行中ターンの経過表示。 */
function WorkingIndicator({ startedAtMs }: { startedAtMs: number }) {
  const { t, i18n } = useTranslation();
  const now = useNow(1000);
  return (
    <div className="work-group" data-live="true">
      <span className="work-group-toggle" style={{ cursor: "default" }}>
        <span className="work-pulse" aria-hidden="true" />
        <span className="work-group-label">
          {t("agent.workInProgress", { time: shortDuration(now - startedAtMs, i18n.resolvedLanguage) })}
        </span>
      </span>
    </div>
  );
}

const INITIAL_VISIBLE_WORK_PARTS = 40;
const OLDER_WORK_PARTS_CHUNK = 80;

/**
 * 作業経過（思考・ツール実行）の折りたたみ表示。実行中は開いて経過秒数を、完了後は閉じて作業時間を示す。
 * 手動で開閉した後はその状態を優先する。時刻が分からない場合は思考・ツールの件数で要約する。
 */
export function WorkProgressGroup({
  parts,
  toolCalls,
  live,
  isTailSegment = true,
  waitingForAttention = false,
  waitingCallIds,
  fallbackStartedAtMs,
  fallbackFinishedAtMs,
}: {
  parts: WorkPart[];
  toolCalls: Record<string, ToolCallView>;
  live: boolean;
  /** ターン末尾の区間か。後続の本文がある区間では `live` でも思考を自動展開しない。 */
  isTailSegment?: boolean;
  waitingForAttention?: boolean;
  waitingCallIds?: Set<string>;
  fallbackStartedAtMs?: number;
  fallbackFinishedAtMs?: number;
}) {
  const { t, i18n } = useTranslation();
  const [userOpen, setUserOpen] = useState<boolean | null>(null);
  const [visibleLimit, setVisibleLimit] = useState(INITIAL_VISIBLE_WORK_PARTS);
  const bodyId = useId();
  const startedAtMs = parts[0].startedAtMs ?? fallbackStartedAtMs;
  const finishTimes = parts.flatMap((part) => (part.updatedAtMs === undefined ? [] : [part.updatedAtMs]));
  const finishedAtMs = finishTimes.length > 0 ? Math.max(...finishTimes) : fallbackFinishedAtMs;
  const activelyLive = live && !waitingForAttention;
  const open = userOpen ?? activelyLive;
  const now = useNow(activelyLive && startedAtMs !== undefined ? 1000 : null);
  const calls = parts.flatMap((part) => (part.kind === "tool" && toolCalls[part.callId] ? [toolCalls[part.callId]] : []));
  const thoughts = parts.filter((part) => part.kind === "thought").length;
  const errors = calls.filter((call) => call.status === "error").length;
  const summary = [
    thoughts > 0 ? t("agent.workSummaryThoughts", { count: thoughts }) : null,
    calls.length > 0 ? t("agent.workSummaryTools", { count: calls.length }) : null,
  ]
    .filter(Boolean)
    .join(" · ");

  let label = summary;
  if (waitingForAttention) {
    label =
      calls.length > 0
        ? t("agent.waitingForAnswerDetail", { tools: calls.length })
        : t("agent.waitingForAnswer");
  } else if (activelyLive && startedAtMs !== undefined) {
    const time = shortDuration(now - startedAtMs, i18n.resolvedLanguage);
    const latest = [...calls].reverse().find((call) => call.status === "running") ?? calls[calls.length - 1];
    label = latest
      ? t("agent.workInProgressDetail", { time, tools: calls.length, latest: latest.toolName })
      : t("agent.workInProgress", { time });
  } else if (!live && startedAtMs !== undefined && finishedAtMs !== undefined) {
    const total = Math.max(0, Math.floor((finishedAtMs - startedAtMs) / 1000));
    label =
      total < 60
        ? t("agent.workedSeconds", { seconds: total })
        : t("agent.workedMinutesSeconds", { minutes: Math.floor(total / 60), seconds: total % 60 });
  }

  const hiddenPartsCount = Math.max(0, parts.length - visibleLimit);
  const visibleParts = hiddenPartsCount > 0 ? parts.slice(hiddenPartsCount) : parts;

  return (
    <div className="work-group" data-live={activelyLive} data-waiting={waitingForAttention ? "true" : undefined}>
      <button
        type="button"
        className="work-group-toggle"
        aria-expanded={open}
        aria-controls={bodyId}
        onClick={() => setUserOpen((prev) => !(prev ?? activelyLive))}
      >
        <CollapseChevron open={open} />
        {waitingForAttention ? (
          <span className="tone-dot" data-tone="attention" aria-hidden="true" />
        ) : activelyLive ? (
          <span className="work-pulse" aria-hidden="true" />
        ) : null}
        <span className="work-group-label">{label}</span>
        {errors > 0 && (
          <span className="tool-badge" data-status="error">
            {t("agent.workSummaryErrors", { count: errors })}
          </span>
        )}
      </button>
      <Collapsible open={open} id={bodyId} lazy>
        <div className="work-group-body">
          {hiddenPartsCount > 0 && (
            <button
              type="button"
              className="button"
              data-load-older-work-parts="true"
              onClick={() => setVisibleLimit((prev) => prev + OLDER_WORK_PARTS_CHUNK)}
            >
              {t("agent.loadOlderTurns", { count: hiddenPartsCount })}
            </button>
          )}
          {visibleParts.map((part, index) => {
            const absoluteIndex = hiddenPartsCount + index;
            if (part.kind === "thought") {
              return (
                <ThoughtCard
                  key={`thought:${absoluteIndex}`}
                  text={part.text}
                  live={activelyLive && isTailSegment && absoluteIndex === parts.length - 1}
                />
              );
            }
            const call = toolCalls[part.callId];
            return call ? (
              <ToolCallCard
                key={`tool:${part.callId}`}
                call={call}
                live={live}
                waiting={waitingForAttention && !!waitingCallIds?.has(call.callId)}
              />
            ) : null;
          })}
        </div>
      </Collapsible>
    </div>
  );
}

interface TurnProps {
  turn: TurnView;
  /** このターンの末尾へ仮表示する、永続化待ちの途中送信。 */
  pendingSteers?: PendingSteer[];
  /** セッションとこのターンがともに実行中か。 */
  turnLive: boolean;
  /** 実行中ターンで断片時刻が無い場合の開始時刻。 */
  runningStartedAtMs?: number;
  /** このターンが現在ユーザー回答待ち（未処理のブロッキング要対応あり）か。 */
  waitingForAttention?: boolean;
  waitingCallIds?: Set<string>;
  annotation: GlossaryAnnotation | null;
  previewImage: PreviewImage;
  editDisabled: boolean;
  onEditPrompt: (text: string) => void;
  register: RegisterTerm;
  /** 一括開閉の指示。ストリーミング中の再描画を避けるため、一括操作時だけ参照を変える。 */
  collapseCommand?: CollapseCommand;
  /** マウント時の初期開閉状態。一括折りたたみ中に後から展開された過去ターンは `false` にする。 */
  initialOpen?: boolean;
}

/**
 * アシスタント応答カード。実際に応答が始まってからマウントし、一括折りたたみ後の新規応答は開いたまま出す。
 * ターン全体の状態（実行中・使用量・終了理由・要対応）は `isLastEpoch` の区間だけが示す。
 */
function AssistantMessage({
  register,
  turn,
  epoch,
  isLastEpoch,
  turnLive,
  runningStartedAtMs,
  waitingForAttention = false,
  waitingCallIds,
  annotation,
  previewImage,
  collapseCommand,
  initialOpen = true,
}: Omit<TurnProps, "editDisabled" | "onEditPrompt" | "pendingSteers"> & { epoch: TurnEpoch; isLastEpoch: boolean }) {
  const { t } = useTranslation();
  const bodyId = useId();
  const previewId = `${bodyId}-preview`;
  const segments = groupTurnParts(epoch.parts);
  const { open, setOpen, mode, onContextMenu, overlay } = useMessageCard(initialOpen, collapseCommand, register, segments);
  const createAnnotator = useMemo(
    () => annotation ? () => createInlineAnnotator(annotation) : undefined,
    [annotation],
  );
  const { compactBefore } = segmentBudget(segments);
  const effectiveTurnRunning = turnLive && isLastEpoch;
  const stopReason = isLastEpoch ? turn.stopReason : undefined;
  const usage = isLastEpoch ? turn.usage : undefined;
  // バックグラウンドのツールは後続の本文が流れても実行が続くため、末尾以外の区間もライブになり得る。
  const liveSegments = segments.map(
    (segment, position) =>
      turnLive &&
      segment.kind === "work" &&
      ((isLastEpoch && position === segments.length - 1) ||
        segment.parts.some((part) => part.kind === "tool" && turn.toolCalls[part.callId]?.status === "running")),
  );
  const lastActiveWorkPos = liveSegments.lastIndexOf(true);
  const workingStartedAtMs = epoch.startedAtMs ?? runningStartedAtMs;
  let preview = "";
  if (!open) {
    const firstText = segments.find((segment) => segment.kind === "text" && /\S/.test(segment.text));
    if (firstText?.kind === "text") {
      preview = toOneLinePreview(firstText.text);
    } else if (
      !effectiveTurnRunning &&
      !segments.some((segment) => segment.kind === "work" && segment.parts.some((part) => part.kind === "thought")) &&
      stopReason
    ) {
      preview = t(`agent.stopReason.${stopReason}`);
    } else {
      preview = t("agent.thinking");
    }
  }
  return (
    <div className="message" data-role="assistant" data-collapsed={open ? undefined : "true"} onContextMenu={onContextMenu}>
      {overlay}
      <div className="message-header">
        <button
          type="button"
          className="message-toggle"
          aria-expanded={open}
          aria-controls={bodyId}
          aria-label={t(open ? "agent.collapseMessage" : "agent.expandMessage", {
            role: t("agent.assistant"),
          })}
          aria-describedby={preview ? previewId : undefined}
          onClick={() => setOpen((value) => !value)}
        >
          <CollapseChevron open={open} />
          <span className="message-role">
            {t("agent.assistant")}
            {effectiveTurnRunning && <span className="tone-dot" data-tone={waitingForAttention ? "attention" : "running"} />}
          </span>
          {preview && (
            <span id={previewId} className="message-preview">
              {preview}
            </span>
          )}
        </button>
      </div>
      <Collapsible open={open} id={bodyId} innerClassName="message-sections" lazy>
        {segments.length === 0 && effectiveTurnRunning && !waitingForAttention && workingStartedAtMs !== undefined && (
          <WorkingIndicator startedAtMs={workingStartedAtMs} />
        )}
        {segments.map((segment, position) => {
          const last = position === segments.length - 1;
          if (segment.kind === "text") {
            return (
              <RichMessageView
                key={segment.index}
                text={segment.text}
                mode={mode}
                showToolbar={false}
                running={effectiveTurnRunning && last}
                createAnnotator={createAnnotator}
                compact={position < compactBefore}
                previewImage={previewImage}
              />
            );
          }
          const segmentLive = liveSegments[position];
          return (
            <WorkProgressGroup
              key={segment.index}
              parts={segment.parts}
              toolCalls={turn.toolCalls}
              live={segmentLive}
              isTailSegment={isLastEpoch && last}
              waitingForAttention={waitingForAttention && isLastEpoch && (
                waitingCallIds?.size
                  ? segment.parts.some((part) => part.kind === "tool" && waitingCallIds.has(part.callId))
                  : position === lastActiveWorkPos
              )}
              waitingCallIds={waitingCallIds}
              fallbackStartedAtMs={
                (position === 0 ? epoch.startedAtMs : undefined) ?? (last || segmentLive ? runningStartedAtMs : undefined)
              }
              fallbackFinishedAtMs={isLastEpoch && last ? turn.finishedAtMs : undefined}
            />
          );
        })}
        {(usage || stopReason) && (
          <footer className="turn-meta">
            {stopReason && <span>{t(`agent.stopReason.${stopReason}`)}</span>}
            {usage && (
              <span className="mono">
                {t("agent.usage", { input: usage.inputTokens, output: usage.outputTokens })}
              </span>
            )}
          </footer>
        )}
      </Collapsible>
      {/* 要対応・リース待ちは操作が必要なため、折りたたみ中も隠さない。 */}
      {isLastEpoch &&
        turn.attention.map((item) => (
          <p key={item.attentionId} className="inline-notice" data-tone="attention">
            {t("agent.attention", { reason: item.title ?? item.reason })}
          </p>
        ))}
      {isLastEpoch &&
        turn.leases.map((lease, index) => (
          <p key={index} className="inline-notice" data-tone="lease-wait">
            {t("agent.lease", { target: lease.targetId, user: lease.osUser, scope: lease.scope })}
          </p>
        ))}
    </div>
  );
}

/** 完了済みターンは `TurnView` の参照が変わらないため、ストリーミング中も再描画・再注釈しない。 */
const Turn = memo(function Turn({
  turn,
  pendingSteers = NO_STEERS,
  turnLive,
  runningStartedAtMs,
  waitingForAttention = false,
  waitingCallIds,
  annotation,
  previewImage,
  editDisabled,
  onEditPrompt,
  register,
  collapseCommand,
  initialOpen = true,
}: TurnProps) {
  const epochs = splitTurnEpochs(turn, pendingSteers);
  // 一括折りたたみ後に途中送信で増えた区間は、新規ターンと同じく開いたまま出す。
  const [mountedEpochs] = useState(epochs.length);
  const live = turnLive;
  let lastEpoch = epochs.length - 1;
  // 応答の無い途中送信で終わったターンは、最後に出力のあった区間へ終了理由などを出す。
  while (!live && lastEpoch > 0 && epochs[lastEpoch].parts.length === 0) lastEpoch -= 1;
  return (
    <article className="turn">
      {epochs.map((epoch, index) => {
        const epochOpen = initialOpen || index >= mountedEpochs;
        return (
          <Fragment key={index}>
            {epoch.userMessage !== undefined && (
              <UserMessage
                text={epoch.userMessage}
                attachments={epoch.attachments}
                previewImage={previewImage}
                editDisabled={editDisabled}
                onEdit={onEditPrompt}
                register={register}
                collapseCommand={collapseCommand}
                initialOpen={epochOpen}
              />
            )}
            {(epoch.parts.length > 0 || (live && index === lastEpoch)) && (
              <AssistantMessage
                turn={turn}
                epoch={epoch}
                register={register}
                isLastEpoch={index === lastEpoch}
                turnLive={turnLive}
                runningStartedAtMs={runningStartedAtMs}
                waitingForAttention={waitingForAttention}
                waitingCallIds={waitingCallIds}
                annotation={annotation}
                previewImage={previewImage}
                collapseCommand={collapseCommand}
                initialOpen={epochOpen}
              />
            )}
          </Fragment>
        );
      })}
    </article>
  );
});

function Notice({ notice }: { notice: SessionNotice }) {
  const { t } = useTranslation();
  switch (notice.kind) {
    case "context_compacted":
      return <p className="inline-notice">{t("agent.compacted", { summary: notice.summary })}</p>;
    case "subagent_linked":
      return (
        <p className="inline-notice">
          {notice.role
            ? t("agent.subagentRole", { session: notice.childSessionId, role: notice.role })
            : t("agent.subagent", { session: notice.childSessionId })}
        </p>
      );
    case "session_error":
      return (
        <p className="inline-notice mono" data-tone="error" role="alert">
          {formatUserErrorMessage(Object.assign(new Error(notice.message), { code: notice.code }))}
        </p>
      );
  }
}

/** 実行中の稼働時間と、最終出力からの経過時間（ホバーで正確な時刻）。 */
function SessionTiming({ running, startedAtMs, lastOutputAtMs }: { running: boolean; startedAtMs?: number; lastOutputAtMs?: number }) {
  const { t, i18n } = useTranslation();
  const now = useNow(running ? 1000 : lastOutputAtMs === undefined ? null : 30_000);
  if (!(running && startedAtMs !== undefined) && lastOutputAtMs === undefined) return null;
  return (
    <span className="agent-timing mono">
      {running && startedAtMs !== undefined && (
        <span data-timing="running">{t("agent.workingFor", { time: formatDuration(now - startedAtMs) })}</span>
      )}
      {lastOutputAtMs !== undefined && (
        <span
          data-timing="last-output"
          title={t("agent.lastOutputExact", { time: new Date(lastOutputAtMs).toLocaleString(i18n.resolvedLanguage) })}
        >
          {t("agent.lastOutput", { time: formatDuration(now - lastOutputAtMs) })}
        </span>
      )}
    </span>
  );
}

/** 失敗回復の導線（PC グループ設定・ワークスペースのディレクトリ再指定）を含むシェル操作。 */
export interface SessionRecoveryShellActions extends SessionShellActions {
  openPeerGroupSettings?: () => void;
  openRebindWorkspace?: (workspaceId: string) => void;
}

/** プロバイダー設定への導線を出すエラーコード（外部 CLI 未ログインの `unauthorized` も含む）。 */
const PROVIDER_ERROR_CODES = new Set<ErrorCode>([
  "unauthorized",
  "driver_unavailable",
  "secret_not_configured",
  "secret_store_unavailable",
  "auth_boundary_violation",
]);

function failureCode(failure: unknown): ErrorCode | null {
  if (failure instanceof DaemonUnauthorizedError) return "unauthorized";
  return failure instanceof DaemonRpcError ? failure.rpcError.code : null;
}

/** ワークスペースのディレクトリ消失を知らせ、再指定・再確認・登録解除を促すバナー。 */
export function WorkspaceMissingBanner({
  workspace,
  onRebind,
}: {
  workspace: WorkspaceRecord;
  onRebind?: (workspaceId: string) => void;
}) {
  const { t } = useTranslation();
  const { store } = useCore();
  const action = useAction();
  const remove = () => {
    if (window.confirm(t("workspaces.deleteConfirm", { name: workspace.name }))) {
      void action.run(() => store.deleteWorkspace(workspace.workspace_id));
    }
  };
  return (
    <div className="dock-banner nx-recovery-banner" role="alert" data-workspace-missing={workspace.workspace_id}>
      <div className="nx-recovery-text">
        <strong>{t("workspaceMissing.title")}</strong>
        <span>{t("workspaceMissing.description", { path: workspace.root_path })}</span>
        {action.error && <span className="form-error">{action.error}</span>}
      </div>
      <div className="nx-recovery-actions">
        {onRebind && (
          <button type="button" className="button primary" onClick={() => onRebind(workspace.workspace_id)}>
            {t("workspaceMissing.rebindAction")}
          </button>
        )}
        <button type="button" className="button" disabled={action.pending} onClick={() => void action.run(() => store.refreshWorkspaces())}>
          {t("workspaceMissing.recheckAction")}
        </button>
        <button type="button" className="button" disabled={action.pending} onClick={remove}>
          {t("workspaceMissing.removeAction")}
        </button>
      </div>
    </div>
  );
}

/** 分割ペインの「ペインを閉じる」。2 ペイン以上の時だけ描画する。 */
export function PaneActionButtons({ actions }: { actions: PaneActions }) {
  const { t } = useTranslation();
  if (!actions.canClose) return null;
  return (
    <div className="pane-actions">
      <button
        type="button"
        className="icon-button ghost"
        aria-label={t("splitPane.closePane")}
        title={t("splitPane.closePane")}
        data-pane-close-button=""
        onClick={actions.onClosePane}
      >
        <Icon name="x" />
      </button>
    </div>
  );
}

const RING_RADIUS = 6;
const RING_LENGTH = 2 * Math.PI * RING_RADIUS;

/**
 * 最新ターンのコンテキスト占有率。上限が分かる場合はリングゲージと `%`、不明なら使用トークン数だけを出す。
 * 未報告・0 トークンでは表示しない。
 */
function ContextUsageIndicator({ usage, limit, total }: { usage: ContextUsage | null; limit: number | null; total: UsageView | null }) {
  const { t } = useTranslation();
  if (!usage || usage.usedTokens <= 0) return null;
  const used = formatCompactTokenCount(usage.usedTokens);
  const percent = computeContextUsagePercent(usage.usedTokens, limit);
  const totals = total ? t("agent.usage", { input: total.inputTokens, output: total.outputTokens }) : "";
  if (limit === null || percent === null) {
    const label = t("agent.contextUsageUnknownLimit", { used });
    return (
      <span className="context-usage mono" title={[label, totals].filter(Boolean).join("\n")}>
        {label}
      </span>
    );
  }
  const roundedPct = Math.round(percent);
  const detail = t("agent.contextUsageDetail", { used, limit: formatCompactTokenCount(limit), percent: roundedPct });
  const level = roundedPct >= 90 ? "error" : roundedPct >= 75 ? "attention" : "normal";
  return (
    <span
      className="context-usage mono"
      data-level={level}
      role="img"
      aria-label={detail}
      title={[detail, totals].filter(Boolean).join("\n")}
    >
      <svg className="context-ring" viewBox="0 0 16 16" width="16" height="16" aria-hidden="true">
        <circle className="context-ring-track" cx="8" cy="8" r={RING_RADIUS} />
        <circle
          className="context-ring-value"
          cx="8"
          cy="8"
          r={RING_RADIUS}
          strokeDasharray={`${(RING_LENGTH * percent) / 100} ${RING_LENGTH}`}
          transform="rotate(-90 8 8)"
        />
      </svg>
      <span>{roundedPct}%</span>
      <span className="context-usage-detail">
        {used} / {formatCompactTokenCount(limit)}
      </span>
    </span>
  );
}

/**
 * エージェントセッションの会話タイムラインと入力コンポーザ。`paneActions` を渡すとヘッダへ分割操作を出す。
 * `shellActions` を渡すと、本文のファイル・URL 参照と選択語の辞書登録をアプリシェルのビューア・設定モーダルへ委譲する。
 */
export const AgentSessionPanel = memo(function AgentSessionPanel({
  sessionId,
  onTitle,
  paneActions,
  shellActions,
}: {
  sessionId: string;
  onTitle: (title: string) => void;
  paneActions?: PaneActions;
  shellActions?: SessionRecoveryShellActions;
}) {
  const { t, i18n } = useTranslation();
  const { store, connection } = useCore();
  const session = useCoreState((s) => selectAnySession(s, sessionId));
  const peerRecord = useCoreState((s) => s.peerSessions[sessionId]);
  const attentions = useCoreState((s) => (s.peerSessions[sessionId] ? s.peerAttentions : s.attentionItems));
  const pendingAttentions = useMemo(() => {
    const items = Object.values(attentions).map((entry) => ("item" in entry ? entry.item : entry));
    return items.filter((item) => item.session_id === sessionId && isBlockingPendingAttention(item));
  }, [attentions, sessionId]);
  const hasPendingAttention = pendingAttentions.length > 0;
  const timeline = useCoreState((s) => s.sessionTurns[sessionId]);
  const loadError = useCoreState((s) => s.sessionLoadErrors[sessionId]);
  const hydrated = useCoreState((s) => s.hydrated);
  const drivers = useCoreState((s) =>
    peerRecord ? (s.peerDriversByPeer[peerRecord.peer_id] ?? NO_DRIVERS) : s.drivers,
  );
  const providerPresets = useCoreState((s) => s.providerPresets);
  const providerConnections = useCoreState((s) => s.providerConnections);
  const peerProviders = useCoreState((s) => (peerRecord ? s.peerProvidersByPeer[peerRecord.peer_id] : undefined));
  const providerConnectionsLoaded = useCoreState((s) => s.providerConnectionsLoaded);
  const queue = useCoreState((s) => s.queuedPrompts[sessionId] ?? NO_QUEUE);
  const queuePaused = useCoreState((s) => Boolean(s.pausedQueueSessions[sessionId]));
  const queueError = useCoreState((s) => s.queueErrors[sessionId] ?? null);
  const pendingSend = useCoreState((s) => s.pendingSends[sessionId]);
  const prompt = useCoreState((s) => s.sessionDrafts[sessionId] ?? "");
  const setPrompt = useCallback((draft: string) => store.setSessionDraft(sessionId, draft), [store, sessionId]);
  const { composerInputMode } = usePromptSettings();
  const submitCombo = useKeybindStore()["composer.submit"];
  const sendHintId = useId();
  const workspaces = useCoreState((s) => s.workspaces);
  const workspace = useCoreState((s) => (session ? selectAnyWorkspace(s, session.workspace_id) : undefined));
  const worktreesByWorkspace = useCoreState((s) => s.worktreesByWorkspace);
  // 起動中の送信が数秒続いても停止・キャンセルを押せるよう、送信と制御の実行状態を分ける。
  const sendAction = useAction();
  const controlAction = useAction();
  const runSend = (operation: () => Promise<unknown>) => {
    controlAction.clearError();
    if (store.getState().queueErrors[sessionId]) store.setQueuePaused(sessionId, queuePaused, null);
    return sendAction.run(operation);
  };
  const runControl = (operation: () => Promise<unknown>) => {
    sendAction.clearError();
    return controlAction.run(operation);
  };
  const settingAction = useAction();
  const recoveryAction = useAction();
  const worktreeAction = useAction();
  const attachmentDraft = useSessionAttachmentDraft(store, sessionId);
  const activeQueueItemId = useActiveQueueItemId(store, sessionId);
  const attachments = attachmentDraft.items;
  const attachError = attachmentDraft.attachError;
  const [browsingFolder, setBrowsingFolder] = useState(false);
  const [cursorPos, setCursorPos] = useState(0);
  const [busyItemId, setBusyItemId] = useState<string | null>(null);
  const busyRef = useRef<string | null>(null);
  const editorRef = useRef<ComposerMarkdownEditorHandle>(null);
  const autocompleteRef = useRef<PromptAutocompleteHandle>(null);
  const scrollRef = useRef<HTMLDivElement>(null);
  const savedScrollSnapshot = scrollSnapshotsBySession.get(sessionId);
  const stickToBottom = useRef(savedScrollSnapshot ? savedScrollSnapshot.stickToBottom : true);
  const pendingRestoreRef = useRef<SessionScrollSnapshot | null>(
    savedScrollSnapshot && !savedScrollSnapshot.stickToBottom ? savedScrollSnapshot : null,
  );
  const pendingScrollAdjustRef = useRef<{ prevScrollHeight: number; prevScrollTop: number } | null>(null);
  const committedScrollRef = useRef<{
    sessionId: string;
    loaded: boolean;
    visibleCount: number;
    totalItems: number;
    scrollTop: number;
  } | null>(null);
  const saveScrollSnapshot = useCallback(
    (targetSessionId: string, snapshot: SessionScrollSnapshot) => {
      const state = store.getState();
      if (state.hydrated && state.connectionStatus !== "hydrating" && !selectAnySession(state, targetSessionId)) {
        scrollSnapshotsBySession.delete(targetSessionId);
        return;
      }
      scrollSnapshotsBySession.set(targetSessionId, snapshot);
    },
    [store],
  );
  useEffect(() => {
    bindScrollSnapshotStore(store);
  }, [store]);
  const totalItems = timeline?.items.length ?? 0;
  const initialVisibleCount = initialVisibleCountForSession(timeline, totalItems, savedScrollSnapshot);
  const remoteOlderCount = timeline?.olderItemCount ?? 0;
  const knownTotalItems = totalItems + remoteOlderCount;
  const [loadingOlderSessionId, setLoadingOlderSessionId] = useState<string | null>(null);
  const loadingOlder = loadingOlderSessionId === sessionId;
  const [visibleState, setVisibleState] = useState<{
    sessionId: string;
    count: number;
    prevTotal: number;
    prevOlderCount: number;
  }>({
    sessionId,
    count: initialVisibleCount,
    prevTotal: totalItems,
    prevOlderCount: remoteOlderCount,
  });
  let effectiveVisibleCount = visibleState.sessionId === sessionId ? visibleState.count : initialVisibleCount;
  if (visibleState.sessionId !== sessionId) {
    setVisibleState({
      sessionId,
      count: initialVisibleCount,
      prevTotal: totalItems,
      prevOlderCount: remoteOlderCount,
    });
  } else if (totalItems !== visibleState.prevTotal || remoteOlderCount !== visibleState.prevOlderCount) {
    const delta = totalItems - visibleState.prevTotal;
    const olderPrepended = visibleState.prevTotal > 0 && delta > 0 && remoteOlderCount < visibleState.prevOlderCount;
    if (olderPrepended) {
      const el = scrollRef.current;
      if (el && el.scrollHeight > el.clientHeight) {
        pendingScrollAdjustRef.current ??= { prevScrollHeight: el.scrollHeight, prevScrollTop: el.scrollTop };
      }
    }
    // 過去チャンクが先頭結合された場合、または上へスクロールして過去を読んでいる最中に新規アイテムが届いた場合、
    // 先頭の表示ターンが押し出されないよう表示枠を広げる。
    const shouldExpand =
      olderPrepended || (delta > 0 && visibleState.prevTotal > 0 && !stickToBottom.current && totalItems > visibleState.count);
    const nextCount = visibleState.prevTotal === 0 ? initialVisibleCount
      : shouldExpand ? visibleState.count + delta : visibleState.count;
    effectiveVisibleCount = nextCount;
    setVisibleState({ sessionId, count: nextCount, prevTotal: totalItems, prevOlderCount: remoteOlderCount });
  }
  const localHiddenCount = Math.max(0, totalItems - effectiveVisibleCount);
  const target = visibleBudget(timeline, totalItems);
  const expanding = localHiddenCount > 0 && effectiveVisibleCount < target;
  const nextFrame = expanding ? Math.min(target, effectiveVisibleCount + visibleBudget(timeline, localHiddenCount, true)) : 0;
  useLayoutEffect(() => {
    if (!expanding) return;
    const frame = requestAnimationFrame(() => {
      startTransition(() => {
        setVisibleState((prev) => {
          if (prev.sessionId !== sessionId || prev.count !== effectiveVisibleCount) return prev;
          return { ...prev, count: nextFrame };
        });
      });
    });
    return () => cancelAnimationFrame(frame);
  }, [sessionId, expanding, effectiveVisibleCount, nextFrame]);
  const totalHiddenCount = localHiddenCount + remoteOlderCount;
  const visibleItems = useMemo(() => {
    if (!timeline) return [];
    return localHiddenCount > 0 ? timeline.items.slice(localHiddenCount) : timeline.items;
  }, [timeline, localHiddenCount]);
  // 表示中の末尾スライスだけを用語集の会話内定義抽出へ渡し、長大セッションでの全履歴走査を避ける
  // （未展開の過去ターン内の定義は「以前の件数を表示」で展開された時点で反映される）。
  const glossaryTimeline = useMemo(() => {
    if (!timeline || localHiddenCount === 0) return timeline;
    return { ...timeline, items: visibleItems };
  }, [timeline, localHiddenCount, visibleItems]);
  const loadOlderItems = useCallback(() => {
    if (localHiddenCount > 0) {
      const el = scrollRef.current;
      const nextCount = effectiveVisibleCount + visibleBudget(timeline, localHiddenCount);
      if (el) {
        const wasOverflowing = el.scrollHeight > el.clientHeight;
        pendingScrollAdjustRef.current = wasOverflowing
          ? { prevScrollHeight: el.scrollHeight, prevScrollTop: el.scrollTop }
          : null;
      }
      stickToBottom.current = false;
      if (timeline?.loaded) {
        saveScrollSnapshot(sessionId, {
          stickToBottom: false,
          scrollTop: el?.scrollTop ?? committedScrollRef.current?.scrollTop ?? 0,
          visibleCount: nextCount,
          totalItems,
        });
      }
      setVisibleState((prev) => ({
        sessionId,
        count: nextCount,
        prevTotal: prev.sessionId === sessionId ? prev.prevTotal : totalItems,
        prevOlderCount: prev.sessionId === sessionId ? prev.prevOlderCount : remoteOlderCount,
      }));
      return;
    }
    if (remoteOlderCount <= 0 || loadingOlder) return;
    stickToBottom.current = false;
    if (timeline?.loaded) {
      saveScrollSnapshot(sessionId, {
        stickToBottom: false,
        scrollTop: scrollRef.current?.scrollTop ?? committedScrollRef.current?.scrollTop ?? 0,
        visibleCount: effectiveVisibleCount,
        totalItems,
      });
    }
    setLoadingOlderSessionId(sessionId);
    void store
      .loadOlderSessionEvents(sessionId, OLDER_ITEMS_CHUNK)
      .catch(() => {})
      .finally(() => {
        setLoadingOlderSessionId((prev) => (prev === sessionId ? null : prev));
      });
  }, [localHiddenCount, remoteOlderCount, loadingOlder, sessionId, totalItems, store, timeline, effectiveVisibleCount, saveScrollSnapshot]);
  const latestTurnId = useMemo(() => findLatestTurnId(timeline), [timeline]);
  const waitingCallIds = useMemo(() => {
    const ids = new Set<string>();
    for (const item of pendingAttentions) {
      if (item.turn_id !== latestTurnId || item.kind !== "clarification_question" || !item.payload_json) continue;
      try {
        const payload = JSON.parse(item.payload_json);
        if (payload?.reply_as_turn === true && typeof payload.tool_call_id === "string") ids.add(payload.tool_call_id);
      } catch {
        // 質問と対応付けられないツールは未完了のままにする。
      }
    }
    return ids;
  }, [pendingAttentions, latestTurnId]);
  const [pendingSteers, setPendingSteers] = useState<PendingSteer[]>(NO_STEERS);
  /** 途中送信を送信順に 1 件ずつ処理するための直列化チェーン。 */
  const steerChainRef = useRef<Promise<void>>(Promise.resolve());
  const visibleSteers = useMemo(() => {
    if (pendingSteers.length === 0) return NO_STEERS;
    const persistedUserCount = countUserMessages(timeline);
    return pendingSteers.filter((s) => s.sessionId === sessionId && s.expectedUserOrdinal > persistedUserCount);
  }, [pendingSteers, timeline, sessionId]);
  useEffect(() => {
    if (visibleSteers.length < pendingSteers.length) setPendingSteers(visibleSteers);
  }, [visibleSteers, pendingSteers]);
  const sendInFlight = pendingSend !== undefined && session?.status !== "stopped";
  /** 実ターンのイベントが届くまで末尾に出す、送信中プロンプトの仮ターン。 */
  const optimisticTurn = useMemo<TurnView | null>(
    () =>
      pendingSend
        ? {
            turnId: pendingSend.tempTurnId,
            userMessage: pendingSend.prompt,
            attachments: pendingSend.attachments.map((input) => pendingAttachment(describeAttachmentInput(attachmentDraft, input))),
            parts: [],
            toolCalls: {},
            attention: [],
            leases: [],
            running: sendInFlight,
            startedAtMs: pendingSend.startedAtMs,
          }
        : null,
    [pendingSend, sendInFlight, attachmentDraft],
  );
  const glossary = useGlossaryStore();
  const glossaryAnchor = useGlossaryAnchor();
  const workspaceId = session?.workspace_id;
  const projectId = session?.project_id ?? null;
  // ピアセッションの `peer::...` ID やピア側の生 ID は自端末の用語集スコープへ渡さない。
  const isPeerSession = peerRecord !== undefined;
  const glossaryWorkspaceId = isPeerSession ? undefined : workspaceId;
  const glossaryProjectId = isPeerSession ? null : projectId;
  const glossarySessionId = isPeerSession ? null : sessionId;
  const annotation = useSessionGlossary(glossaryWorkspaceId, glossaryTimeline, {
    projectId: glossaryProjectId,
    sessionId: glossarySessionId,
  });
  const closeGlossary = glossaryAnchor.close;
  const openGlossaryModal = useCallback(
    (tab: GlossaryModalTab, term?: string) => {
      closeGlossary();
      glossary.openModal(tab, term);
    },
    [glossary, closeGlossary],
  );

  const present = session !== undefined;
  useEffect(() => {
    if (present) void store.ensureSessionEvents(sessionId);
  }, [store, sessionId, present]);

  const [collapseCommand, setCollapseCommand] = useState(INITIAL_COLLAPSE);
  const activeCollapseCommand = collapseCommand.sessionId === sessionId ? collapseCommand : INITIAL_COLLAPSE;
  const hasTurns = Boolean(timeline?.items.some((item) => item.type === "turn"));
  const allCollapsed = activeCollapseCommand.version > 0 && !activeCollapseCommand.open;

  // モデル候補はプロバイダー接続のライブ検査結果から作る。未取得なら 1 度だけ読み込む。
  // 同期済みピアセッションでは接続先のプロバイダー一覧を使うため自端末向けの自動読込を行わない。
  const needsLocalProviderConnections = !isPeerSession || peerProviders === undefined;
  useEffect(() => {
    if (needsLocalProviderConnections && !providerConnectionsLoaded && !store.getState().providerConnectionsLoading) {
      void store.loadProviderConnections().catch(() => {});
    }
  }, [store, needsLocalProviderConnections, providerConnectionsLoaded]);

  // コンテキスト上限はプロバイダプリセットから引く。未取得なら 1 度だけ読み込む。
  // ピアセッションのワークスペースは自端末に無いため、自端末のワークスペースで取得する。
  const presetWorkspaceId = useCoreState((s) =>
    peerRecord ? (s.activeWorkspaceId ?? s.workspaceOrder[0]) : workspaceId,
  );
  const needsPresets = presetWorkspaceId !== undefined && providerPresets.length === 0;
  useEffect(() => {
    if (needsPresets) void store.loadHarnesses(presetWorkspaceId).catch(() => {});
  }, [store, needsPresets, presetWorkspaceId]);

  const title = session?.title;
  useEffect(() => {
    if (title) onTitle(title);
  }, [title, onTitle]);

  const prevScrollSessionRef = useRef(sessionId);
  const previousWindow = useRef({ hidden: localHiddenCount, height: 0, top: 0, expanding });
  useLayoutEffect(() => {
    if (prevScrollSessionRef.current !== sessionId) {
      const previousCommitted = committedScrollRef.current;
      if (previousCommitted?.loaded && previousCommitted.sessionId === prevScrollSessionRef.current) {
        saveScrollSnapshot(previousCommitted.sessionId, {
          stickToBottom: stickToBottom.current,
          scrollTop: previousCommitted.scrollTop,
          visibleCount: previousCommitted.visibleCount,
          totalItems: previousCommitted.totalItems,
        });
      }
      prevScrollSessionRef.current = sessionId;
      const saved = scrollSnapshotsBySession.get(sessionId);
      stickToBottom.current = saved ? saved.stickToBottom : true;
      pendingRestoreRef.current = saved && !saved.stickToBottom ? saved : null;
      pendingScrollAdjustRef.current = null;
    }
    const el = scrollRef.current;
    if (!el || !timeline?.loaded) {
      committedScrollRef.current = { sessionId, loaded: false, visibleCount: effectiveVisibleCount, totalItems, scrollTop: 0 };
      return;
    }
    const previous = previousWindow.current;
    const pendingRestore = pendingRestoreRef.current;
    const pending = pendingScrollAdjustRef.current;
    if (pendingRestore) {
      pendingRestoreRef.current = null;
      el.scrollTop = pendingRestore.scrollTop;
    } else if (pending) {
      pendingScrollAdjustRef.current = null;
      el.scrollTop = pending.prevScrollTop + (el.scrollHeight - pending.prevScrollHeight);
    } else if (stickToBottom.current) {
      el.scrollTop = el.scrollHeight;
    } else if (previous.expanding && localHiddenCount < previous.hidden) {
      // ブラウザの自動補正と二重に加算しないよう、展開前の位置を基準にする。
      el.scrollTop = previous.top + (el.scrollHeight - previous.height);
    }
    previousWindow.current = { hidden: localHiddenCount, height: el.scrollHeight, top: el.scrollTop, expanding };
    committedScrollRef.current = {
      sessionId,
      loaded: true,
      visibleCount: effectiveVisibleCount,
      totalItems,
      scrollTop: el.scrollTop,
    };
    saveScrollSnapshot(sessionId, {
      stickToBottom: stickToBottom.current,
      scrollTop: el.scrollTop,
      visibleCount: effectiveVisibleCount,
      totalItems,
    });
  }, [sessionId, timeline, optimisticTurn, visibleSteers, effectiveVisibleCount, localHiddenCount, expanding, annotation, saveScrollSnapshot]);

  useLayoutEffect(() => {
    return () => {
      const committed = committedScrollRef.current;
      if (!committed?.loaded) return;
      saveScrollSnapshot(committed.sessionId, {
        stickToBottom: stickToBottom.current,
        scrollTop: committed.scrollTop,
        visibleCount: committed.visibleCount,
        totalItems: committed.totalItems,
      });
    };
  }, [saveScrollSnapshot]);

  const voice = useVoiceInput({
    language: i18n.resolvedLanguage,
    onFinalTranscript: (transcript) => {
      const current = store.getState().sessionDrafts[sessionId] ?? "";
      setPrompt(current && !/\s$/.test(current) ? `${current} ${transcript}` : `${current}${transcript}`);
    },
  });

  const normalizedEffort = normalizeReasoningLevel(session?.reasoning_effort);
  const reasoningEffort = normalizedEffort === "default" ? undefined : normalizedEffort;
  const sendOptions = useCallback(
    (inputs: PromptAttachmentInput[] | undefined): Pick<SessionSendTurnParams, "attachments" | "reasoning_effort"> => ({
      ...(inputs && inputs.length > 0 ? { attachments: inputs } : {}),
      ...(reasoningEffort ? { reasoning_effort: reasoningEffort } : {}),
    }),
    [reasoningEffort],
  );

  const trySend = useCallback(
    async (text: string, inputs: PromptAttachmentInput[] | undefined) => {
      try {
        await store.sendTurn(sessionId, text, sendOptions(inputs));
        return true;
      } catch (err) {
        if (failureCode(err) === "conflict") return false;
        throw err;
      }
    },
    [store, sessionId, sendOptions],
  );

  const buildQueuedItem = useCallback(
    (id: string, text: string, inputs: PromptAttachmentInput[], createdAtMs: number): QueuedPromptItem => ({
      id,
      prompt: text,
      ...(inputs.length > 0 ? { attachments: inputs } : {}),
      ...(reasoningEffort ? { reasoningEffort } : {}),
      createdAtMs,
    }),
    [reasoningEffort],
  );

  const setAttachError = (message: string | null) => setSessionAttachError(sessionId, message);

  const addAttachment = (item: ComposerAttachmentItem) => addSessionAttachment(sessionId, item);

  const addFiles = (files: File[]) => {
    const targetSessionId = sessionId;
    for (const file of files) {
      const id = newId();
      const image = file.type.startsWith("image/");
      addSessionAttachment(targetSessionId, {
        id,
        kind: image ? "image" : file.type.startsWith("text/") ? "text_file" : "binary_file",
        displayName: file.name,
        byteLength: file.size,
        mimeType: file.type || undefined,
        previewUrl: image || file.type.startsWith("video/") || VIDEO_PATH.test(file.name) ? URL.createObjectURL(file) : undefined,
        staging: true,
      });
      void readBase64(file)
        .then((data) =>
          connection.callRpc("session.stage_attachment", {
            session_id: targetSessionId,
            file_name: file.name,
            ...(file.type ? { mime_type: file.type } : {}),
            data_base64: data,
          }),
        )
        .then(
          (staged) =>
            updateSessionAttachment(targetSessionId, id, {
              staging: false,
              stagedId: staged.attachment_id,
              stagedPath: staged.staged_path,
              mimeType: staged.mime_type,
              kind: staged.kind,
            }),
          (err: unknown) => {
            const message = formatUserErrorMessage(err);
            updateSessionAttachment(
              targetSessionId,
              id,
              { staging: false, error: message },
              { attachError: t("agent.attachmentFailed", { name: file.name, message }) },
            );
          },
        );
    }
  };

  const addDirectory = (path: string) =>
    addAttachment({ id: newId(), kind: "directory", displayName: lastSegment(path), hostPath: path });

  const removeAttachment = (id: string) =>
    removeSessionAttachment(sessionId, id, store.getState().queuedPrompts[sessionId]);

  /** 送信済み・キュー内の添付を表示用の項目へ戻す。この画面で追加していない添付はパス末尾を名前にする。 */
  const describeInput = (input: PromptAttachmentInput): ComposerAttachmentItem =>
    describeAttachmentInput(attachmentDraft, input);

  const reportTooLarge = (rejected: File[], max: number) =>
    setAttachError(t("agent.attachmentTooLarge", { max: formatByteSize(max), names: rejected.map((f) => f.name).join(", ") }));

  /** 送信・キュー投入後に入力欄を空へ戻す。プレビュー URL はキューや送信中の参照が残る間だけ保持する。 */
  const clearComposer = (targetSessionId = sessionId) => {
    store.setSessionDraft(targetSessionId, "");
    clearSessionComposerAttachments(targetSessionId, store.getState().queuedPrompts[targetSessionId]);
  };

  // 引継ぎ時に実行ドライバーが無く、閲覧専用アーカイブとして取り込まれたセッション。
  const readOnly = session?.driver_id.startsWith("import:") === true;
  const composerDisabled = !session || readOnly || session.status === "stopped";
  const { dragActive, dropHandlers, onPaste } = useComposerDropAndPaste({
    onAddFiles: addFiles,
    disabled: composerDisabled,
    maxFileBytes: MAX_ATTACHMENT_BYTES,
    onFileSizeExceeded: reportTooLarge,
    onDropError: setAttachError,
  });
  // デスクトップのネイティブ D&D でゼロコピー参照を許すのは、登録済みワークスペース・管理 worktree と
  // ローカルセッション自身の作業ディレクトリの配下だけ。SSH リース先・ピア PC のパスは含めない。
  const peerSession = peerRecord !== undefined;
  const remoteSession = peerSession || session?.target.kind === "ssh_lease";
  const localWorkingDir = session?.target.kind === "local" ? session.target.working_dir : undefined;
  const localWorktreePath = session?.target.kind === "local" ? session.worktree_path : undefined;
  const allowedRoots = useMemo(
    () =>
      peerSession
        ? []
        : [
            ...new Set(
              [
                ...Object.values(workspaces).map((workspace) => workspace.root_path),
                ...Object.values(worktreesByWorkspace).flatMap((worktrees) => worktrees.map((worktree) => worktree.path)),
                localWorkingDir,
                localWorktreePath,
              ].filter((root): root is string => Boolean(root)),
            ),
          ],
    [peerSession, workspaces, worktreesByWorkspace, localWorkingDir, localWorktreePath],
  );
  const previewImage = useCallback<PreviewImage>(
    (path) => connection.callRpc("fs.preview_image", { workspace_id: workspaceId ?? "", session_id: sessionId, path }),
    [connection, workspaceId, sessionId],
  );
  const { desktopDragActive } = useDesktopComposerFileDrop({
    sessionId,
    allowedRoots,
    onAddHostPaths: (inputs: HostPathAttachmentInput[]) => {
      for (const input of inputs) {
        const id = newId();
        addAttachment({ id, kind: input.kind, displayName: lastSegment(input.path), hostPath: input.path, byteLength: input.byteLength });
        if (input.kind === "image" || (input.kind !== "directory" && VIDEO_PATH.test(input.path))) {
          void previewImage(input.path)
            .then(({ mime_type, data_base64 }) => {
              if (!mime_type.startsWith("image/") && !mime_type.startsWith("video/")) return;
              const previewUrl = URL.createObjectURL(mediaBlob(data_base64, mime_type));
              updateSessionAttachment(sessionId, id, { previewUrl, mimeType: mime_type });
            })
            .catch(() => undefined); // プレビューを取得できなくても添付は維持する。
        }
      }
    },
    onAddFiles: addFiles,
    onError: (msg) => setAttachError(formatUserErrorMessage(msg)),
    disabled: composerDisabled,
    maxFileBytes: MAX_ATTACHMENT_BYTES,
    onFileSizeExceeded: reportTooLarge,
  });

  const editPrompt = useCallback(
    (text: string) => {
      setPrompt(text);
      editorRef.current?.setSelection(text.length);
    },
    [setPrompt],
  );
  const searchFiles = useCallback(
    async (query: string) =>
      workspaceId ? (await connection.callRpc("workspace.search_files", { workspace_id: workspaceId, query, limit: 20 })).files : [],
    [connection, workspaceId],
  );
  const listSkills = useCallback(
    async (query: string) =>
      workspaceId ? (await connection.callRpc("workspace.list_skills", { workspace_id: workspaceId, query })).skills : [],
    [connection, workspaceId],
  );

  // 自端末では全ドライバーの有効かつ利用可能なプロバイダーのモデルを出し、別ドライバーの候補を選ぶと
  // 待機中セッションのドライバーごと切り替える。同期済みピアセッションでは接続先 PC から同期された
  // プロバイダー接続（enabled && usable）のみを用い、未同期・旧版ピア時は従来のドライバー＋プリセットへフォールバックする。
  const modelOptions = useMemo<ModelPickerOption[]>(() => {
    const driverId = session?.driver_id;
    const peerDrivers = new Set(drivers.filter((d) => d.availability.available).map((d) => d.driver_id));
    if (driverId) peerDrivers.add(driverId);
    const hasSyncedPeerProviders = isPeerSession && peerProviders !== undefined;
    const sourceProviders = hasSyncedPeerProviders ? peerProviders : providerConnections;
    const options: ModelPickerOption[] = [];
    const seen = new Set<string>();
    const push = (option: ModelPickerOption) => {
      const key = `${option.driverId ?? ""}::${option.providerId}::${option.id}`;
      if (seen.has(key)) return;
      seen.add(key);
      options.push(option);
    };
    for (const provider of sourceProviders) {
      if (hasSyncedPeerProviders) {
        if (!(provider.enabled && provider.usable)) continue;
        if (drivers.length > 0 && !peerDrivers.has(provider.driver_id)) continue;
      } else if (isPeerSession ? !peerDrivers.has(provider.driver_id) : !(provider.enabled && provider.usable)) {
        continue;
      }
      for (const model of provider.available_models) {
        const rawName = model.display_name.trim();
        push({
          id: model.model_id,
          displayName:
            rawName && rawName !== model.model_id
              ? rawName
              : formatModelDisplayName(model.model_id, provider.driver_id),
          providerId: provider.provider_id,
          providerName: provider.display_name,
          driverId: provider.driver_id,
          supportsReasoning: model.supports_reasoning,
        });
      }
    }
    if (
      isPeerSession &&
      !hasSyncedPeerProviders &&
      peerDrivers.has("nexum-harness") &&
      !options.some((o) => o.driverId === "nexum-harness")
    ) {
      for (const preset of providerPresets) {
        for (const model of preset.models) {
          push({
            id: model.model_id,
            displayName: model.display_name,
            providerId: preset.provider_id,
            providerName: preset.display_name,
            driverId: "nexum-harness",
            supportsReasoning: model.supports_reasoning,
          });
        }
      }
    }
    return options;
  }, [providerConnections, peerProviders, providerPresets, isPeerSession, drivers, session?.driver_id]);

  const workspaceRoot = session?.worktree_path ?? session?.target.working_dir;
  const fallbackWorkspaceRoot = workspace?.root_path;
  const linkActions = useMemo<LinkActionContextValue | null>(() => {
    if (!shellActions || !workspaceId) return remoteSession ? { remoteSession } : null;
    const resolveFileScope = (path: string): SessionLinkScope => {
      const s = store.getState();
      return resolveLinkScopeForPath(
        path,
        { workspaceId, sessionId, workspaceRoot, fallbackWorkspaceRoot },
        s.workspaces,
        s.peerWorkspaces,
        s.worktreesByWorkspace,
      );
    };
    return {
      rpc: connection.callRpc,
      workspaceId,
      sessionId,
      workspaceRoot,
      remoteSession,
      resolveFileScope,
      onOpenFile: (target) => shellActions.openFile(target, resolveFileScope(target.path)),
      onOpenUrl: shellActions.openUrl,
      onOpenHtmlInBrowser: (target) => shellActions.openLocalHtml(target, resolveFileScope(target.path)),
    };
  }, [shellActions, connection, store, workspaceId, sessionId, workspaceRoot, fallbackWorkspaceRoot, remoteSession]);
  const attachmentMenu = useLinkMenu(linkActions);
  const registerGlossaryTerm = useCallback(
    (term: string, contextExcerpt: string) =>
      shellActions?.registerGlossaryTerm({
        term,
        contextExcerpt,
        ...(glossaryWorkspaceId ? { workspaceId: glossaryWorkspaceId } : {}),
        ...(glossaryProjectId ? { projectId: glossaryProjectId } : {}),
        ...(glossarySessionId ? { sessionId: glossarySessionId } : {}),
      }),
    [shellActions, glossaryWorkspaceId, glossaryProjectId, glossarySessionId],
  );
  // 元の失敗が変わった・解消した・別セッションへ切り替わった時点で回復操作のエラーを消す。
  const latestFailure = sendAction.failure ?? controlAction.failure ?? settingAction.failure;
  useEffect(() => {
    recoveryAction.clearError();
  }, [latestFailure, sessionId]); // eslint-disable-line react-hooks/exhaustive-deps

  const usage = useMemo(() => (timeline ? totalUsage(timeline) : null), [timeline]);

  if (!session) {
    const placeholder = <div className="panel-placeholder">{hydrated ? t("agent.notFound") : t("agent.loading")}</div>;
    if (!paneActions) return placeholder;
    return (
      <div className="nx-pane-frame">
        <header className="nx-pane-header">
          <span className="nx-pane-title">{sessionId}</span>
          <PaneActionButtons actions={paneActions} />
        </header>
        {placeholder}
      </div>
    );
  }

  const tone = sessionTone(session, timeline, hasPendingAttention);
  const running = session.status === "running";
  const effectivelyRunning = running || sendInFlight;
  const waitingForAttention = tone === "attention" && hasPendingAttention;
  const activelyWorking = running && tone === "running";
  const contextUsage = timeline ? latestContextUsage(timeline) : null;
  const harnessModel = parseHarnessModelOverride(session.driver_id, session.model_override);
  const activeDriver = drivers.find((driver) => driver.driver_id === session.driver_id);
  const driverName = activeDriver?.display_name ?? formatDriverFallbackName(session.driver_id);
  const supportsMidTurnSteer = activeDriver?.capabilities.supports_mid_turn_steer === true;
  const trimmedModelOverride = session.model_override?.trim();
  // ピアのセッションは接続先 PC から同期されたプロバイダー設定で既定値・コンテキスト上限を解決する（未同期・旧版ピアは空配列）。
  const effective = resolveEffectiveSessionModelEffort({
    driverId: session.driver_id,
    modelOverride: session.model_override,
    reasoningEffort: session.reasoning_effort,
    providerConnections: isPeerSession ? (peerProviders ?? []) : providerConnections,
    driverDefaultFallbackLabel: t("agent.driverDefaultModel", { driver: driverName }),
  });
  const presetWindow = providerPresets
    .filter((preset) => !harnessModel.providerId || preset.provider_id === harnessModel.providerId)
    .flatMap((preset) => preset.models)
    .find((model) => model.model_id === harnessModel.modelId)?.context_window_tokens;
  const contextLimit = trimmedModelOverride
    ? resolveContextWindowTokens(session.model_override, session.driver_id, effective.contextWindowTokens ?? presetWindow)
    : resolveContextWindowTokens(effective.effectiveModelId, session.driver_id, effective.contextWindowTokens);
  const contextIndicator = <ContextUsageIndicator usage={contextUsage} limit={contextLimit} total={usage} />;
  const modelEffort =
    session.model_override || session.reasoning_effort
      ? formatSessionModelEffort(session.model_override, session.reasoning_effort)
      : "";
  const staging = attachments.some((item) => item.staging);
  const sendableAttachments = attachments.filter((item) => !item.error);
  const sendableInputs = toAttachmentInputs(sendableAttachments);
  const canSubmitContent = Boolean(prompt.trim()) || sendableInputs.length > 0;
  const selectedModelOption = modelOptions.find(
    (option) =>
      option.id === harnessModel.modelId &&
      option.driverId === session.driver_id &&
      (!harnessModel.providerId || option.providerId === harnessModel.providerId),
  );
  const currentModelLabel = selectedModelOption?.displayName ?? effective.modelDisplayName;
  const modelTitle =
    effective.isDefaultModel && effective.effectiveModelId
      ? t("agent.resolvedDefault", { value: currentModelLabel })
      : currentModelLabel;
  const effortTitle =
    effective.isDefaultEffort && effective.defaultEffortLabel
      ? t("agent.resolvedDefault", { value: effective.effortLabel })
      : effective.effortLabel;
  const headerModelId = harnessModel.modelId ?? effective.effectiveModelId ?? undefined;
  const headerProviderId =
    harnessModel.providerId ??
    (!trimmedModelOverride && session.driver_id === HARNESS_DRIVER_ID ? effective.providerId ?? undefined : undefined);

  const shouldQueue = effectivelyRunning || (latestTurnId !== undefined && timeline?.turns[latestTurnId].running);
  const sendBlocked = sendAction.pending && !shouldQueue;
  const enqueuePromptFor = (
    targetSessionId: string,
    id: string,
    text: string,
    inputs: PromptAttachmentInput[],
    createdAtMs: number,
    autoDrainIfIdle = true,
  ) => store.enqueuePrompt(targetSessionId, buildQueuedItem(id, text, inputs, createdAtMs), autoDrainIfIdle);
  const sendOrQueue = (text: string, inputs: PromptAttachmentInput[], enqueue: (autoDrainIfIdle?: boolean) => void) =>
    runSend(async () => {
      if (!(await trySend(text, inputs))) enqueue(false);
    });
  /** 途中送信を 1 件処理する。受理されなければ待機キュー・通常送信・入力欄のいずれかへ移し、入力を失わない。 */
  const steer = async (
    { id, sessionId: targetSessionId, prompt: text, startedAtMs }: PendingSteer,
    inputs: PromptAttachmentInput[],
    savedAttachments: ComposerAttachmentItem[],
    retainToken: AttachmentRetainToken | null,
  ) => {
    const enqueue = (autoDrainIfIdle = true) =>
      enqueuePromptFor(targetSessionId, id, text, inputs, startedAtMs, autoDrainIfIdle);
    const discardPending = () =>
      setPendingSteers((prev) => {
        const index = prev.findIndex((entry) => entry.id === id);
        if (index < 0) return prev;
        const following = prev
          .slice(index + 1)
          .map((entry) => ({ ...entry, expectedUserOrdinal: entry.expectedUserOrdinal - 1 }));
        return [...prev.slice(0, index), ...following];
      });
    try {
      // 先行の途中送信が待機キューへ退避された場合は、追い越さないよう後ろへ並べる。
      if (store.getState().queuedPrompts[targetSessionId]) {
        discardPending();
        enqueue(false);
        return;
      }
      try {
        await store.steerTurn(targetSessionId, text, sendOptions(inputs));
        return;
      } catch (err) {
        discardPending();
        const state = store.getState();
        const status = selectAnySession(state, targetSessionId)?.status;
        if (failureCode(err) === "conflict" && status !== undefined && status !== "stopped") {
          const current = state.sessionTurns[targetSessionId];
          const turnFinished = current?.turns[findLatestTurnId(current) ?? ""]?.stopReason !== undefined;
          if (status === "running" && !turnFinished) {
            // 次のツール完了・ターン境界で promptQueueRunner が実行中ステアリングドレインを再試行する。
            enqueue(false);
            return;
          }
          if (await sendOrQueue(text, inputs, enqueue)) return;
        } else {
          await runSend(() => Promise.reject(err));
        }
      }
      if (store.getState().sessionDrafts[targetSessionId] || hasSessionAttachmentDraft(targetSessionId)) {
        enqueue();
        if (selectAnySession(store.getState(), targetSessionId)?.status !== "running") {
          store.setQueuePaused(targetSessionId, true);
        }
        return;
      }
      store.setSessionDraft(targetSessionId, text);
      restoreSessionAttachments(targetSessionId, retainToken, savedAttachments);
    } finally {
      releaseSessionAttachments(targetSessionId, retainToken, store.getState().queuedPrompts[targetSessionId]);
    }
  };

  const submit = async () => {
    const text = prompt.trim();
    if (!canSubmitContent || sendBlocked || composerDisabled || staging) return;
    const targetSessionId = sessionId;
    const savedAttachments = attachments;
    const inputs = sendableInputs;
    voice.stop();
    // 途中送信に対応するドライバーの実行中ターンへは即時に送る。先に待機中のプロンプトがあれば追い越さない。
    if (running && !sendInFlight && supportsMidTurnSteer && queue.length === 0) {
      const item: PendingSteer = {
        attachments: sendableAttachments.map(pendingAttachment),
        id: newId(),
        sessionId: targetSessionId,
        prompt: text,
        startedAtMs: Date.now(),
        expectedUserOrdinal: countUserMessages(timeline) + visibleSteers.length + 1,
      };
      const retainToken = retainSessionAttachments(targetSessionId, savedAttachments);
      stickToBottom.current = true;
      if (timeline?.loaded) {
        const nextScrollTop = scrollRef.current?.scrollHeight ?? committedScrollRef.current?.scrollTop ?? 0;
        if (committedScrollRef.current?.sessionId === targetSessionId) committedScrollRef.current.scrollTop = nextScrollTop;
        saveScrollSnapshot(targetSessionId, {
          stickToBottom: true,
          scrollTop: nextScrollTop,
          visibleCount: effectiveVisibleCount,
          totalItems,
        });
      }
      sendAction.clearError();
      controlAction.clearError();
      setPendingSteers([...visibleSteers, item]);
      clearComposer(targetSessionId);
      steerChainRef.current = steerChainRef.current.then(() => steer(item, inputs, savedAttachments, retainToken));
      return;
    }
    // 推論中・起動中は待機キューへ積み、入力欄を空けて続けて書けるようにする。
    const enqueue = (autoDrainIfIdle = true) =>
      enqueuePromptFor(targetSessionId, newId(), text, inputs, Date.now(), autoDrainIfIdle);
    if (shouldQueue) {
      enqueue();
      clearComposer(targetSessionId);
      return;
    }
    stickToBottom.current = true;
    if (timeline?.loaded) {
      const nextScrollTop = scrollRef.current?.scrollHeight ?? committedScrollRef.current?.scrollTop ?? 0;
      if (committedScrollRef.current?.sessionId === targetSessionId) committedScrollRef.current.scrollTop = nextScrollTop;
      saveScrollSnapshot(targetSessionId, {
        stickToBottom: true,
        scrollTop: nextScrollTop,
        visibleCount: effectiveVisibleCount,
        totalItems,
      });
    }
    const retainToken = retainSessionAttachments(targetSessionId, savedAttachments);
    clearComposer(targetSessionId);
    try {
      if (await sendOrQueue(text, inputs, enqueue)) return;
      // 起動中に積まれた後続が、失敗した送信を飛ばして自動送信されないよう止める。
      if (store.getState().queuedPrompts[targetSessionId]) store.setQueuePaused(targetSessionId, true);
      if (store.getState().sessionDrafts[targetSessionId] || hasSessionAttachmentDraft(targetSessionId)) return;
      store.setSessionDraft(targetSessionId, text);
      restoreSessionAttachments(targetSessionId, retainToken, savedAttachments);
    } finally {
      releaseSessionAttachments(targetSessionId, retainToken, store.getState().queuedPrompts[targetSessionId]);
    }
  };

  const onKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    if (autocompleteRef.current?.handleKeyDown(event)) return;
    // IME 変換中の Enter は `comboFromEvent` が null を返すため送信しない。
    if (!matchesKeybind(event.nativeEvent, "composer.submit")) return;
    event.preventDefault();
    void submit();
  };

  const interruptNow = async (itemId: string) => {
    const item = queue.find((entry) => entry.id === itemId);
    if (!item || busyRef.current !== null) return;
    const targetSessionId = sessionId;
    busyRef.current = item.id;
    setBusyItemId(item.id);
    try {
      await runSend(async () => {
        const runner = await store.getQueueRunner();
        const sent = await runner.sendItemExclusive(targetSessionId, item.id, async () => {
          if (selectAnySession(store.getState(), targetSessionId)?.status !== "running") return true;
          if (!(await runControl(() => store.cancelTurn(targetSessionId)))) return false;
          if (!(await waitUntilIdle(store, targetSessionId, INTERRUPT_WAIT_MS))) throw new Error(t("agent.interruptTimeout"));
          // 待機中にユーザーが停止したセッションを送信で再起動しない。
          const current = selectAnySession(store.getState(), targetSessionId);
          return current !== undefined && current.status !== "stopped";
        });
        if (sent) {
          if (prevScrollSessionRef.current === targetSessionId) {
            stickToBottom.current = true;
          }
          const existing = scrollSnapshotsBySession.get(targetSessionId);
          if (existing) {
            saveScrollSnapshot(targetSessionId, { ...existing, stickToBottom: true });
          }
        }
      });
    } finally {
      busyRef.current = null;
      setBusyItemId(null);
    }
  };

  const editQueued = (itemId: string) => {
    const item = queue.find((entry) => entry.id === itemId);
    if (!item) return;
    const restored = item.attachments?.map(describeInput) ?? [];
    // 先にドラフトへ戻してからキューから外すことで、参照が一瞬も途切れずプレビュー URL が維持される。
    replaceSessionAttachments(sessionId, restored, store.getState().queuedPrompts[sessionId]);
    store.removeQueuedPrompt(sessionId, itemId);
    editPrompt(item.prompt);
  };

  const queueItems = queue.map((item) => ({ ...item, attachments: item.attachments?.map(describeInput) }));

  const selectModel = (modelId: string, option?: ModelPickerOption) => {
    const nextDriverId = option?.driverId && option.driverId !== session.driver_id ? option.driverId : undefined;
    // 内蔵ハーネスは同じモデル ID を複数プロバイダーが提供し得るため、プロバイダーを接頭辞で保持する。
    const effectiveDriverId = option?.driverId ?? session.driver_id;
    const modelOverride =
      effectiveDriverId === HARNESS_DRIVER_ID && option?.providerId && modelId && !modelId.includes("::")
        ? `${option.providerId}::${modelId}`
        : modelId;
    void settingAction.run(() =>
      store.updateSession({
        session_id: sessionId,
        ...(nextDriverId ? { driver_id: nextDriverId } : {}),
        update_project: false,
        update_model: true,
        ...(modelOverride ? { model_override: modelOverride } : {}),
        update_reasoning_effort: false,
      }),
    );
  };
  const selectReasoning = (level: ReasoningLevel) =>
    void settingAction.run(() =>
      store.updateSession({
        session_id: sessionId,
        update_project: false,
        update_model: false,
        update_reasoning_effort: true,
        ...(level === "default" ? {} : { reasoning_effort: level }),
      }),
    );

  const selectPermissionMode = (mode: PermissionMode) =>
    void settingAction.run(() =>
      store.updateSession({
        session_id: sessionId,
        update_project: false,
        update_model: false,
        update_reasoning_effort: false,
        update_permission_mode: true,
        permission_mode: mode,
      }),
    );

  const actionFailure = latestFailure;
  const error =
    attachError ??
    (actionFailure === null ? null : formatUserErrorMessage(actionFailure)) ??
    queueError ??
    (voice.error ? formatUserErrorMessage(voice.error) : null);
  const code = attachError === null ? failureCode(actionFailure) : null;
  const localWorkspace = !isPeerSession && workspace && !workspace.is_scratch ? workspace : undefined;
  const clearFailures = () => {
    sendAction.clearError();
    controlAction.clearError();
    settingAction.clearError();
    if (store.getState().queueErrors[sessionId]) store.setQueuePaused(sessionId, queuePaused, null);
  };
  const recoveryButtons =
    code === null
      ? []
      : [
          PROVIDER_ERROR_CODES.has(code) &&
            !isPeerSession &&
            shellActions?.openProviderSettings && {
              label: "recovery.openProviderSettings",
              onClick: shellActions.openProviderSettings,
            },
          code === "peer_unavailable" && {
            label: "recovery.reconnectPeer",
            onClick: () =>
              void recoveryAction.run(() => store.reconnectPeerGroup()).then((ok) => ok && clearFailures()),
          },
          code === "peer_unavailable" &&
            shellActions?.openPeerGroupSettings && {
              label: "recovery.openPeerGroupSettings",
              onClick: shellActions.openPeerGroupSettings,
            },
          (code === "not_found" || code === "path_denied") &&
            localWorkspace &&
            shellActions?.openRebindWorkspace && {
              label: "recovery.rebindWorkspace",
              onClick: () => shellActions.openRebindWorkspace?.(localWorkspace.workspace_id),
            },
          code === "unauthorized" && {
            label: "recovery.reconnectDaemon",
            onClick: () => {
              clearFailures();
              connection.reconnect();
            },
          },
        ].filter((item) => item !== false && item !== undefined);
  // ワークツリー一覧を取得済みで、紐づけ先が一覧に無い場合だけ消失と判断する。
  const worktrees = workspace ? worktreesByWorkspace[workspace.workspace_id] : undefined;
  const worktreeMissing =
    session.target.kind === "local" &&
    Boolean(session.worktree_path) &&
    localWorkspace?.is_git_repo === true &&
    localWorkspace.root_missing !== true &&
    Array.isArray(worktrees) &&
    worktrees.length > 0 &&
    !worktrees.some((worktree) => samePath(worktree.path, session.worktree_path ?? ""));
  const voiceLabel = !voice.supported ? t("composer.voiceUnsupported") : t(voice.listening ? "composer.voiceStop" : "composer.voiceStart");

  return (
    <div className="agent-panel" data-session-id={sessionId} {...dropHandlers} onFocusCapture={() =>
        void glossary.setContext({ workspaceId: glossaryWorkspaceId ?? null, projectId: glossaryProjectId, sessionId: glossarySessionId })
      }
    >
      {(dragActive || desktopDragActive) && <div className="agent-drop-overlay">{t("composer.dropOverlay")}</div>}
      <header className="agent-header">
        <span className="tone-dot" data-tone={tone} />
        <ModelIcon model={headerModelId} provider={headerProviderId} driverId={session.driver_id} size={18} />
        <div className="agent-heading">
          <h2>{session.title}</h2>
          <span className="agent-sub mono">
            {driverName}
            {modelEffort && ` · ${modelEffort}`} ·{" "}
            {workspace?.is_scratch
              ? t("sidebar.noWorkspace")
              : (session.worktree_path ?? session.target.working_dir)}
            {session.external_session_id && ` · ${t("agent.externalSession", { id: session.external_session_id })}`}
          </span>
        </div>
        {peerRecord && (
          <span className="badge mono" data-peer-badge={peerRecord.peer_id}>
            <Icon name="server" /> {t("peerGroup.peerBadge", { name: peerRecord.peer_name })}
          </span>
        )}
        <span
          className="agent-model-badge"
          data-model-effort-badge="true"
          title={`${driverName} · ${modelTitle} · ${t("composer.reasoningEffort")}: ${effortTitle}`}
        >
          <span className="agent-model-badge-name">{currentModelLabel}</span>
          <span
            className={normalizedEffort === "default" ? "agent-model-badge-effort is-default" : "agent-model-badge-effort"}
            data-reasoning={normalizedEffort}
          >
            {effective.effortLabel}
          </span>
        </span>
        <SessionTiming running={activelyWorking} startedAtMs={session.last_turn_started_at_ms} lastOutputAtMs={session.last_output_at_ms} />
        <span className="tone-badge" data-tone={tone}>
          {t(`sessionStatus.${tone}`)}
        </span>
        {contextIndicator}
        {hasTurns && (
          <button
            type="button"
            className="icon-button ghost agent-collapse-all"
            data-collapsed={allCollapsed ? "true" : undefined}
            aria-label={t(allCollapsed ? "agent.expandAll" : "agent.collapseAll")}
            title={t(allCollapsed ? "agent.expandAll" : "agent.collapseAll")}
            onClick={() =>
              setCollapseCommand((prev) => {
                const wasCollapsed = prev.sessionId === sessionId && prev.version > 0 && !prev.open;
                return {
                  sessionId,
                  open: wasCollapsed,
                  version: prev.version + 1,
                  collapsedUpTo: wasCollapsed ? 0 : knownTotalItems,
                };
              })
            }
          >
            <Icon name={allCollapsed ? "chevronDown" : "chevronUp"} />
          </button>
        )}
        <button
          type="button"
          className="button"
          disabled={session.status === "stopped" || controlAction.pending}
          onClick={() => void runControl(() => store.stopSession(sessionId))}
        >
          <Icon name="stop" />
          {t("agent.stop")}
        </button>
        {paneActions && <PaneActionButtons actions={paneActions} />}
      </header>
      {worktreeMissing && (
        <div className="dock-banner nx-recovery-banner" role="alert" data-worktree-missing="">
          <div className="nx-recovery-text">
            <strong>{t("worktreeMissing.title")}</strong>
            <span>{t("worktreeMissing.description", { path: session.worktree_path })}</span>
            {worktreeAction.error && <span className="form-error">{worktreeAction.error}</span>}
          </div>
          <div className="nx-recovery-actions">
            <button
              type="button"
              className="button primary"
              disabled={worktreeAction.pending || running}
              onClick={() => void worktreeAction.run(() => store.clearSessionWorktree(sessionId))}
            >
              {t(worktreeAction.pending ? "worktreeMissing.resetting" : "worktreeMissing.resetAction")}
            </button>
          </div>
        </div>
      )}

      <LinkActionContext.Provider value={linkActions}>
        <div
          ref={scrollRef}
          className="timeline"
          aria-live="polite"
          {...glossaryAnchor.handlers}
          onScroll={(e) => {
            if (!timeline?.loaded) return;
            const el = e.currentTarget;
            const atBottom = el.scrollHeight - el.scrollTop - el.clientHeight < 32;
            stickToBottom.current = atBottom;
            previousWindow.current.height = el.scrollHeight;
            previousWindow.current.top = el.scrollTop;
            if (committedScrollRef.current?.sessionId === sessionId) {
              committedScrollRef.current.scrollTop = el.scrollTop;
            }
            saveScrollSnapshot(sessionId, {
              stickToBottom: atBottom,
              scrollTop: el.scrollTop,
              visibleCount: effectiveVisibleCount,
              totalItems,
            });
          }}
        >
          {loadError && !timeline ? (
            <div className="panel-placeholder" role="alert">
              <p className="mono">
                {t("agent.loadFailed", {
                  message: formatUserErrorMessage(loadError === "unauthorized" ? { code: "unauthorized" } : loadError),
                })}
              </p>
              <button type="button" className="button" onClick={() => void store.ensureSessionEvents(sessionId)}>
                <Icon name="refresh" />
                {t("agent.retry")}
              </button>
            </div>
          ) : !timeline?.loaded ? (
            <p className="panel-placeholder">{t("agent.loading")}</p>
          ) : timeline.items.length === 0 && !optimisticTurn ? (
            <p className="panel-placeholder">{t("agent.emptyTimeline")}</p>
          ) : (
            <>
              {!expanding && totalHiddenCount > 0 && (
                <div className="timeline-load-older" style={{ display: "flex", justifyContent: "center", padding: "8px 0" }}>
                  <button
                    type="button"
                    className="button"
                    data-load-older-turns="true"
                    disabled={loadingOlder}
                    onClick={loadOlderItems}
                  >
                    {t("agent.loadOlderTurns", { count: totalHiddenCount })}
                  </button>
                </div>
              )}
              {visibleItems.map((item, localIndex) =>
                item.type === "turn" ? (
                  <Turn
                    key={`${sessionId}:${item.turnId}`}
                    turn={timeline.turns[item.turnId]}
                    pendingSteers={item.turnId === latestTurnId ? visibleSteers : undefined}
                    turnLive={running && timeline.turns[item.turnId].running}
                    runningStartedAtMs={timeline.turns[item.turnId].running ? session.last_turn_started_at_ms : undefined}
                    waitingForAttention={item.turnId === latestTurnId && waitingForAttention}
                    waitingCallIds={item.turnId === latestTurnId ? waitingCallIds : undefined}
                    annotation={annotation}
                    previewImage={previewImage}
                    editDisabled={composerDisabled}
                    onEditPrompt={editPrompt}
                    register={registerGlossaryTerm}
                    collapseCommand={activeCollapseCommand}
                    initialOpen={
                      !(allCollapsed && remoteOlderCount + localHiddenCount + localIndex < activeCollapseCommand.collapsedUpTo)
                    }
                  />
                ) : (
                  <Notice key={`notice:${item.seqId}`} notice={item.notice} />
                ),
              )}
              {optimisticTurn && (
                <Turn
                  key={`${sessionId}:${optimisticTurn.turnId}`}
                  turn={optimisticTurn}
                  turnLive
                  annotation={annotation}
                  previewImage={previewImage}
                  editDisabled={composerDisabled}
                  onEditPrompt={editPrompt}
                  register={registerGlossaryTerm}
                />
              )}
            </>
          )}
        </div>
      </LinkActionContext.Provider>
      <GlossarySelectionToolbar
        containerRef={scrollRef}
        workspaceId={glossaryWorkspaceId}
        projectId={glossaryProjectId}
        sessionId={glossarySessionId}
        onRegisterRequest={shellActions ? registerGlossaryTerm : undefined}
      />
      {glossaryAnchor.active && annotation && glossaryWorkspaceId && (
        <Suspense fallback={null}>
          <GlossaryPopover
            key={glossaryAnchor.active.key}
            anchor={glossaryAnchor.active.element}
            pinned={glossaryAnchor.active.pinned}
            resolver={annotation.resolver}
            workspaceId={glossaryWorkspaceId}
            projectId={glossaryProjectId}
            sessionId={glossarySessionId}
            onPin={glossaryAnchor.pin}
            onClose={closeGlossary}
            onKeep={glossaryAnchor.keep}
            onLeave={glossaryAnchor.scheduleClose}
            onOpenModal={openGlossaryModal}
          />
        </Suspense>
      )}

      <div className="composer" data-composer-session-id={sessionId}>
        {readOnly && (
          <p className="inline-notice" role="note">
            {t("agent.readOnlyImport")}
          </p>
        )}
        <PromptQueueBar
          items={queueItems}
          paused={queuePaused}
          waitingTurnCompletion={running && !supportsMidTurnSteer}
          busyItemId={busyItemId ?? activeQueueItemId}
          onInterruptNow={(itemId) => void interruptNow(itemId)}
          onEdit={editQueued}
          onCancel={(itemId) => store.removeQueuedPrompt(sessionId, itemId)}
          onResume={() => {
            store.setQueuePaused(sessionId, false);
            void store.getQueueRunner().then((runner) => runner.resumeSession(sessionId));
          }}
        />
        {error && (
          <p className="form-error mono" role="alert">
            {error}
          </p>
        )}
        {recoveryButtons.length > 0 && (
          <div className="nx-recovery-actions" data-recovery-code={code}>
            {recoveryButtons.map((item) => (
              <button key={item.label} type="button" className="button" disabled={recoveryAction.pending} onClick={item.onClick}>
                {t(item.label)}
              </button>
            ))}
            {recoveryAction.error && <span className="form-error">{recoveryAction.error}</span>}
          </div>
        )}
        {attachmentMenu.overlay}
        <AttachmentBar
          attachments={attachments}
          remote={remoteSession}
          onOpenFile={linkActions?.onOpenFile}
          onFileContextMenu={(event, path, directory) =>
            attachmentMenu.fileHandlers({ path }, directory).onContextMenu?.(event)}
          onAddFiles={addFiles}
          onAddDirectory={peerSession ? undefined : addDirectory}
          onPickDirectoryFallback={peerSession ? undefined : () => setBrowsingFolder(true)}
          onDirectoryError={(err) => setAttachError(formatUserErrorMessage(err))}
          maxFileBytes={MAX_ATTACHMENT_BYTES}
          onFileSizeExceeded={reportTooLarge}
          onRemove={removeAttachment}
          disabled={composerDisabled}
          dragActive={dragActive || desktopDragActive}
        />
        <div className="composer-input">
          <PromptAutocompletePopover
            ref={autocompleteRef}
            text={prompt}
            cursorPos={cursorPos}
            onSearchFiles={searchFiles}
            onListSkills={listSkills}
            onInsertText={(next, cursor) => {
              setCursorPos(cursor);
              setPrompt(next);
              editorRef.current?.setSelection(cursor);
            }}
          />
          <ComposerMarkdownEditor
            ref={editorRef}
            value={prompt}
            rows={3}
            aria-label={t("agent.promptLabel")}
            placeholder={t("composer.placeholder")}
            disabled={composerDisabled}
            onChange={(next, cursor) => {
              setPrompt(next);
              setCursorPos(cursor);
            }}
            onSelect={(start) => setCursorPos(start)}
            onKeyDown={onKeyDown}
            onPaste={onPaste}
            previewImage={previewImage}
          />
          {voice.listening && voice.interimTranscript && <p className="composer-interim muted">{voice.interimTranscript}</p>}
        </div>
        <div className="composer-actions">
          <ModelPickerPopover
            options={modelOptions}
            selectedModelId={harnessModel.modelId}
            selectedDriverId={session.driver_id}
            selectedProviderId={harnessModel.providerId}
            selectedReasoning={normalizedEffort}
            onSelectModel={selectModel}
            onSelectReasoning={selectReasoning}
            disabled={composerDisabled || running || settingAction.pending}
            fallbackDriverId={session.driver_id}
            fallbackModelId={effective.effectiveModelId ?? undefined}
            fallbackProviderId={headerProviderId}
            onOpenProviderSettings={isPeerSession ? undefined : shellActions?.openProviderSettings}
            fallbackModelLabel={effective.modelDisplayName}
            defaultReasoningLabel={effective.defaultEffortLabel ?? undefined}
            disabledTitle={running ? t("composer.modelLockedWhileRunning") : undefined}
          />
          <PermissionModePicker
            value={session.permission_mode ?? "approval_required"}
            onChange={selectPermissionMode}
            disabled={composerDisabled || settingAction.pending}
          />
          {contextIndicator}
          <ComposerInputModeToggle mode={composerInputMode} onModeChange={setComposerInputMode} disabled={composerDisabled} />
          <button
            type="button"
            className="nx-composer-icon-btn composer-voice"
            aria-label={voiceLabel}
            title={voiceLabel}
            aria-pressed={voice.listening}
            disabled={!voice.supported || composerDisabled}
            onClick={voice.toggle}
          >
            <Icon name={voice.listening ? "micOff" : "mic"} />
          </button>
          <span id={sendHintId} className="composer-hint muted">
            {submitCombo
              ? t("composer.sendHint", {
                  combo: formatCombo(submitCombo),
                  newline: formatCombo(submitCombo === "Enter" ? "Shift+Enter" : "Enter"),
                })
              : t("composer.sendUnassignedHint", { newline: formatCombo("Enter") })}
          </span>
          {effectivelyRunning && (
            <button type="button" className="button" onClick={() => void runControl(() => store.cancelTurn(sessionId))}>
              <Icon name="x" />
              {t("agent.cancel")}
            </button>
          )}
          <button
            type="button"
            className="button primary"
            title={
              staging ? t("agent.attachmentStaging") : submitCombo ? `${t("agent.send")} (${formatCombo(submitCombo)})` : undefined
            }
            aria-describedby={sendHintId}
            onClick={() => void submit()}
            disabled={!canSubmitContent || sendBlocked || composerDisabled || staging}
          >
            <Icon name="send" />
            {t("agent.send")}
          </button>
        </div>
      </div>
      {browsingFolder && !peerSession && (
        <Suspense fallback={null}>
          <LocalPathBrowserModal
            mode="directory"
            title={t("composer.attachFolder")}
            initialPath={session.worktree_path ?? session.target.working_dir ?? ""}
            browse={(params) => connection.callRpc("fs.browse_local", params)}
            onSelect={(path) => {
              setBrowsingFolder(false);
              addDirectory(path);
            }}
            onClose={() => setBrowsingFolder(false)}
          />
        </Suspense>
      )}
    </div>
  );
});
