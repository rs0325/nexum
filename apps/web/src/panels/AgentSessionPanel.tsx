import {
  lazy,
  memo,
  Suspense,
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  type FormEvent,
  type KeyboardEvent,
} from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import { sessionTone } from "../components/sessionTone";
import { useAction } from "../components/useAction";
import { totalUsage, useCore, useCoreState, type SessionNotice, type ToolCallView, type TurnView } from "../core-store";
import {
  AnnotatedMessageText,
  useGlossaryAnchor,
  useSessionGlossary,
  type GlossaryAnnotation,
} from "../glossary/AnnotatedMessageText";
import { useGlossaryStore, type GlossaryModalTab } from "../glossary/glossaryStore";

const GlossaryPopover = lazy(() => import("../glossary/GlossaryPopover"));

function ToolCallCard({ call }: { call: ToolCallView }) {
  const { t } = useTranslation();
  const label = { running: "agent.toolRunning", ok: "agent.toolOk", error: "agent.toolError" }[call.status];
  return (
    <details className="tool-card" data-status={call.status}>
      <summary>
        <span className="tool-name mono">{call.toolName}</span>
        {call.summary && <span className="tool-summary">{call.summary}</span>}
        <span className="tool-badge" data-status={call.status}>
          {t(label)}
        </span>
      </summary>
      <div className="tool-body">
        <span className="tool-label">{t("agent.toolArguments")}</span>
        <pre className="code">{call.argumentsJson}</pre>
        {call.output && (
          <>
            <span className="tool-label">{t("agent.toolOutput")}</span>
            <pre className="code">{call.output}</pre>
          </>
        )}
      </div>
    </details>
  );
}

/** 完了済みターンは `TurnView` の参照が変わらないため、ストリーミング中も再描画・再注釈しない。 */
const Turn = memo(function Turn({ turn, annotation }: { turn: TurnView; annotation: GlossaryAnnotation | null }) {
  const { t } = useTranslation();
  return (
    <article className="turn">
      {turn.userMessage !== undefined && (
        <div className="message" data-role="user">
          <span className="message-role">{t("agent.you")}</span>
          <div className="message-body">{turn.userMessage}</div>
        </div>
      )}
      {(turn.parts.length > 0 || turn.running) && (
        <div className="message" data-role="assistant">
          <span className="message-role">
            {t("agent.assistant")}
            {turn.running && <span className="tone-dot" data-tone="running" />}
          </span>
          {turn.parts.map((part, index) => {
            if (part.kind === "text") {
              return <AnnotatedMessageText key={index} text={part.text} running={turn.running} annotation={annotation} />;
            }
            if (part.kind === "thought") {
              return (
                <details key={index} className="thought">
                  <summary>{t("agent.thinking")}</summary>
                  <div className="thought-body">{part.text}</div>
                </details>
              );
            }
            const call = turn.toolCalls[part.callId];
            return call ? <ToolCallCard key={part.callId} call={call} /> : null;
          })}
          {turn.attention.map((item) => (
            <p key={item.attentionId} className="inline-notice" data-tone="attention">
              {t("agent.attention", { reason: item.title ?? item.reason })}
            </p>
          ))}
          {turn.leases.map((lease, index) => (
            <p key={index} className="inline-notice" data-tone="lease-wait">
              {t("agent.lease", { target: lease.targetId, user: lease.osUser, scope: lease.scope })}
            </p>
          ))}
          {(turn.usage || turn.stopReason) && (
            <footer className="turn-meta">
              {turn.stopReason && <span>{t(`agent.stopReason.${turn.stopReason}`)}</span>}
              {turn.usage && (
                <span className="mono">
                  {t("agent.usage", { input: turn.usage.inputTokens, output: turn.usage.outputTokens })}
                </span>
              )}
            </footer>
          )}
        </div>
      )}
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
          {t("agent.sessionError", { code: notice.code, message: notice.message })}
        </p>
      );
  }
}

