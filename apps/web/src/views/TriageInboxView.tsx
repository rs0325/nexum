import "./triage-inbox.css";
import type { AttentionDecision, AttentionItem, SessionSummary } from "@nexum/rpc-types";
import { lazy, Suspense, useEffect, useMemo, useRef, useState, type FormEvent } from "react";
import { useTranslation } from "react-i18next";
import brand from "virtual:nexum-brand";
import { AttentionQuickActions, isOneKeyBlocked, oneKeyDecision, oneKeyFromEvent } from "../components/attention";
import { formQuestions } from "./attentionQuestions";
import { InboxQuestionForm } from "./InboxQuestionForm";
import { Icon } from "../components/icons";
import { useAction } from "../components/useAction";
import { markdownToPlainText } from "../rich-message/clipboardFormatters";
import {
  selectAnySession,
  selectAnyWorkspace,
  selectSortedAttentionItems,
  useCore,
  useCoreState,
  type SessionTimeline,
} from "../core-store";
import { extractAttentionDetails, type AttentionDetailView } from "./attentionPayload";

const loadRichMessage = () => import("../rich-message/RichMessageView");
const RichMessageView = lazy(async () => ({ default: (await loadRichMessage()).RichMessageView }));
const LinkActionProvider = lazy(async () => ({ default: (await loadRichMessage()).LinkActionContext.Provider }));

const ALL_WORKSPACES = "";
const REPLY_ID_PREFIX = "reply:";
const REPLY_PREVIEW_MAX_CHARS = 600;
const ELAPSED_TICK_MS = 15_000;
const LIST_COLLAPSED_KEY = `${brand.cliName}.inboxListCollapsed.v1`;
/** 一覧と詳細を切り替える 1 ペイン表示の幅。折りたたみはこの幅では適用しない。 */
const SINGLE_PANE_QUERY = "(max-width: 767px)";

function loadListCollapsed(): boolean {
  try {
    return window.localStorage.getItem(LIST_COLLAPSED_KEY) === "true";
  } catch {
    return false;
  }
}

function saveListCollapsed(collapsed: boolean): void {
  try {
    if (collapsed) window.localStorage.setItem(LIST_COLLAPSED_KEY, "true");
    else window.localStorage.removeItem(LIST_COLLAPSED_KEY);
  } catch {
    // ストレージが使えない環境ではこの表示中だけ状態を保つ。
  }
}

function useSinglePane(): boolean {
  const [single, setSingle] = useState(() => window.matchMedia?.(SINGLE_PANE_QUERY).matches === true);
  useEffect(() => {
    const query = window.matchMedia?.(SINGLE_PANE_QUERY);
    if (!query) return;
    setSingle(query.matches);
    const onChange = () => setSingle(query.matches);
    query.addEventListener("change", onChange);
    return () => query.removeEventListener("change", onChange);
  }, []);
  return single;
}

/** 接続中の別 PC から届いた要対応や返答待ちの出所を示すバッジ。 */
function PeerBadge({ record }: { record: { peer_id: string; peer_name: string } | undefined }) {
  const { t } = useTranslation();
  if (!record) return null;
  return (
    <span className="badge mono" data-peer-badge={record.peer_id}>
      <Icon name="server" /> {t("peerGroup.inboxPeerBadge", { name: record.peer_name })}
    </span>
  );
}

/** `payload_json` から抽出したユーザー向けの構造化詳細を表示する（生 JSON は出力しない）。 */
function AttentionStructuredPayload({ details }: { details: AttentionDetailView }) {
  const { t } = useTranslation();
  return (
    <div className="inbox-payload" data-testid="inbox-structured-payload">
      {details.dangerous && (
        <span className="tone-badge" data-tone="error">
          {t("inbox.payload.dangerous")}
        </span>
      )}
      {details.fields.length > 0 && (
        <dl className="inbox-payload-fields">
          {details.fields.map((field) => (
            <div key={`${field.labelKey}:${field.value}`} className="inbox-payload-field">
              <dt>{t(`inbox.payload.${field.labelKey}`)}</dt>
              <dd className={field.mono ? "mono" : undefined}>
                {field.labelKey === "activeHolders" && field.count !== undefined
                  ? t("inbox.payload.activeHoldersCount", { count: field.count })
                  : field.value}
              </dd>
            </div>
          ))}
        </dl>
      )}
      {details.blocks.map((block) => (
        <div key={block.labelKey} className="inbox-payload-block">
          <span className="inbox-payload-label">{t(`inbox.payload.${block.labelKey}`)}</span>
          <pre className="code">{block.content}</pre>
        </div>
      ))}
      {details.extraParams && (
        <details className="inbox-payload-extra">
          <summary>{t("inbox.payload.parameters")}</summary>
          <pre className="code">{details.extraParams}</pre>
        </details>
      )}
    </div>
  );
}

