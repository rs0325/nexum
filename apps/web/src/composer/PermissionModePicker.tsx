import type { PermissionMode } from "@nexum/rpc-types";
import { useEffect, useId, useLayoutEffect, useRef, useState, type FocusEvent } from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import "./composer.css";

export const PERMISSION_MODES: readonly PermissionMode[] = ["approval_required", "auto_edit", "auto", "full_access", "plan"];

export interface PermissionModePickerProps {
  value: PermissionMode;
  onChange: (mode: PermissionMode) => void;
  disabled?: boolean;
}

const POPOVER_PREFERRED_WIDTH = 280;

/** セッションのアクセス権（5 段階）を選ぶコンパクトなポップオーバー。外側クリック・Escape・Tab 離脱で閉じる。 */
export function PermissionModePicker({ value, onChange, disabled = false }: PermissionModePickerProps) {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);
  const [alignRight, setAlignRight] = useState(false);
  const containerRef = useRef<HTMLDivElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const listboxId = useId();

  useEffect(() => {
    if (disabled) setOpen(false);
  }, [disabled]);

  useLayoutEffect(() => {
    if (!open || !containerRef.current) return;
    const rect = containerRef.current.getBoundingClientRect();
    const boundary = containerRef.current.closest<HTMLElement>(".agent-panel, .nx-split-pane");
    const rightEdge = boundary ? boundary.getBoundingClientRect().right : window.innerWidth;
    const leftEdge = boundary ? boundary.getBoundingClientRect().left : 0;
    const fitsRight = rect.left + POPOVER_PREFERRED_WIDTH <= rightEdge - 8;
    const fitsLeft = rect.right - POPOVER_PREFERRED_WIDTH >= leftEdge + 8;
    setAlignRight(!fitsRight && (fitsLeft || rect.right - leftEdge > rightEdge - rect.left));
  }, [open]);

  useEffect(() => {
    if (!open) return;
    const target =
      containerRef.current?.querySelector<HTMLElement>('[role="option"][aria-selected="true"]') ??
      containerRef.current?.querySelector<HTMLElement>('[role="option"]');
    target?.focus();
    const handleMouseDown = (event: MouseEvent) => {
      if (!containerRef.current?.contains(event.target as Node)) setOpen(false);
    };
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.isComposing || event.key !== "Escape") return;
      event.preventDefault();
      setOpen(false);
      triggerRef.current?.focus();
    };
    document.addEventListener("mousedown", handleMouseDown);
    document.addEventListener("keydown", handleKeyDown);
    return () => {
      document.removeEventListener("mousedown", handleMouseDown);
      document.removeEventListener("keydown", handleKeyDown);
    };
  }, [open]);

  const select = (mode: PermissionMode, returnFocus = false) => {
    setOpen(false);
    if (returnFocus) triggerRef.current?.focus();
    if (mode !== value) onChange(mode);
  };

  const handleBlur = (event: FocusEvent<HTMLDivElement>) => {
    if (!open) return;
    const next = event.relatedTarget as Node | null;
    if (next && containerRef.current?.contains(next)) return;
    setOpen(false);
  };

  return (
    <div ref={containerRef} className="nx-permission-picker" data-mode={value} onBlur={handleBlur}>
      <button
        ref={triggerRef}
        type="button"
        className="nx-permission-picker-trigger"
        disabled={disabled}
        aria-haspopup="listbox"
        aria-expanded={open}
        aria-controls={open ? listboxId : undefined}
        aria-label={`${t("permissionMode.label")}: ${t(`permissionMode.${value}`)}`}
        title={t(`permissionMode.${value}_desc`)}
        onClick={() => setOpen((prev) => !prev)}
      >
        <span className="nx-permission-dot" aria-hidden="true" />
        <span className="nx-permission-picker-label">{t(`permissionMode.${value}`)}</span>
        <Icon name={open ? "chevronUp" : "chevronDown"} />
      </button>
      {open && (
        <div
          id={listboxId}
          className="nx-permission-picker-popover"
          data-align={alignRight ? "right" : "left"}
          role="listbox"
          aria-label={t("permissionMode.label")}
        >
          {PERMISSION_MODES.map((mode) => (
            <div
              key={mode}
              role="option"
              tabIndex={-1}
              aria-selected={mode === value}
              className="nx-permission-option"
              data-mode={mode}
              onClick={() => select(mode, true)}
              onKeyDown={(event) => {
                if (event.key === "Enter" || event.key === " ") {
                  event.preventDefault();
                  select(mode, true);
                } else if (event.key === "ArrowDown" || event.key === "ArrowUp") {
                  event.preventDefault();
                  const sibling =
                    event.key === "ArrowDown" ? event.currentTarget.nextElementSibling : event.currentTarget.previousElementSibling;
                  (sibling as HTMLElement | null)?.focus();
                }
              }}
            >
              <span className="nx-permission-option-head">
                <span className="nx-permission-dot" aria-hidden="true" />
                <span className="nx-permission-option-label">{t(`permissionMode.${mode}`)}</span>
                {mode === value && <Icon name="check" />}
              </span>
              <span className="nx-permission-option-desc">{t(`permissionMode.${mode}_desc`)}</span>
              {mode === "full_access" && <span className="nx-permission-option-warn">{t("permissionMode.full_access_warn")}</span>}
            </div>
          ))}
        </div>
      )}
    </div>
  );
}
