import { useTranslation } from "react-i18next";
import type { PromptAttachmentKind } from "@nexum/rpc-types";
import { Icon } from "../components/icons";
import "./composer.css";

export interface QueuedPromptAttachmentSummary {
  id: string;
  displayName: string;
  kind: PromptAttachmentKind;
}

export interface QueuedPromptItem {
  id: string;
  prompt: string;
  attachments?: QueuedPromptAttachmentSummary[];
  createdAtMs: number;
}

export interface PromptQueueBarProps {
  items: QueuedPromptItem[];
  /** エラーや手動キャンセル後に自動デキューが一時停止している場合 true。 */
  paused?: boolean;
  /** 実行中かつ途中ステアリング非対応のセッションで、ターン完了後の自動送信待ち状態にある場合 true。 */
  waitingTurnCompletion?: boolean;
  /** 「今すぐ反映（割り込み）」処理中の項目 ID。 */
  busyItemId?: string | null;
  onInterruptNow: (itemId: string) => void;
  onEdit: (itemId: string) => void;
  onCancel: (itemId: string) => void;
  onResume?: () => void;
}

/** 推論中に送信された待機プロンプトを表示し、「今すぐ反映（割り込み）」「編集」「取消」を提供する。 */
export function PromptQueueBar({
  items,
  paused = false,
  waitingTurnCompletion = false,
  busyItemId = null,
  onInterruptNow,
  onEdit,
  onCancel,
  onResume,
}: PromptQueueBarProps) {
  const { t } = useTranslation();

  if (items.length === 0) {
    return null;
  }

  const showWaitingHint = waitingTurnCompletion && !paused;

  return (
    <section
      className="nx-queue-bar"
      data-prompt-queue-bar="true"
      data-waiting-turn-completion={showWaitingHint ? "true" : undefined}
      aria-label={t("composer.queueTitle", { count: items.length })}
    >
      <header className="nx-queue-header">
        <span className="nx-queue-title">
          {t("composer.queueTitle", { count: items.length })}
        </span>
        {showWaitingHint && (
          <span
            className="nx-queue-title"
            data-queue-waiting="true"
            role="status"
            style={{ display: "inline-flex", alignItems: "center", gap: 6 }}
          >
            <span className="tone-dot" data-tone="running" aria-hidden="true" />
            <span>{`${t("sessionStatus.running")} · ${t("leases.state.queued")} (${t("composer.queueInterrupt")})`}</span>
          </span>
        )}
        {paused && onResume && (
          <button
            type="button"
            className="nx-queue-btn is-primary"
            disabled={busyItemId !== null}
            onClick={onResume}
          >
            <Icon name="send" />
            <span>{t("composer.queueResume")}</span>
          </button>
        )}
      </header>

      <ol className="nx-queue-list">
        {items.map((item, idx) => {
          const isBusy = busyItemId === item.id;
          const displayText =
            item.prompt.trim().length > 0
              ? item.prompt
              : (item.attachments?.map((att) => att.displayName).filter(Boolean).join(", ") ?? "");
          return (
            <li key={item.id} className="nx-queue-item" data-queue-item-id={item.id}>
              <span className="nx-queue-index mono">#{idx + 1}</span>
              <div className="nx-queue-content">
                <span className="nx-queue-text" title={displayText}>
                  {displayText}
                </span>
                {item.attachments && item.attachments.length > 0 && (
                  <span className="nx-queue-attach-badge">
                    <Icon name="paperclip" />
                    <span>{item.attachments.length}</span>
                  </span>
                )}
              </div>
              <div className="nx-queue-actions">
                <button
                  type="button"
                  className="nx-queue-btn is-interrupt"
                  disabled={busyItemId !== null}
                  onClick={() => onInterruptNow(item.id)}
                  title={t("composer.queueInterrupt")}
                >
                  <Icon name="zap" />
                  <span>{isBusy ? "…" : t("composer.queueInterrupt")}</span>
                </button>
                <button
                  type="button"
                  className="nx-queue-btn"
                  disabled={busyItemId !== null}
                  onClick={() => onEdit(item.id)}
                  title={t("composer.queueEdit")}
                >
                  <Icon name="edit" />
                  <span>{t("composer.queueEdit")}</span>
                </button>
                <button
                  type="button"
                  className="nx-queue-btn is-danger"
                  disabled={busyItemId !== null}
                  onClick={() => onCancel(item.id)}
                  title={t("composer.queueCancel")}
                >
                  <Icon name="x" />
                  <span>{t("composer.queueCancel")}</span>
                </button>
              </div>
            </li>
          );
        })}
      </ol>
    </section>
  );
}