function useElapsedClock(): number {
  const [now, setNow] = useState(Date.now);
  useEffect(() => {
    const timer = setInterval(() => setNow(Date.now()), ELAPSED_TICK_MS);
    return () => clearInterval(timer);
  }, []);
  return now;
}

function Elapsed({ since, now }: { since: number; now: number }) {
  const { t } = useTranslation();
  const minutes = Math.max(0, Math.floor((now - since) / 60_000));
  const label =
    minutes < 1
      ? t("inbox.elapsedJustNow")
      : minutes < 60
        ? t("inbox.elapsedMinutes", { count: minutes })
        : minutes < 1440
          ? t("inbox.elapsedHours", { count: Math.floor(minutes / 60) })
          : t("inbox.elapsedDays", { count: Math.floor(minutes / 1440) });
  return <span className="inbox-elapsed">{label}</span>;
}

/**
 * 秘密情報のマスク入力。値はこのコンポーネントの局所 state だけに置き、
 * 送信の成否・選択切替・アンマウントのいずれでも state と DOM の入力値を空にする。
 */
function SecretInput({ onSubmit }: { onSubmit: (value: string) => Promise<boolean> }) {
  const { t } = useTranslation();
  const [value, setValue] = useState("");
  const [pending, setPending] = useState(false);
  const inputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    const input = inputRef.current!;
    return () => {
      input.value = "";
    };
  }, []);

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    if (!value || pending) return;
    const input = inputRef.current!;
    setPending(true);
    try {
      await onSubmit(value);
    } finally {
      setValue("");
      input.value = "";
      setPending(false);
    }
  };

  return (
    <form className="inbox-reply" onSubmit={submit}>
      <label>
        <span>{t("inbox.secretLabel")}</span>
        <input
          ref={inputRef}
          type="password"
          autoComplete="new-password"
          spellCheck={false}
          value={value}
          disabled={pending}
          onChange={(e) => setValue(e.target.value)}
        />
      </label>
      <button type="submit" className="button primary" disabled={!value || pending}>
        {t("inbox.secretSubmit")}
      </button>
    </form>
  );
}

function TextReply({ onSubmit, pending, secondary }: { onSubmit: (text: string) => Promise<boolean>; pending: boolean; secondary: boolean }) {
  const { t, i18n } = useTranslation();
  const [text, setText] = useState("");
  const submit = async (event: FormEvent) => {
    event.preventDefault();
    if (!pending && text.trim() && (await onSubmit(text.trim()))) setText("");
  };
  return (
    <form className="inbox-reply" onSubmit={submit}>
      <label>
        <span>{secondary ? (i18n.resolvedLanguage === "en" ? "Other (free text)" : "その他（自由入力）") : t("inbox.textLabel")}</span>
        <textarea rows={secondary ? 1 : 3} value={text} disabled={pending} onChange={(e) => setText(e.target.value)} />
      </label>
      <button type="submit" className={secondary ? "button" : "button primary"} disabled={!text.trim() || pending}>
        {t("inbox.textSubmit")}
      </button>
    </form>
  );
}

