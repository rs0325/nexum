import { useEffect, useMemo, useRef, useState, type FormEvent } from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import { ModelIcon, resolveModelBrand } from "../components/ModelIcon";
import { formatModelDisplayName } from "../model-meta/modelMeta";
import "./composer.css";

export type ReasoningLevel = "default" | "low" | "medium" | "high" | "extra";

export interface ModelPickerOption {
  id: string;
  displayName: string;
  providerId: string;
  providerName?: string;
  driverId?: string;
  favorite?: boolean;
  supportsReasoning?: boolean;
}

export interface ModelPickerPopoverProps {
  options: ModelPickerOption[];
  selectedModelId?: string;
  /** 指定時、同じモデル ID が複数ドライバーにあれば一致するドライバーの候補を選択中として扱う。 */
  selectedDriverId?: string;
  /** 指定時、同じドライバー内で同じモデル ID を複数プロバイダーが提供していれば一致するプロバイダーの候補を選択中として扱う。 */
  selectedProviderId?: string;
  selectedReasoning?: ReasoningLevel;
  /** 候補から選んだ場合は `option` に選択候補（ドライバー・プロバイダー）を渡す。 */
  onSelectModel: (modelId: string, option?: ModelPickerOption) => void;
  onSelectReasoning?: (level: ReasoningLevel) => void;
  disabled?: boolean;
  defaultOpen?: boolean;
  /** 選択中モデルが候補外のとき、トリガーのアイコン判定に使うドライバー ID。 */
  fallbackDriverId?: string;
  /** モデル未選択時にトリガーのアイコン判定へ使う解決済み既定モデル ID。 */
  fallbackModelId?: string;
  /** モデル未選択時にトリガーのアイコン判定へ使う解決済み既定プロバイダー ID。 */
  fallbackProviderId?: string;
  /** 指定時、利用可能なモデルが 0 件ならプロバイダー設定を開く導線を出す。 */
  onOpenProviderSettings?: () => void;
  /** モデル未選択時にトリガーへ表示するラベル（例: ドライバーの既定モデル）。 */
  fallbackModelLabel?: string;
  /** 推論レベル `default` が実際に解決される具体レベルの表示（例: `Medium`）。 */
  defaultReasoningLabel?: string;
  /** 無効時にトリガーのツールチップへ示す理由。 */
  disabledTitle?: string;
}

const REASONING_LEVELS: Array<{ value: ReasoningLevel; label: string; hint: string }> = [
  { value: "default", label: "Default", hint: "既定" },
  { value: "low", label: "Low", hint: "高速・軽量" },
  { value: "medium", label: "Medium", hint: "標準バランス" },
  { value: "high", label: "High", hint: "深い推論" },
  { value: "extra", label: "Extra", hint: "最大推論" },
];

type ProviderTabId = "all" | "favorites" | string;

const optionKey = (opt: ModelPickerOption) => `${opt.driverId ?? ""}::${opt.providerId}::${opt.id}`;

/**
 * 3 列構成（左：プロバイダアイコンレール / 中央：検索＆モデル一覧 / 右：推論レベル）の
 * モデルピッカーポップオーバー。プロバイダーが 1 つでお気に入りもなければレールを省いて 2 列にする。
 */
