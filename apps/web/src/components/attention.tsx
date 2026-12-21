import "./attention.css";
import { formQuestions } from "../views/attentionQuestions";
import type { ReactNode } from "react";
import type { AttentionDecision, AttentionItem } from "@nexum/rpc-types";
import { useTranslation } from "react-i18next";
import { formatCombo, matchesKeybind, useKeybindStore } from "../keybindings/keybindStore";

/** 承認系の 3 択（`Approve` / `ApproveAlways` / `Deny`）で答える要対応か。 */
export function usesApproval(item: AttentionItem): boolean {
  if (item.kind === "tool_approval") return true;
  return (
    item.options.length === 0 &&
    item.kind !== "clarification_question" &&
    item.kind !== "secret_input" &&
    item.kind !== "agent_task"
  );
}

/** 「常に承認」を提示できる承認か。選択肢を明示した承認（SQL 書込承認など）は `approve_always` を含む場合だけ許可する。 */
export function allowsApproveAlways(item: AttentionItem): boolean {
  return (
    item.kind === "tool_approval" &&
    (item.options.length === 0 ||
      item.options.some((option) => option.option_id === "approve_always" || option.tone === "approve_always"))
  );
}

/**
 * ワンキー回答（`y` / `a` / `n` / `1-9`）に対応する決定。対応しないキーは `null`。
 * `allowed` に含まれないキーは無視する。
 */
export function oneKeyDecision(item: AttentionItem, key: string, allowed = "yan123456789"): AttentionDecision | null {
  if (formQuestions(item)) return null;
  if (item.status !== "pending" || item.kind === "secret_input" || key.length !== 1 || !allowed.includes(key)) {
    return null;
  }
  if (usesApproval(item)) {
    if (key === "y") return { kind: "approve" };
    if (key === "a" && allowsApproveAlways(item)) return { kind: "approve_always" };
    if (key === "n") return { kind: "deny" };
  }
  const index = Number(key) - 1;
  const option = index >= 0 ? item.options[index] : undefined;
  return option && !usesApproval(item) ? { kind: "select_option", option_id: option.option_id } : null;
}

/**
 * ワンキー回答の判定キー。承認・拒否はキーバインド設定（`attention.approve` / `attention.deny`）で判定し、
 * 修飾キー付きの割り当て（`Ctrl+Y` など）も受け付ける。既定の `y` / `n` を別キーへ割り当て直した場合は元のキーを無効にする。
 * それ以外のワンキー（`a` / `1-9`）は修飾キー併用時を除き押下キーをそのまま返す。
 */
export function oneKeyFromEvent(event: KeyboardEvent): string | null {
  if (matchesKeybind(event, "attention.approve")) return "y";
  if (matchesKeybind(event, "attention.deny")) return "n";
  if (event.ctrlKey || event.metaKey || event.altKey) return null;
  // 仮想キーボード等で物理キーが取れない場合は、押下文字だけで判定する。
  if (!event.code) return event.key;
  return event.key === "y" || event.key === "n" ? null : event.key;
}

/** 処理済み・キー長押しの自動リピート・IME 変換中・モーダル表示中・テキスト入力中はワンキー回答を発火させない。 */
export function isOneKeyBlocked(event: KeyboardEvent): boolean {
  if (event.defaultPrevented || event.repeat || event.isComposing || event.keyCode === 229) return true;
  if (document.querySelector('[aria-modal="true"]')) return true;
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
  renderDescription,
}: {
  item: AttentionItem;
  pending: boolean;
  onDecide: (decision: AttentionDecision) => void;
  showKeys?: boolean;
  renderDescription?: (text: string) => ReactNode;
}) {
  const { t } = useTranslation();
  const keybinds = useKeybindStore();
  if (usesApproval(item)) {
    const approveKey = keybinds["attention.approve"];
    const denyKey = keybinds["attention.deny"];
    const buttons: { decision: AttentionDecision; label: string; key: string; hint: string | null; tone: string }[] = [
      { decision: { kind: "approve" }, label: t("attention.approve"), key: "y", hint: approveKey && formatCombo(approveKey), tone: "approve" },
      ...(allowsApproveAlways(item)
        ? [{ decision: { kind: "approve_always" } as AttentionDecision, label: t("attention.approveAlways"), key: "a", hint: "a", tone: "approve" }]
        : []),
      { decision: { kind: "deny" }, label: t("attention.deny"), key: "n", hint: denyKey && formatCombo(denyKey), tone: "deny" },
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
            {showKeys && button.hint && <kbd>{button.hint}</kbd>}
          </button>
        ))}
      </div>
    );
  }
  return (
    <div className={renderDescription ? "attention-actions inbox-choices" : "attention-actions"}>
      {item.options.map((option, index) => {
        const label =
          item.kind === "agent_task" &&
          option.option_id === "acknowledge" &&
          (!option.label || option.label === "Acknowledge" || option.label === "確認済み")
            ? t("attention.acknowledge")
            : option.label;
        return (
          <button
            key={option.option_id}
            type="button"
            className="button attention-button"
            data-decision={option.tone === "deny" ? "deny" : option.tone === "neutral" ? "neutral" : "approve"}
            title={option.description}
            disabled={pending}
            onClick={() => onDecide({ kind: "select_option", option_id: option.option_id })}
          >
            {showKeys && index < 9 && <kbd>{index + 1}</kbd>}
            {renderDescription ? (
              <span>
                <strong>{label}</strong>
                {option.description?.trim() && option.description.trim() !== label.trim() && renderDescription(option.description)}
              </span>
            ) : label}
          </button>
        );
      })}
    </div>
  );
}