function extractLatestAssistantPreview(timeline: SessionTimeline | undefined): string | null {
  if (!timeline) return null;
  for (let i = timeline.items.length - 1; i >= 0; i -= 1) {
    const entry = timeline.items[i];
    if (entry.type !== "turn") continue;
    const turn = timeline.turns[entry.turnId];
    if (!turn) continue;
    const text = turn.parts
      .filter((part): part is Extract<(typeof turn.parts)[number], { kind: "text" }> => part.kind === "text")
      .map((part) => part.text)
      .join("")
      .trim();
    if (text) {
      return text.length > REPLY_PREVIEW_MAX_CHARS ? `${text.slice(0, REPLY_PREVIEW_MAX_CHARS)}…` : text;
    }
  }
  return null;
}

function useMediaPreview({ workspace_id, session_id }: Pick<SessionSummary, "workspace_id" | "session_id">) {
  const { connection } = useCore();
  return useMemo(() => (path: string) =>
    connection.callRpc("fs.preview_image", { workspace_id, session_id, path }), [connection, workspace_id, session_id]);
}

function ReadyReplyDetail({
  session,
  completedAtMs,
  onOpenSession,
  onMarkRead,
  onBack,
  now,
}: {
  session: SessionSummary;
  completedAtMs: number;
  onOpenSession?: (workspaceId: string, sessionId: string) => void;
  onMarkRead: () => void;
  onBack: () => void;
  now: number;
}) {
  const { t } = useTranslation();
  const { store } = useCore();
  const previewImage = useMediaPreview(session);
  const workspace = useCoreState((s) => selectAnyWorkspace(s, session.workspace_id));
  const peerSession = useCoreState((s) => s.peerSessions[session.session_id]);
  const timeline = useCoreState((s) => s.sessionTurns[session.session_id]);
  const preview = useMemo(() => extractLatestAssistantPreview(timeline), [timeline]);
  const modelInfo = [session.driver_id, session.model_override].filter(Boolean).join(" · ");

  useEffect(() => {
    void store.ensureSessionEvents(session.session_id).catch(() => {});
  }, [store, session.session_id]);

  return (
    <article className="inbox-detail" aria-label={session.title}>
      <button type="button" className="button inbox-back" onClick={onBack}>
        {t("inbox.back")}
      </button>
      <header className="inbox-detail-header">
        <span className="tone-badge" data-tone="running">
          {t("inbox.readyForReply")}
        </span>
        <PeerBadge record={peerSession} />
        <h2>{session.title}</h2>
        <span className="inbox-meta">
          {workspace?.name}
          {modelInfo ? ` · ${modelInfo}` : ""} · <Elapsed since={completedAtMs} now={now} />
        </span>
      </header>
      {preview === null ? (
        <p className="inbox-description">{t("inbox.replyCompletedHint")}</p>
      ) : (
        <RichMessageView previewImage={previewImage} text={preview} defaultMode="preview" className="inbox-rich-description" />
      )}
      <div className="inbox-reply-actions">
        {onOpenSession && (
          <button
            type="button"
            className="button primary"
            onClick={() => onOpenSession(session.workspace_id, session.session_id)}
          >
            {t("inbox.openSession")}
          </button>
        )}
        <button type="button" className="button" onClick={onMarkRead}>
          {t("inbox.markRead")}
        </button>
      </div>
    </article>
  );
}

