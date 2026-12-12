import "./attention.css";
import type { AttentionDecision, AttentionItem } from "@nexum/rpc-types";
import { useTranslation } from "react-i18next";

/** 承認系の 3 択（`Approve` / `ApproveAlways` / `Deny`）で答える要対応か。 */
export function usesApproval(item: AttentionItem): boolean {
  if (item.kind === "tool_approval") return true;
  return item.options.length === 0 && item.kind !== "clarification_question" && item.kind !== "secret_input";
}

/**
 * ワンキー回答（`y` / `a` / `n` / `1-9`）に対応する決定。対応しないキーは `null`。
 * `allowed` に含まれないキーは無視する。
 */
export function oneKeyDecision(item: AttentionItem, key: string, allowed = "yan123456789"): AttentionDecision | null {
  if (item.status !== "pending" || item.kind === "secret_input" || key.length !== 1 || !allowed.includes(key)) {
    return null;
  }
  if (usesApproval(item)) {
    if (key === "y") return { kind: "approve" };
    if (key === "a" && item.kind === "tool_approval") return { kind: "approve_always" };
    if (key === "n") return { kind: "deny" };
  }
  const index = Number(key) - 1;
  const option = index >= 0 ? item.options[index] : undefined;
  return option && !usesApproval(item) ? { kind: "select_option", option_id: option.option_id } : null;
}

/** キー長押しの自動リピート・テキスト入力中・IME 変換中・修飾キー併用時はワンキー回答を発火させない。 */
export function isOneKeyBlocked(event: KeyboardEvent): boolean {
  if (event.repeat || event.isComposing || event.ctrlKey || event.metaKey || event.altKey) return true;
  const target = event.target;
  if (!(target instanceof HTMLElement)) return false;
  return target.isContentEditable || ["INPUT", "TEXTAREA", "SELECT"].includes(target.tagName);
}

/** 承認ボタンまたは選択肢ボタン。`showKeys` でワンキーのヒントを併記する。 */
export function AttentionQuickActions({
  item,
  pending,
  onDecide,
  showKeys = false,
}: {
  item: AttentionItem;
  pending: boolean;
  onDecide: (decision: AttentionDecision) => void;
  showKeys?: boolean;
}) {
  const { t } = useTranslation();
  if (usesApproval(item)) {
    const buttons: { decision: AttentionDecision; label: string; key: string; tone: string }[] = [
      { decision: { kind: "approve" }, label: t("attention.approve"), key: "y", tone: "approve" },
      ...(item.kind === "tool_approval"
        ? [{ decision: { kind: "approve_always" } as AttentionDecision, label: t("attention.approveAlways"), key: "a", tone: "approve" }]
        : []),
      { decision: { kind: "deny" }, label: t("attention.deny"), key: "n", tone: "deny" },
    ];
    return (
      <div className="attention-actions">
        {buttons.map((button) => (
          <button
            key={button.key}
            type="button"
            className="button attention-button"
            data-decision={button.tone}
            disabled={pending}
            onClick={() => onDecide(button.decision)}
          >
            {button.label}
            {showKeys && <kbd>{button.key}</kbd>}
          </button>
        ))}
      </div>
    );
  }
  return (
    <div className="attention-actions">
      {item.options.map((option, index) => (
        <button
          key={option.option_id}
          type="button"
          className="button attention-button"
          data-decision={option.tone === "deny" ? "deny" : option.tone === "neutral" ? "neutral" : "approve"}
          title={option.description}
          disabled={pending}
          onClick={() => onDecide({ kind: "select_option", option_id: option.option_id })}
        >
          {option.label}
          {showKeys && index < 9 && <kbd>{index + 1}</kbd>}
        </button>
      ))}
    </div>
  );
}