export function ModelPickerPopover({
  options,
  selectedModelId,
  selectedDriverId,
  selectedProviderId,
  selectedReasoning = "default",
  onSelectModel,
  onSelectReasoning,
  disabled = false,
  defaultOpen = false,
  fallbackDriverId,
  fallbackModelId,
  fallbackProviderId,
  onOpenProviderSettings,
  fallbackModelLabel,
  defaultReasoningLabel,
  disabledTitle,
}: ModelPickerPopoverProps) {
  const { t } = useTranslation();
  const [open, setOpen] = useState(defaultOpen);
  const [selectedProvider, setActiveProvider] = useState<ProviderTabId>("all");
  const [searchQuery, setSearchQuery] = useState("");
  const [customModelId, setCustomModelId] = useState("");
  const containerRef = useRef<HTMLDivElement>(null);
  const searchInputRef = useRef<HTMLInputElement>(null);

  // 別ドライバーの同名モデルへ誤って帰属させないよう、ドライバー不一致時はドライバー未指定の候補だけを代替にする。
  const selectedOption = useMemo(
    () =>
      options.find(
        (opt) =>
          opt.id === selectedModelId &&
          (!selectedDriverId || opt.driverId === selectedDriverId) &&
          (!selectedProviderId || opt.providerId === selectedProviderId),
      ) ?? (selectedDriverId ? options.find((opt) => opt.id === selectedModelId && !opt.driverId) : undefined),
    [options, selectedModelId, selectedDriverId, selectedProviderId],
  );

  const hasFavorites = useMemo(() => options.some((opt) => opt.favorite), [options]);

  const providers = useMemo(() => {
    const map = new Map<string, { id: string; label: string; driverId?: string }>();
    for (const opt of options) {
      if (!map.has(opt.providerId)) {
        map.set(opt.providerId, {
          id: opt.providerId,
          label: opt.providerName ?? opt.providerId,
          driverId: opt.driverId,
        });
      }
    }
    return Array.from(map.values());
  }, [options]);

  // 候補の絞り込みで選択中のタブが消えたら「すべて」へ戻す。
  const activeProvider =
    selectedProvider === "all" ||
    (selectedProvider === "favorites" ? hasFavorites : providers.some((p) => p.id === selectedProvider))
      ? selectedProvider
      : "all";
  const showRail = providers.length > 1 || hasFavorites;
  const showProviderBadge = (activeProvider === "all" || activeProvider === "favorites") && providers.length > 1;

  const filteredModels = useMemo(() => {
    const query = searchQuery.trim().toLowerCase();
    return options.filter((opt) => {
      if (activeProvider === "favorites" && !opt.favorite) return false;
      if (activeProvider !== "all" && activeProvider !== "favorites" && opt.providerId !== activeProvider) {
        return false;
      }
      if (!query) return true;
      const haystack = `${opt.displayName} ${opt.id} ${opt.providerId} ${opt.providerName ?? ""}`.toLowerCase();
      return haystack.includes(query);
    });
  }, [options, activeProvider, searchQuery]);

  useEffect(() => {
    if (disabled) {
      setOpen(false);
    }
  }, [disabled]);

  useEffect(() => {
    if (open) {
      searchInputRef.current?.focus();
    }
  }, [open]);

  useEffect(() => {
    if (!open) return;

    const handleMouseDown = (event: MouseEvent) => {
      if (containerRef.current && !containerRef.current.contains(event.target as Node)) {
        setOpen(false);
      }
    };

    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.isComposing) return;
      const eventTarget = event.target as HTMLElement | null;
      if (eventTarget && containerRef.current && !containerRef.current.contains(eventTarget)) {
        return;
      }
      if (event.key === "Escape") {
        event.preventDefault();
        setOpen(false);
        return;
      }
      if (
        (event.ctrlKey || event.metaKey) &&
        !event.altKey &&
        !event.shiftKey &&
        event.key >= "1" &&
        event.key <= "8"
      ) {
        const tagName = eventTarget?.tagName?.toUpperCase();
        if (tagName === "INPUT" || tagName === "TEXTAREA" || eventTarget?.isContentEditable) {
          return;
        }
        const index = Number.parseInt(event.key, 10) - 1;
        const target = filteredModels[index];
        if (target) {
          event.preventDefault();
          onSelectModel(target.id, target);
          setOpen(false);
        }
      }
    };

    document.addEventListener("mousedown", handleMouseDown);
    document.addEventListener("keydown", handleKeyDown);
    return () => {
      document.removeEventListener("mousedown", handleMouseDown);
      document.removeEventListener("keydown", handleKeyDown);
    };
  }, [open, filteredModels, onSelectModel]);

  const handleApplyCustomModel = (event: FormEvent) => {
    event.preventDefault();
    const trimmed = customModelId.trim();
    if (!trimmed) return;
    const activeProv = providers.find((p) => p.id === activeProvider);
    if (activeProv) {
      onSelectModel(trimmed, {
        id: trimmed,
        displayName: trimmed,
        providerId: activeProv.id,
        providerName: activeProv.label,
        driverId: activeProv.driverId,
      });
    } else {
      onSelectModel(trimmed);
    }
    setCustomModelId("");
    setOpen(false);
  };

  const trimmedSelectedModelId = selectedModelId?.trim();
  const formattedSelectedModel = trimmedSelectedModelId ? formatModelDisplayName(trimmedSelectedModelId) : "";
  const triggerLabel =
    selectedOption?.displayName ?? (formattedSelectedModel || fallbackModelLabel || t("composer.modelSelect"));
  const reasoningLabel =
    (selectedReasoning === "default" && defaultReasoningLabel) ||
    (REASONING_LEVELS.find((level) => level.value === selectedReasoning)?.label ?? selectedReasoning);
  const triggerTitle =
    disabled && disabledTitle ? disabledTitle : `${triggerLabel} · ${t("composer.reasoningEffort")}: ${reasoningLabel}`;
  const triggerDriverId = selectedOption?.driverId ?? fallbackDriverId;
  const triggerModelId = selectedModelId ?? fallbackModelId;
  const triggerProviderId = selectedOption?.providerId ?? fallbackProviderId;
  const triggerBrand = resolveModelBrand({
    model: triggerModelId,
    provider: triggerProviderId,
    driverId: triggerDriverId,
  });

  return (
    <div ref={containerRef} className="nx-model-picker" data-model-picker="true">
      <button
        type="button"
        className="nx-model-picker-trigger"
        disabled={disabled}
        aria-haspopup="dialog"
        aria-expanded={open}
        title={triggerTitle}
        onClick={() => setOpen((prev) => !prev)}
      >
        <ModelIcon
          model={triggerModelId}
          provider={triggerProviderId ?? triggerBrand}
          driverId={triggerDriverId}
          size={16}
        />
        <span className="nx-model-picker-label">{triggerLabel}</span>
        <span
          className={
            selectedReasoning === "default" ? "nx-model-picker-reasoning-pill is-default" : "nx-model-picker-reasoning-pill"
          }
          data-reasoning={selectedReasoning}
        >
          {reasoningLabel}
        </span>
        <Icon name={open ? "chevronUp" : "chevronDown"} />
      </button>

      {open && (
        <div
          className={showRail ? "nx-model-picker-popover" : "nx-model-picker-popover is-compact"}
          role="dialog"
          aria-label={t("composer.modelSelect")}
        >
          {/* 左列：プロバイダアイコンレール */}
          {showRail && (
            <div className="nx-mp-rail" role="tablist" aria-label="プロバイダ">
              <button
                type="button"
                role="tab"
                aria-selected={activeProvider === "all"}
                className={activeProvider === "all" ? "nx-mp-rail-btn is-active" : "nx-mp-rail-btn"}
                onClick={() => setActiveProvider("all")}
                title="すべて"
              >
                <span className="nx-mp-rail-all">ALL</span>
              </button>
              {hasFavorites && (
                <button
                  type="button"
                  role="tab"
                  aria-selected={activeProvider === "favorites"}
                  className={activeProvider === "favorites" ? "nx-mp-rail-btn is-active" : "nx-mp-rail-btn"}
                  onClick={() => setActiveProvider("favorites")}
                  title="お気に入り"
                >
                  <span aria-hidden="true">★</span>
                </button>
              )}
              {providers.map((provider) => (
                <button
                  key={provider.id}
                  type="button"
                  role="tab"
                  aria-selected={activeProvider === provider.id}
                  className={activeProvider === provider.id ? "nx-mp-rail-btn is-active" : "nx-mp-rail-btn"}
                  onClick={() => setActiveProvider(provider.id)}
                  title={provider.label}
                  aria-label={provider.label}
                >
                  <ModelIcon provider={provider.id} driverId={provider.driverId} size={18} />
                </button>
              ))}
            </div>
          )}

          {/* 中央列：検索入力＋モデル一覧＋カスタムモデル ID 入力 */}
          <div className="nx-mp-models">
            <div className="nx-mp-search-wrap">
              <Icon name="search" />
              <input
                ref={searchInputRef}
                type="search"
                className="nx-mp-search-input"
                placeholder="モデルを検索..."
                aria-label="モデルを検索"
                value={searchQuery}
                onChange={(event) => setSearchQuery(event.target.value)}
              />
            </div>

            <div className="nx-mp-model-list" role="listbox" aria-label={t("composer.modelSelect")}>
              {options.length === 0 ? (
                <div className="nx-mp-empty muted">
                  <p>{t("modelPicker.noUsableModels")}</p>
                  {onOpenProviderSettings && (
                    <button
                      type="button"
                      className="nx-mp-custom-btn"
                      onClick={() => {
                        setOpen(false);
                        onOpenProviderSettings();
                      }}
                    >
                      {t("modelPicker.openProviderSettings")}
                    </button>
                  )}
                </div>
              ) : filteredModels.length === 0 ? (
                <p className="nx-mp-empty muted">一致するモデルがありません</p>
              ) : (
                filteredModels.map((opt, idx) => {
                  const isSelected = opt === selectedOption;
                  return (
                    <button
                      key={optionKey(opt)}
                      type="button"
                      role="option"
                      aria-selected={isSelected}
                      className={isSelected ? "nx-mp-model-item is-selected" : "nx-mp-model-item"}
                      onClick={() => {
                        onSelectModel(opt.id, opt);
                        setOpen(false);
                      }}
                    >
                      <ModelIcon
                        model={opt.id}
                        provider={opt.providerId}
                        driverId={opt.driverId}
                        size={16}
                      />
                      <span className="nx-mp-model-name">{opt.displayName}</span>
                      {showProviderBadge && (
                        <span className="nx-mp-provider-badge">{opt.providerName ?? opt.providerId}</span>
                      )}
                      {idx < 8 && (
                        <span className="nx-mp-shortcut mono">Ctrl+{idx + 1}</span>
                      )}
                      {isSelected && (
                        <span className="nx-mp-check">
                          <Icon name="check" />
                        </span>
                      )}
                    </button>
                  );
                })
              )}
            </div>

            <form className="nx-mp-custom-form" onSubmit={handleApplyCustomModel}>
              <input
                type="text"
                className="nx-mp-custom-input mono"
                placeholder="カスタムモデル ID..."
                aria-label="カスタムモデル ID"
                value={customModelId}
                onChange={(event) => setCustomModelId(event.target.value)}
              />
              <button
                type="submit"
                className="nx-mp-custom-btn"
                disabled={customModelId.trim().length === 0}
              >
                適用
              </button>
            </form>
          </div>

          {/* 右列：思考/推論レベル */}
          <div className="nx-mp-reasoning" role="radiogroup" aria-label={t("composer.reasoningEffort")}>
            <div className="nx-mp-section-title">{t("composer.reasoningEffort")}</div>
            {REASONING_LEVELS.map((level) => {
              const checked = selectedReasoning === level.value;
              return (
                <button
                  key={level.value}
                  type="button"
                  role="radio"
                  aria-checked={checked}
                  className={checked ? "nx-mp-reasoning-item is-selected" : "nx-mp-reasoning-item"}
                  onClick={() => onSelectReasoning?.(level.value)}
                >
                  <span className="nx-mp-reasoning-label">
                    {level.value === "default" && defaultReasoningLabel
                      ? `${level.label} (${defaultReasoningLabel})`
                      : level.label}
                  </span>
                  <span className="nx-mp-reasoning-hint muted">{level.hint}</span>
                </button>
              );
            })}
          </div>
        </div>
      )}
    </div>
  );
}