function AttentionDetail({
  item,
  onDecide,
  onDismiss,
  onOpenSession,
  onBack,
  pending,
  error,
  now,
}: {
  item: AttentionItem;
  onDecide: (decision: AttentionDecision) => Promise<boolean>;
  onDismiss: () => void;
  onOpenSession?: (workspaceId: string, sessionId: string) => void;
  onBack: () => void;
  pending: boolean;
  error: string | null;
  now: number;
}) {
  const { t } = useTranslation();
  const session = useCoreState((s) => selectAnySession(s, item.session_id));
  const previewImage = useMediaPreview(item);
  const workspace = useCoreState((s) => selectAnyWorkspace(s, item.workspace_id));
  const peerRecord = useCoreState((s) => s.peerAttentions[item.attention_id]);
  const isPending = item.status === "pending";
  const payloadDetails = useMemo(() => extractAttentionDetails(item), [item]);
  const questions = isPending && formQuestions(item);
  const renderDescription = (text: string) => (
    <RichMessageView previewImage={previewImage} text={text} defaultMode="preview" showToolbar={false} className="inbox-rich-option-desc" />
  );
  return (
    <article className="inbox-detail" aria-label={item.title}>
      <button type="button" className="button inbox-back" onClick={onBack}>
        {t("inbox.back")}
      </button>
      <header className="inbox-detail-header">
        <span className="tone-badge" data-tone={isPending ? "attention" : "idle"}>
          {t(`attention.kind.${item.kind}`)}
        </span>
        <PeerBadge record={peerRecord} />
        {onOpenSession && (
          <button
            type="button"
            className="button inbox-open-session-btn"
            onClick={() => onOpenSession(item.workspace_id, item.session_id)}
          >
            {t("inbox.openSession")}
          </button>
        )}
        <h2>{item.title}</h2>
        <span className="inbox-meta">
          {workspace?.name} · {session?.title ?? item.session_id} · <Elapsed since={item.created_at_ms} now={now} />
        </span>
        {item.blocked_downstream_count > 0 && (
          <span className="tag accent">{t("inbox.blocked", { count: item.blocked_downstream_count })}</span>
        )}
      </header>
      {!questions && item.description && !payloadDetails?.hideRawJsonDescription && (
        <RichMessageView previewImage={previewImage} text={item.description} defaultMode="preview" className="inbox-rich-description" />
      )}
      {payloadDetails && <AttentionStructuredPayload key={item.attention_id} details={payloadDetails} />}
      {error && (
        <p className="form-error mono" role="alert">
          {error}
        </p>
      )}
      {isPending ? (
        <div className="inbox-answer">
          {item.kind === "secret_input" ? (
            <SecretInput key={item.attention_id} onSubmit={(value) => onDecide({ kind: "secret_response", value })} />
          ) : questions ? (
            <InboxQuestionForm key={`${item.attention_id}:${JSON.stringify(questions)}`} questions={questions} pending={pending}
              renderDescription={renderDescription} onSubmit={text => void onDecide({ kind: "text_response", text })} />
          ) : (
            <>
              <AttentionQuickActions item={item} pending={pending} onDecide={(d) => void onDecide(d)} showKeys renderDescription={renderDescription} />
              {(item.kind === "clarification_question" || item.kind === "agent_task") && (
                <TextReply
                  key={item.attention_id}
                  secondary={item.options.some((option) => option.option_id !== "acknowledge")}
                  pending={pending}
                  onSubmit={(text) => onDecide({ kind: "text_response", text })}
                />
              )}
            </>
          )}
          <button type="button" className="button ghost-text" disabled={pending} onClick={onDismiss}>
            {t("inbox.dismiss")}
          </button>
        </div>
      ) : (
        <p className="inbox-resolution">
          {t(`attention.status.${item.status}`)}
          {item.resolution_summary && ` · ${item.resolution_summary}`}
        </p>
      )}
    </article>
  );
}

/**
 * 要対応とバックグラウンド返答待ちセッションを優先度順に並べるトリアージ受信箱。
 * デスクトップ幅は一覧＋詳細の 2 ペイン、768px 未満は一覧と詳細を切り替える 1 ペインで表示する。
 * デスクトップ幅では一覧ペインを折りたためる（状態は localStorage に保存）。折りたたみ中は詳細ペイン左上の再表示ボタンで戻す。
 */
