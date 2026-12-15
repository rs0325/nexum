import { useEffect, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import {
  KEYBIND_ACTIONS,
  KEYBIND_CATEGORIES,
  type KeybindActionId,
  type KeybindPlatform,
  type KeyCombo,
  assignKeybindOverridingConflicts,
  comboFromEvent,
  detectPlatform,
  findConflicts,
  formatCombo,
  getKeybindAction,
  modifierComboFromEvent,
  requiresModifier,
  resetAllKeybinds,
  resetKeybind,
  setKeybind,
  useKeybindStore,
} from "./keybindStore";
import "./keybindings.css";

interface PendingConflict {
  id: KeybindActionId;
  combo: KeyCombo;
  conflicts: KeybindActionId[];
}

/** 全アクションのキーバインドを検索・録音・競合解消・リセットする設定パネル。 */
export default function KeybindingsSettingsPanel({ platform = detectPlatform() }: { platform?: KeybindPlatform }) {
  const { t } = useTranslation();
  const keybinds = useKeybindStore();
  const [query, setQuery] = useState("");
  const [recordingId, setRecordingId] = useState<KeybindActionId | null>(null);
  const [pending, setPending] = useState<PendingConflict | null>(null);
  const [errorId, setErrorId] = useState<KeybindActionId | null>(null);

  const actionLabel = (id: KeybindActionId) => t(`keybindings.actions.${id}`);

  useEffect(() => {
    if (!recordingId) return;
    // `canvas` スコープは修飾キーのみも割り当てられるため、押下中に最大となった修飾キーの組を離した時点で確定する。
    const modifierOnly = getKeybindAction(recordingId).scope === "canvas";
    let heldModifiers: KeyCombo | null = null;
    const assign = (combo: KeyCombo) => {
      setRecordingId(null);
      const conflicts = findConflicts(recordingId, combo);
      if (conflicts.length > 0) setPending({ id: recordingId, combo, conflicts });
      else setKeybind(recordingId, combo);
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.isComposing || event.keyCode === 229) return;
      event.preventDefault();
      event.stopPropagation();
      if (event.code === "Escape" || event.key === "Escape") {
        heldModifiers = null;
        setRecordingId(null);
        return;
      }
      const combo = comboFromEvent(event, platform, { allowEnterCombos: recordingId === "composer.submit" });
      if (!combo) {
        if (modifierOnly) heldModifiers = modifierComboFromEvent(event) ?? heldModifiers;
        return;
      }
      heldModifiers = null;
      setRecordingId(null);
      if (combo === "Escape") return;
      if (combo === "Backspace" || combo === "Delete") {
        setKeybind(recordingId, null);
        return;
      }
      if (requiresModifier(recordingId, combo)) {
        setErrorId(recordingId);
        return;
      }
      assign(combo);
    };
    const onKeyUp = (event: KeyboardEvent) => {
      if (!heldModifiers || !modifierComboFromEvent(event)) return;
      event.preventDefault();
      event.stopPropagation();
      const combo = heldModifiers;
      heldModifiers = null;
      assign(combo);
    };
    const onBlur = () => {
      heldModifiers = null;
      setRecordingId(null);
    };
    window.addEventListener("keydown", onKeyDown, { capture: true });
    window.addEventListener("keyup", onKeyUp, { capture: true });
    window.addEventListener("blur", onBlur);
    return () => {
      window.removeEventListener("keydown", onKeyDown, { capture: true });
      window.removeEventListener("keyup", onKeyUp, { capture: true });
      window.removeEventListener("blur", onBlur);
    };
  }, [recordingId, platform]);

  const startRecording = (id: KeybindActionId) => {
    setPending(null);
    setErrorId(null);
    setRecordingId(id);
  };

  const normalizedQuery = query.trim().toLowerCase();
  const visibleActions = useMemo(
    () =>
      KEYBIND_ACTIONS.filter((action) => {
        if (!normalizedQuery) return true;
        const combo = keybinds[action.id];
        return [t(`keybindings.actions.${action.id}`), action.id, combo ? formatCombo(combo, platform) : ""].some((text) =>
          text.toLowerCase().includes(normalizedQuery),
        );
      }),
    [keybinds, normalizedQuery, platform, t],
  );

  const onResetAll = () => {
    if (!window.confirm(t("keybindings.resetAllConfirm"))) return;
    setPending(null);
    setErrorId(null);
    setRecordingId(null);
    resetAllKeybinds();
  };

  return (
    <section className="keybindings-panel" data-keybindings-panel-root="true" aria-label={t("keybindings.title")}>
      <div className="kb-toolbar">
        <input
          type="search"
          className="kb-search"
          value={query}
          placeholder={t("keybindings.searchPlaceholder")}
          aria-label={t("keybindings.searchPlaceholder")}
          onChange={(event) => setQuery(event.target.value)}
        />
        <button type="button" className="button" onClick={onResetAll}>
          {t("keybindings.resetAll")}
        </button>
      </div>

      {recordingId && (
        <p className="kb-hint" role="status">
          {t("keybindings.recordingHint")}
          {recordingId === "composer.submit" && ` ${t("keybindings.enterAllowedHint")}`}
        </p>
      )}

      {pending && (
        <div className="kb-conflict" role="alert">
          <span>
            {t("keybindings.conflictTitle", {
              combo: formatCombo(pending.combo, platform),
              action: pending.conflicts.map(actionLabel).join(" / "),
            })}
          </span>
          <div className="kb-conflict-actions">
            <button
              type="button"
              className="button primary"
              onClick={() => {
                assignKeybindOverridingConflicts(pending.id, pending.combo);
                setPending(null);
              }}
            >
              {t("keybindings.conflictOverride")}
            </button>
            <button type="button" className="button" onClick={() => setPending(null)}>
              {t("keybindings.conflictCancel")}
            </button>
          </div>
        </div>
      )}

      {visibleActions.length === 0 && <p className="muted kb-empty">{t("keybindings.empty")}</p>}

      {KEYBIND_CATEGORIES.map((category) => {
        const actions = visibleActions.filter((action) => action.category === category);
        if (actions.length === 0) return null;
        return (
          <div key={category} className="kb-category">
            <h3>{t(`keybindings.category.${category}`)}</h3>
            <ul className="kb-list">
              {actions.map((action) => {
                const combo = keybinds[action.id];
                const recording = recordingId === action.id;
                return (
                  <li key={action.id} className="kb-row" data-action-id={action.id} data-conflict={pending?.id === action.id || undefined}>
                    <div className="kb-label">
                      <span>{actionLabel(action.id)}</span>
                      <span className="kb-scope">
                        {action.scope === "canvas" ? t("views.canvas") : t(`keybindings.scope.${action.scope}`)}
                      </span>
                      {errorId === action.id && (
                        <span className="kb-error" role="alert">
                          {t("keybindings.modifierRequired")}
                        </span>
                      )}
                    </div>
                    <button
                      type="button"
                      className="kb-record"
                      aria-pressed={recording}
                      aria-label={`${actionLabel(action.id)}: ${combo ? formatCombo(combo, platform) : t("keybindings.unbound")}`}
                      onClick={() => (recording ? setRecordingId(null) : startRecording(action.id))}
                    >
                      {recording ? (
                        t("keybindings.record")
                      ) : combo ? (
                        <kbd>{formatCombo(combo, platform)}</kbd>
                      ) : (
                        <span className="muted">{t("keybindings.unbound")}</span>
                      )}
                    </button>
                    <button type="button" className="button" disabled={combo === null} onClick={() => setKeybind(action.id, null)}>
                      {t("keybindings.clear")}
                    </button>
                    <button
                      type="button"
                      className="button"
                      disabled={combo === action.defaultCombo}
                      onClick={() => resetKeybind(action.id)}
                    >
                      {t("keybindings.reset")}
                    </button>
                  </li>
                );
              })}
            </ul>
          </div>
        );
      })}
    </section>
  );
}