/** エージェントセッションの会話タイムラインと入力コンポーザ。 */
export function AgentSessionPanel({ sessionId, onTitle }: { sessionId: string; onTitle: (title: string) => void }) {
  const { t } = useTranslation();
  const { store } = useCore();
  const session = useCoreState((s) => s.sessions[sessionId]);
  const timeline = useCoreState((s) => s.sessionTurns[sessionId]);
  const loadError = useCoreState((s) => s.sessionLoadErrors[sessionId]);
  const hydrated = useCoreState((s) => s.hydrated);
  const prompt = useCoreState((s) => s.sessionDrafts[sessionId] ?? "");
  const setPrompt = (draft: string) => store.setSessionDraft(sessionId, draft);
  const action = useAction();
  const scrollRef = useRef<HTMLDivElement>(null);
  const stickToBottom = useRef(true);
  const glossary = useGlossaryStore();
  const glossaryAnchor = useGlossaryAnchor();
  const annotation = useSessionGlossary(session?.workspace_id, timeline);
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

  const title = session?.title;
  useEffect(() => {
    if (title) onTitle(title);
  }, [title, onTitle]);

  useLayoutEffect(() => {
    const el = scrollRef.current;
    if (el && stickToBottom.current) el.scrollTop = el.scrollHeight;
  }, [timeline]);

  if (!session) {
    return <div className="panel-placeholder">{hydrated ? t("agent.notFound") : t("agent.loading")}</div>;
  }

  const tone = sessionTone(session, timeline);
  const running = session.status === "running";
  // 引継ぎ時に実行ドライバーが無く、閲覧専用アーカイブとして取り込まれたセッション。
  const readOnly = session.driver_id.startsWith("import:");
  const composerDisabled = readOnly || session.status === "stopped";
  const usage = timeline ? totalUsage(timeline) : null;

  const submit = async (event?: FormEvent) => {
    event?.preventDefault();
    const text = prompt.trim();
    if (!text || action.pending || composerDisabled) return;
    stickToBottom.current = true;
    if (await action.run(() => store.sendTurn(sessionId, text))) setPrompt("");
  };

  const onKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    if (event.key === "Enter" && (event.ctrlKey || event.metaKey)) void submit();
  };

  return (
    <div className="agent-panel">
      <header className="agent-header">
        <span className="tone-dot" data-tone={tone} />
        <div className="agent-heading">
          <h2>{session.title}</h2>
          <span className="agent-sub mono">
            {session.driver_id} · {session.worktree_path ?? session.target.working_dir}
            {timeline?.externalSessionId && ` · ${t("agent.externalSession", { id: timeline.externalSessionId })}`}
          </span>
        </div>
        <span className="tone-badge" data-tone={tone}>
          {t(`sessionStatus.${tone}`)}
        </span>
        {usage && (usage.inputTokens > 0 || usage.outputTokens > 0) && (
          <span className="agent-usage mono">
            {t("agent.usage", { input: usage.inputTokens, output: usage.outputTokens })}
          </span>
        )}
        <button
          type="button"
          className="button"
          disabled={session.status === "stopped" || action.pending}
          onClick={() => void action.run(() => store.stopSession(sessionId))}
        >
          <Icon name="stop" />
          {t("agent.stop")}
        </button>
      </header>

      <div
        ref={scrollRef}
        className="timeline"
        aria-live="polite"
        {...glossaryAnchor.handlers}
        onScroll={(e) => {
          const el = e.currentTarget;
          stickToBottom.current = el.scrollHeight - el.scrollTop - el.clientHeight < 32;
        }}
      >
        {loadError && !timeline ? (
          <div className="panel-placeholder" role="alert">
            <p className="mono">{t("agent.loadFailed", { message: loadError })}</p>
            <button type="button" className="button" onClick={() => void store.ensureSessionEvents(sessionId)}>
              <Icon name="refresh" />
              {t("agent.retry")}
            </button>
          </div>
        ) : !timeline?.loaded ? (
          <p className="panel-placeholder">{t("agent.loading")}</p>
        ) : timeline.items.length === 0 ? (
          <p className="panel-placeholder">{t("agent.emptyTimeline")}</p>
        ) : (
          timeline.items.map((item) =>
            item.type === "turn" ? (
              <Turn key={item.turnId} turn={timeline.turns[item.turnId]} annotation={annotation} />
            ) : (
              <Notice key={`notice:${item.seqId}`} notice={item.notice} />
            ),
          )
        )}
      </div>
      {glossaryAnchor.active && annotation && (
        <Suspense fallback={null}>
          <GlossaryPopover
            key={glossaryAnchor.active.key}
            anchor={glossaryAnchor.active.element}
            pinned={glossaryAnchor.active.pinned}
            resolver={annotation.resolver}
            workspaceId={session.workspace_id}
            onPin={glossaryAnchor.pin}
            onClose={closeGlossary}
            onKeep={glossaryAnchor.keep}
            onLeave={glossaryAnchor.scheduleClose}
            onOpenModal={openGlossaryModal}
          />
        </Suspense>
      )}

      <form className="composer" onSubmit={submit}>
        {readOnly && (
          <p className="inline-notice" role="note">
            {t("agent.readOnlyImport")}
          </p>
        )}
        {action.error && (
          <p className="form-error mono" role="alert">
            {action.error}
          </p>
        )}
        <textarea
          value={prompt}
          rows={3}
          aria-label={t("agent.promptLabel")}
          placeholder={t("agent.promptPlaceholder")}
          disabled={composerDisabled}
          onChange={(e) => setPrompt(e.target.value)}
          onKeyDown={onKeyDown}
        />
        <div className="composer-actions">
          {running && (
            <button type="button" className="button" onClick={() => void action.run(() => store.cancelTurn(sessionId))}>
              <Icon name="x" />
              {t("agent.cancel")}
            </button>
          )}
          <button
            type="submit"
            className="button primary"
            disabled={!prompt.trim() || action.pending || composerDisabled}
          >
            <Icon name="send" />
            {t("agent.send")}
          </button>
        </div>
      </form>
    </div>
  );
}