export default function TriageInboxView({
  focusAttentionId,
  onOpenSession,
}: {
  focusAttentionId?: string | null;
  onOpenSession?: (workspaceId: string, sessionId: string) => void;
}) {
  const { t } = useTranslation();
  const { store, connection } = useCore();
  const sorted = useCoreState(selectSortedAttentionItems);
  const unreadReplySessions = useCoreState((s) => s.unreadReplySessions);
  const workspaces = useCoreState((s) => s.workspaces);
  const workspaceOrder = useCoreState((s) => s.workspaceOrder);
  const sessions = useCoreState((s) => s.sessions);
  const peerSessions = useCoreState((s) => s.peerSessions);
  const peerWorkspaces = useCoreState((s) => s.peerWorkspaces);
  const peerAttentions = useCoreState((s) => s.peerAttentions);
  const peerWorkspaceOptions = useMemo(
    () =>
      Object.values(peerWorkspaces).sort(
        (a, b) =>
          a.peer_name.localeCompare(b.peer_name) ||
          a.peer_id.localeCompare(b.peer_id) ||
          a.workspace.sort_order - b.workspace.sort_order,
      ),
    [peerWorkspaces],
  );
  const [statusFilter, setStatusFilter] = useState<"pending" | "all">("pending");
  const [workspaceFilter, setWorkspaceFilter] = useState(ALL_WORKSPACES);
  const [selectedId, setSelectedId] = useState<string | null>(focusAttentionId ?? null);
  const [showDetail, setShowDetail] = useState(Boolean(focusAttentionId));
  const [listCollapsed, setListCollapsed] = useState(loadListCollapsed);
  const singlePane = useSinglePane();
  const collapsed = listCollapsed && !singlePane;
  const action = useAction();
  const now = useElapsedClock();

  const toggleList = (next: boolean) => {
    setListCollapsed(next);
    saveListCollapsed(next);
  };

  useEffect(() => {
    if (!focusAttentionId) return;
    setStatusFilter("all");
    setSelectedId(focusAttentionId);
    setShowDetail(true);
  }, [focusAttentionId]);

  // 選択中のワークスペースが削除されたら全ワークスペース表示へ戻す。
  const effectiveWorkspaceFilter =
    workspaces[workspaceFilter] || peerWorkspaces[workspaceFilter] ? workspaceFilter : ALL_WORKSPACES;
  const items = useMemo(
    () =>
      sorted.filter(
        (item) =>
          (statusFilter === "all" || item.status === "pending") &&
          (effectiveWorkspaceFilter === ALL_WORKSPACES || item.workspace_id === effectiveWorkspaceFilter),
      ),
    [sorted, statusFilter, effectiveWorkspaceFilter],
  );
  const pendingSessionIds = useMemo(
    () => new Set(sorted.filter((item) => item.status === "pending").map((item) => item.session_id)),
    [sorted],
  );
  // 未処理の要対応があるセッションは質問カード側だけに出す。
  const replyItems = useMemo(
    () =>
      Object.entries(unreadReplySessions)
        .filter(([sessionId]) => !pendingSessionIds.has(sessionId))
        .map(([sessionId, completedAtMs]) => {
          const session = sessions[sessionId] ?? peerSessions[sessionId]?.session;
          return session ? { id: `${REPLY_ID_PREFIX}${sessionId}`, session, completedAtMs } : null;
        })
        .filter((entry): entry is { id: string; session: SessionSummary; completedAtMs: number } =>
          Boolean(
            entry &&
              (effectiveWorkspaceFilter === ALL_WORKSPACES || entry.session.workspace_id === effectiveWorkspaceFilter),
          ),
        )
        .sort((a, b) => b.completedAtMs - a.completedAtMs || a.session.session_id.localeCompare(b.session.session_id)),
    [unreadReplySessions, pendingSessionIds, sessions, peerSessions, effectiveWorkspaceFilter],
  );

  const exactAttention = items.find((item) => item.attention_id === selectedId);
  const exactReply = replyItems.find((entry) => entry.id === selectedId);
  const selectedAttention = exactAttention ?? (exactReply ? undefined : items[0]);
  const selectedReply = exactReply ?? (!selectedAttention ? replyItems[0] : undefined);
  const selection = selectedAttention ?? selectedReply?.session;
  const workspaceId = selection?.workspace_id;
  const sessionId = selection?.session_id;
  const session = useCoreState((s) => sessionId ? selectAnySession(s, sessionId) : undefined);
  const workspace = useCoreState((s) => workspaceId ? selectAnyWorkspace(s, workspaceId) : undefined);
  const activeSelectionId = selectedAttention?.attention_id ?? selectedReply?.id ?? null;
  const { clearError } = action;

  useEffect(clearError, [activeSelectionId]);

  /** 解決・既読直後に、絞り込み条件で最優先の未処理項目へフォーカスを移す。 */
  const focusNext = () => {
    const state = store.getState();
    const nextAttention = selectSortedAttentionItems(state).find(
      (item) =>
        item.status === "pending" &&
        (effectiveWorkspaceFilter === ALL_WORKSPACES || item.workspace_id === effectiveWorkspaceFilter),
    );
    if (nextAttention) {
      setSelectedId(nextAttention.attention_id);
      return;
    }
    const nextReplyId = Object.entries(state.unreadReplySessions)
      .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
      .map(([sid]) => sid)
      .find((sid) => {
        const s = selectAnySession(state, sid);
        return Boolean(s && (effectiveWorkspaceFilter === ALL_WORKSPACES || s.workspace_id === effectiveWorkspaceFilter));
      });
    setSelectedId(nextReplyId ? `${REPLY_ID_PREFIX}${nextReplyId}` : null);
  };

  const decide = async (item: AttentionItem, decision: AttentionDecision): Promise<boolean> => {
    const ok = await action.run(() => store.resolveAttention(item.attention_id, decision));
    if (ok) focusNext();
    return ok;
  };

  const dismiss = async (item: AttentionItem) => {
    if (await action.run(() => store.dismissAttention(item.attention_id))) focusNext();
  };

  const handleOpenSession = onOpenSession
    ? (workspaceId: string, sessionId: string) => {
        store.markSessionRead(sessionId);
        onOpenSession(workspaceId, sessionId);
      }
    : undefined;

  const handleMarkRead = (sessionId: string) => {
    store.markSessionRead(sessionId);
    focusNext();
  };

  const decideRef = useRef(decide);
  decideRef.current = decide;
  const pendingRef = useRef(action.pending);
  pendingRef.current = action.pending;

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (!selectedAttention || pendingRef.current || isOneKeyBlocked(event)) return;
      const key = oneKeyFromEvent(event);
      const decision = key && oneKeyDecision(selectedAttention, key);
      if (!decision) return;
      event.preventDefault();
      void decideRef.current(selectedAttention, decision);
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [selectedAttention]);

  const pendingCount = items.filter((item) => item.status === "pending").length + replyItems.length;
  const hasAnyItem = items.length > 0 || replyItems.length > 0;

  return (
    <div
      className="inbox"
      data-pane={showDetail && (selectedAttention || selectedReply) ? "detail" : "list"}
      data-list-collapsed={collapsed ? "true" : "false"}
    >
      <section
        className="inbox-list-pane"
        aria-label={t("inbox.title")}
        aria-hidden={collapsed || undefined}
        inert={collapsed || undefined}
      >
        <header className="inbox-toolbar">
          <div className="segmented" role="group" aria-label={t("inbox.statusFilter")}>
            <button type="button" aria-pressed={statusFilter === "pending"} onClick={() => setStatusFilter("pending")}>
              {t("inbox.filterPending")}
            </button>
            <button type="button" aria-pressed={statusFilter === "all"} onClick={() => setStatusFilter("all")}>
              {t("inbox.filterAll")}
            </button>
          </div>
          <select
            aria-label={t("inbox.workspaceFilter")}
            value={effectiveWorkspaceFilter}
            onChange={(e) => setWorkspaceFilter(e.target.value)}
          >
            <option value={ALL_WORKSPACES}>{t("inbox.allWorkspaces")}</option>
            {workspaceOrder.map((id) => (
              <option key={id} value={id}>
                {workspaces[id].name}
              </option>
            ))}
            {peerWorkspaceOptions.map(({ peer_name, workspace }) => (
              <option key={workspace.workspace_id} value={workspace.workspace_id}>
                {workspace.name} · {t("peerGroup.inboxPeerBadge", { name: peer_name })}
              </option>
            ))}
          </select>
          {!singlePane && (
            <button
              type="button"
              className="icon-button inbox-collapse-btn"
              aria-label={t("inbox.collapseList")}
              title={t("inbox.collapseList")}
              aria-expanded={!collapsed}
              onClick={() => toggleList(true)}
            >
              <Icon name="sidebar" />
            </button>
          )}
        </header>
        {!hasAnyItem ? (
          <p className="panel-placeholder">{t("inbox.empty")}</p>
        ) : (
          <ul className="inbox-list">
            {items.map((item) => (
              <li key={item.attention_id}>
                <button
                  type="button"
                  className="inbox-item"
                  aria-current={item === selectedAttention}
                  data-status={item.status}
                  onClick={() => {
                    setSelectedId(item.attention_id);
                    setShowDetail(true);
                  }}
                >
                  <span className="inbox-item-title">
                    <span className="tone-dot" data-tone={item.status === "pending" ? "attention" : "idle"} />
                    {markdownToPlainText(item.title).replace(/\s+/g, " ").trim()}
                  </span>
                  <span className="inbox-item-sub">
                    {t(`attention.kind.${item.kind}`)} ·{" "}
                    {(sessions[item.session_id] ?? peerSessions[item.session_id]?.session)?.title ?? item.session_id}
                  </span>
                  <span className="inbox-item-meta">
                    <PeerBadge record={peerAttentions[item.attention_id]} />
                    {item.blocked_downstream_count > 0 && (
                      <span className="tag accent" title={t("inbox.blocked", { count: item.blocked_downstream_count })}>
                        {t("inbox.blockedShort", { count: item.blocked_downstream_count })}
                      </span>
                    )}
                    <Elapsed since={item.created_at_ms} now={now} />
                  </span>
                </button>
              </li>
            ))}
            {replyItems.map((entry) => {
              const wsName =
                workspaces[entry.session.workspace_id]?.name ??
                peerWorkspaces[entry.session.workspace_id]?.workspace.name;
              return (
                <li key={entry.id}>
                  <button
                    type="button"
                    className="inbox-item"
                    aria-current={entry === selectedReply}
                    data-status="pending"
                    data-kind="ready_reply"
                    onClick={() => {
                      setSelectedId(entry.id);
                      setShowDetail(true);
                    }}
                  >
                    <span className="inbox-item-title">
                      <span className="tone-dot" data-tone="running" />
                      {entry.session.title}
                    </span>
                    <span className="inbox-item-sub">
                      {t("inbox.readyForReply")}
                      {wsName ? ` · ${wsName}` : ""}
                    </span>
                    <span className="inbox-item-meta">
                      <PeerBadge record={peerSessions[entry.session.session_id]} />
                      <Elapsed since={entry.completedAtMs} now={now} />
                    </span>
                  </button>
                </li>
              );
            })}
          </ul>
        )}
      </section>
      <section className="inbox-detail-pane">
        {collapsed && (
          <button
            type="button"
            className="button inbox-expand-list-btn"
            aria-label={t("inbox.expandList")}
            title={t("inbox.expandList")}
            aria-expanded={false}
            onClick={() => toggleList(false)}
          >
            <Icon name="sidebar" />
            <span>{t("inbox.expandList")}</span>
            {pendingCount > 0 && <span className="inbox-expand-count">{pendingCount}</span>}
          </button>
        )}
        <Suspense fallback={null}>
          <LinkActionProvider
            value={{
              rpc: connection.callRpc,
              workspaceId,
              workspaceRoot: session?.worktree_path ?? session?.target.working_dir ?? workspace?.root_path,
              remoteSession: session?.target.kind === "ssh_lease",
              sessionId,
            }}
          >
            {selectedAttention ? (
              <AttentionDetail
                key={selectedAttention.attention_id}
                item={selectedAttention}
                pending={action.pending}
                error={action.error}
                now={now}
                onDecide={(decision) => decide(selectedAttention, decision)}
                onDismiss={() => void dismiss(selectedAttention)}
                onOpenSession={handleOpenSession}
                onBack={() => setShowDetail(false)}
              />
            ) : selectedReply ? (
              <ReadyReplyDetail
                key={selectedReply.id}
                session={selectedReply.session}
                completedAtMs={selectedReply.completedAtMs}
                now={now}
                onOpenSession={handleOpenSession}
                onMarkRead={() => handleMarkRead(selectedReply.session.session_id)}
                onBack={() => setShowDetail(false)}
              />
            ) : (
              <p className="panel-placeholder">{t("inbox.noSelection")}</p>
            )}
          </LinkActionProvider>
        </Suspense>
      </section>
    </div>
  );
}
