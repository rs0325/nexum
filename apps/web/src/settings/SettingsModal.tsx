import "./settings-modal.css";
import { lazy, Suspense, useEffect, useMemo, useRef, useState, type ChangeEvent, type KeyboardEvent as ReactKeyboardEvent, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import {
  BACKGROUND_IMAGE_MIME_TYPES,
  BackgroundImageError,
  removeBackgroundImage,
  resetCardOpacities,
  resetChatFontSize,
  saveBackgroundImage,
  setAssistantCardOpacity,
  setBackgroundMode,
  setBackgroundOpacity,
  setCanvasDotGrid,
  setChatFontSize,
  setPromptCardOpacity,
} from "../appearance/appearanceActions";
import {
  DEFAULT_CHAT_FONT_SIZE,
  MAX_CHAT_FONT_SIZE,
  MIN_CHAT_FONT_SIZE,
  useAppearanceSettings,
  type BackgroundMode,
  type BackgroundSlot,
} from "../appearance/appearanceStore";
import { setDefaultMessageViewMode, usePromptSettings } from "../composer/promptSettingsStore";
import { Icon, type IconName } from "../components/icons";
import { useAction } from "../components/useAction";
import { getCloseBehavior, isDesktopCloseSupported, setCloseBehavior } from "../desktop-close/desktopCloseBridge";
import type { GlossaryModalRequest } from "../glossary/glossaryStore";
import { LANGUAGES, type Language } from "../i18n";
import { formatCombo, useKeybindStore } from "../keybindings/keybindStore";
import { updateSoundSettings, useSoundSettings } from "../sound/soundSettingsStore";
import { testPlaySound, type SoundKind } from "../sound/soundSynth";
import { applyTheme, type Theme } from "../theme";
import { FailureNotice } from "../views/RemotePwaShared";
import { BackgroundPreviewControl } from "./BackgroundPreviewControl";

export type SettingsTab =
  | "general"
  | "appearance"
  | "prompt"
  | "keybindings"
  | "sound"
  | "glossary"
  | "providers"
  | "remoteAccess"
  | "peerGroup"
  | "import"
  | "close"
  | "about";

export type ComposerInputMode = "markdown_live" | "raw";

/** 用語アシストからのディープリンク要求。`term` を辞書タブの追加フォームへ事前入力する。 */
export interface SettingsGlossaryRequest {
  term: string;
  contextExcerpt?: string;
  workspaceId?: string;
  projectId?: string;
  sessionId?: string;
}

const GlossaryModal = lazy(() => import("../glossary/GlossaryModal"));
const SessionImportModal = lazy(() => import("../views/SessionImportModal"));
const AboutNoticesModal = lazy(() => import("../components/AboutNoticesModal"));
const PeerGroupSettingsPanel = lazy(() => import("./PeerGroupSettingsPanel"));
const ProviderSettingsPanel = lazy(() => import("./ProviderSettingsPanel"));

const TABS: { id: SettingsTab; label: string; icon: IconName }[] = [
  { id: "general", label: "settings.tabGeneral", icon: "settings" },
  { id: "appearance", label: "settings.tabAppearance", icon: "image" },
  { id: "prompt", label: "settings.tabPrompt", icon: "chat" },
  { id: "keybindings", label: "settings.tabKeybindings", icon: "code" },
  { id: "sound", label: "settings.tabSound", icon: "volume" },
  { id: "glossary", label: "settings.tabGlossary", icon: "book" },
  { id: "providers", label: "settings.tabProviders", icon: "zap" },
  { id: "remoteAccess", label: "settings.tabRemoteAccess", icon: "remote" },
  { id: "peerGroup", label: "settings.tabPeerGroup", icon: "server" },
  { id: "import", label: "settings.tabImport", icon: "import" },
  { id: "close", label: "settings.tabClose", icon: "winClose" },
  { id: "about", label: "settings.tabAbout", icon: "info" },
];

const MODE_LABELS: Record<BackgroundMode, string> = {
  none: "settings.bgModeNone",
  unified: "settings.bgModeUnified",
  per_view: "settings.bgModePerView",
};

const SLOT_LABELS: Record<BackgroundSlot, string> = {
  unified: "settings.bgModeUnified",
  dock: "views.dock",
  canvas: "views.canvas",
  inbox: "views.inbox",
};

const CHAT_FONT_PRESETS = [
  { px: 12, label: "settings.chatFontSmall" },
  { px: 14, label: "settings.chatFontStandard" },
  { px: 16, label: "settings.chatFontLarge" },
  { px: 18, label: "settings.chatFontXLarge" },
];

const SOUND_EVENTS: { kind: SoundKind; setting: "onComplete" | "onAttention" | "onError"; label: string }[] = [
  { kind: "complete", setting: "onComplete", label: "settings.soundOnComplete" },
  { kind: "attention", setting: "onAttention", label: "settings.soundOnAttention" },
  { kind: "error", setting: "onError", label: "settings.soundOnError" },
];

const CLOSE_BEHAVIORS: { value: DesktopCloseBehavior; label: string }[] = [
  { value: "ask", label: "settings.closeAsk" },
  { value: "tray", label: "settings.closeTray" },
  { value: "quit_app", label: "settings.closeQuitApp" },
  { value: "quit_all", label: "settings.closeQuitAll" },
];

function RadioGroup<T extends string>({
  name,
  label,
  value,
  options,
  disabled,
  onChange,
}: {
  name: string;
  label: string;
  value: T | null;
  options: { value: T; label: string }[];
  disabled?: boolean;
  onChange: (value: T) => void;
}) {
  return (
    <fieldset className="settings-group" disabled={disabled}>
      <legend>{label}</legend>
      {options.map((option) => (
        <label key={option.value} className="settings-check">
          <input
            type="radio"
            name={name}
            checked={value === option.value}
            onChange={() => onChange(option.value)}
          />
          {option.label}
        </label>
      ))}
    </fieldset>
  );
}

function BackgroundSlotEditor({ slot }: { slot: BackgroundSlot }) {
  const { t, i18n } = useTranslation();
  const ja = i18n.resolvedLanguage?.startsWith("ja");
  const settings = useAppearanceSettings().slots[slot];
  const action = useAction();
  const label = t(SLOT_LABELS[slot]);
  const percent = Math.round(settings.opacity * 100);

  const pick = (event: ChangeEvent<HTMLInputElement>) => {
    const file = event.target.files?.[0];
    event.target.value = "";
    if (file) void action.run(() => saveBackgroundImage(slot, file));
  };

  return (
    <div className="settings-slot" data-slot={slot}>
      <div className="settings-slot-head">
        <strong>{label}</strong>
        {settings.fileName && <span className="muted mono settings-slot-file">{settings.fileName}</span>}
      </div>
      <div className="settings-row">
        <label className="button settings-file">
          {t("settings.bgUpload")}
          <input
            type="file"
            accept={BACKGROUND_IMAGE_MIME_TYPES.join(",")}
            aria-label={`${label}: ${t("settings.bgUpload")}`}
            disabled={action.pending}
            onChange={pick}
          />
        </label>
        <button
          type="button"
          className="button"
          aria-label={`${label}: ${t("settings.bgClear")}`}
          disabled={action.pending || !settings.hasImage}
          onClick={() => void action.run(() => removeBackgroundImage(slot))}
        >
          {t("settings.bgClear")}
        </button>
      </div>
      <label className="settings-range">
        <span>
          {t("settings.bgOpacity")} <span className="mono">{percent}%</span>
        </span>
        <input
          type="range"
          min={0}
          max={100}
          step={1}
          aria-label={`${label}: ${t("settings.bgOpacity")}`}
          value={percent}
          onChange={(e) => setBackgroundOpacity(slot, Number(e.target.value) / 100)}
        />
      </label>
      {settings.hasImage && <BackgroundPreviewControl slot={slot} label={label} />}
      {action.failure instanceof BackgroundImageError ? (
        <p className="settings-error" role="alert">
          {t(`settings.bgError.${action.failure.code}`, {
            defaultValue:
              action.failure.code === "too_large"
                ? ja
                  ? "画像が大きすぎます（上限 15 MiB）"
                  : "Image is too large (max 15 MiB)"
                : ja
                  ? "PNG / JPEG / WebP / GIF / AVIF の画像を選択してください"
                  : "Choose a PNG / JPEG / WebP / GIF / AVIF image",
          })}
        </p>
      ) : (
        action.failure !== null && <FailureNotice failure={action.failure} />
      )}
    </div>
  );
}

function AppearanceTab() {
  const { t, i18n } = useTranslation();
  const settings = useAppearanceSettings();
  const slots: BackgroundSlot[] =
    settings.backgroundMode === "unified" ? ["unified"] : settings.backgroundMode === "per_view" ? ["dock", "canvas", "inbox"] : [];
  return (
    <>
      <ChatFontSizeGroup value={settings.chatFontSize} />
      <RadioGroup
        name="settings-bg-mode"
        label={t("settings.bgMode", { defaultValue: i18n.resolvedLanguage?.startsWith("ja") ? "背景画像" : "Background image" })}
        value={settings.backgroundMode}
        options={(Object.keys(MODE_LABELS) as BackgroundMode[]).map((value) => ({ value, label: t(MODE_LABELS[value]) }))}
        onChange={setBackgroundMode}
      />
      {slots.map((slot) => (
        <BackgroundSlotEditor key={slot} slot={slot} />
      ))}
      <label className="settings-check">
        <input type="checkbox" checked={settings.canvasDotGrid} onChange={(e) => setCanvasDotGrid(e.target.checked)} />
        {t("settings.canvasDots")}
      </label>
      <fieldset className="settings-group">
        <CardOpacityRange label={t("settings.promptCardOpacity")} value={settings.promptCardOpacity} onChange={setPromptCardOpacity} />
        <CardOpacityRange
          label={t("settings.assistantCardOpacity")}
          value={settings.assistantCardOpacity}
          onChange={setAssistantCardOpacity}
        />
        <p className="muted">{t("settings.cardOpacityHint")}</p>
        <div className="settings-row">
          <button
            type="button"
            className="button"
            disabled={settings.promptCardOpacity === 1 && settings.assistantCardOpacity === 1}
            onClick={resetCardOpacities}
          >
            {t("settings.cardOpacityReset")}
          </button>
        </div>
      </fieldset>
    </>
  );
}

function ChatFontSizeGroup({ value }: { value: number }) {
  const { t } = useTranslation();
  return (
    <fieldset className="settings-group">
      <legend>{t("settings.chatFontSize")}</legend>
      <div className="settings-font-presets">
        {CHAT_FONT_PRESETS.map(({ px, label }) => (
          <button key={px} type="button" className="button" aria-pressed={value === px} onClick={() => setChatFontSize(px)}>
            {t(label)} <span className="mono">{px}px</span>
          </button>
        ))}
      </div>
      <label className="settings-range">
        <span className="mono">{value}px</span>
        <input
          type="range"
          min={MIN_CHAT_FONT_SIZE}
          max={MAX_CHAT_FONT_SIZE}
          step={1}
          aria-label={t("settings.chatFontSize")}
          aria-valuetext={`${value}px`}
          value={value}
          onChange={(e) => setChatFontSize(Number(e.target.value))}
        />
      </label>
      <div className="settings-row">
        <button type="button" className="button" disabled={value === DEFAULT_CHAT_FONT_SIZE} onClick={resetChatFontSize}>
          {t("settings.chatFontReset")}
        </button>
      </div>
    </fieldset>
  );
}

function CardOpacityRange({ label, value, onChange }: { label: string; value: number; onChange: (opacity: number) => void }) {
  const percent = Math.round(value * 100);
  return (
    <label className="settings-range">
      <span>
        {label} <span className="mono">{percent}%</span>
      </span>
      <input
        type="range"
        min={0}
        max={100}
        step={1}
        aria-label={label}
        value={percent}
        onChange={(e) => onChange(Number(e.target.value) / 100)}
      />
    </label>
  );
}

function SoundTab() {
  const { t, i18n } = useTranslation();
  const settings = useSoundSettings();
  return (
    <>
      <label className="settings-check">
        <input type="checkbox" checked={settings.enabled} onChange={(e) => updateSoundSettings({ enabled: e.target.checked })} />
        {t("settings.soundEnabled")}
      </label>
      <fieldset className="settings-group" disabled={!settings.enabled}>
        <label className="settings-range">
          <span>
            {t("settings.soundVolume")} <span className="mono">{Math.round(settings.volume * 100)}%</span>
          </span>
          <input
            type="range"
            min={0}
            max={100}
            step={1}
            aria-label={t("settings.soundVolume")}
            value={Math.round(settings.volume * 100)}
            onChange={(e) => updateSoundSettings({ volume: Number(e.target.value) / 100 })}
          />
        </label>
        {SOUND_EVENTS.map((event) => (
          <div key={event.kind} className="settings-row">
            <label className="settings-check">
              <input
                type="checkbox"
                checked={settings[event.setting]}
                onChange={(e) => updateSoundSettings({ [event.setting]: e.target.checked })}
              />
              {t(event.label)}
            </label>
            <button
              type="button"
              className="button"
              aria-label={`${t(event.label)}: ${t("settings.soundTest")}`}
              onClick={() => testPlaySound(event.kind)}
            >
              ▶ {t("settings.soundTest")}
            </button>
          </div>
        ))}
      </fieldset>
      <RadioGroup
        name="settings-sound-timing"
        label={t("settings.soundTiming", { defaultValue: i18n.resolvedLanguage?.startsWith("ja") ? "再生タイミング" : "Playback timing" })}
        value={settings.onlyWhenUnfocused ? "background" : "always"}
        options={[
          { value: "always", label: t("settings.soundTimingAlways") },
          { value: "background", label: t("settings.soundTimingBackground") },
        ]}
        disabled={!settings.enabled}
        onChange={(value) => updateSoundSettings({ onlyWhenUnfocused: value === "background" })}
      />
    </>
  );
}

function PromptTab({
  composerInputMode,
  onComposerInputModeChange,
  onOpenKeybindings,
}: {
  composerInputMode?: ComposerInputMode;
  onComposerInputModeChange?: (mode: ComposerInputMode) => void;
  onOpenKeybindings: () => void;
}) {
  const { t } = useTranslation();
  const settings = usePromptSettings();
  const submitCombo = useKeybindStore()["composer.submit"];
  const submitLabel = submitCombo ? formatCombo(submitCombo) : t("keybindings.unbound");
  return (
    <>
      <fieldset className="settings-group">
        <legend>{t("settings.sendKeybind")}</legend>
        <div className="settings-row nx-settings-submit-keybind">
          {submitCombo ? <kbd>{submitLabel}</kbd> : <span className="muted">{submitLabel}</span>}
          <button type="button" className="button" onClick={onOpenKeybindings}>
            {t("settings.openKeybindingsButton")}
          </button>
        </div>
        <p className="nx-settings-submit-hint muted">{t("settings.promptSubmitHint", { combo: submitLabel })}</p>
      </fieldset>
      <RadioGroup
        name="settings-message-view"
        label={t("settings.defaultMessageView")}
        value={settings.defaultMessageViewMode}
        options={[
          { value: "preview", label: t("richMessage.previewMode") },
          { value: "raw", label: t("richMessage.rawMode") },
        ]}
        onChange={setDefaultMessageViewMode}
      />
      {composerInputMode !== undefined && onComposerInputModeChange && (
        <RadioGroup
          name="settings-composer-input-mode"
          label={t("settings.composerInputMode")}
          value={composerInputMode}
          options={[
            { value: "markdown_live", label: t("settings.composerInputMarkdown") },
            { value: "raw", label: t("settings.composerInputRaw") },
          ]}
          onChange={onComposerInputModeChange}
        />
      )}
    </>
  );
}

function CloseTab() {
  const { t } = useTranslation();
  const [behavior, setBehavior] = useState<DesktopCloseBehavior | null>(null);
  const [loadFailure, setLoadFailure] = useState<unknown>(null);
  const save = useAction();
  useEffect(() => {
    let cancelled = false;
    getCloseBehavior().then(
      (current) => {
        if (!cancelled) setBehavior(current);
      },
      (err: unknown) => {
        if (!cancelled) setLoadFailure(err);
      },
    );
    return () => {
      cancelled = true;
    };
  }, []);
  const change = (next: DesktopCloseBehavior) =>
    void save.run(async () => {
      setBehavior((await setCloseBehavior(next)) ?? next);
    });
  return (
    <>
      <RadioGroup
        name="settings-close-behavior"
        label={t("settings.closeBehavior")}
        value={behavior}
        options={CLOSE_BEHAVIORS.map((option) => ({ value: option.value, label: t(option.label) }))}
        disabled={behavior === null || save.pending}
        onChange={change}
      />
      {(save.failure ?? loadFailure) !== null && <FailureNotice failure={save.failure ?? loadFailure} />}
    </>
  );
}

function GeneralTab({
  theme,
  onThemeChange,
  onLanguageChange,
}: {
  theme?: Theme;
  onThemeChange?: (theme: Theme) => void;
  onLanguageChange?: (language: Language) => void;
}) {
  const { t, i18n } = useTranslation();
  const [localTheme, setLocalTheme] = useState<Theme>(() =>
    document.documentElement.dataset.theme === "light" ? "light" : "dark",
  );
  const changeTheme = (next: Theme) => {
    setLocalTheme(next);
    if (onThemeChange) onThemeChange(next);
    else applyTheme(next);
  };
  const changeLanguage = (next: Language) => {
    void i18n.changeLanguage(next);
    onLanguageChange?.(next);
  };
  return (
    <>
      <RadioGroup
        name="settings-language"
        label={t("settings.language")}
        value={LANGUAGES.find((lng) => lng === i18n.resolvedLanguage) ?? "ja"}
        options={LANGUAGES.map((value) => ({ value, label: t(`language.${value}`) }))}
        onChange={changeLanguage}
      />
      <RadioGroup
        name="settings-theme"
        label={t("settings.theme")}
        value={theme ?? localTheme}
        options={[
          { value: "dark", label: t("settings.themeDark") },
          { value: "light", label: t("settings.themeLight") },
        ]}
        onChange={changeTheme}
      />
    </>
  );
}

/** 子モーダルを設定ペインへ埋め込む。背景・見出し・枠はスコープ CSS で打ち消す。 */
function EmbeddedHost({ children }: { children: ReactNode }) {
  return (
    <div className="nx-settings-embedded-host">
      <Suspense fallback={null}>{children}</Suspense>
    </div>
  );
}

function Guide({ id, ja, en, values }: { id: string; ja: string; en: string; values?: Record<string, string> }) {
  const { t, i18n } = useTranslation();
  return (
    <p className="nx-settings-guide muted">
      {t(id, { defaultValue: i18n.resolvedLanguage?.startsWith("ja") ? ja : en, ...values })}
    </p>
  );
}

function OpenFromGuide({ entry }: { entry: string }) {
  const { t } = useTranslation();
  return <Guide id="settings.guideOpenFrom" ja="「{{entry}}」から開けます。" en={'Open it from "{{entry}}".'} values={{ entry: t(entry) }} />;
}

const noop = () => {};

export interface SettingsModalProps {
  onClose: () => void;
  initialTab?: SettingsTab;
  initialGlossaryRequest?: SettingsGlossaryRequest | null;
  theme?: Theme;
  onThemeChange?: (theme: Theme) => void;
  onLanguageChange?: (language: Language) => void;
  composerInputMode?: ComposerInputMode;
  onComposerInputModeChange?: (mode: ComposerInputMode) => void;
  renderKeybindingsTab?: () => ReactNode;
  renderGlossaryTab?: () => ReactNode;
  renderProvidersTab?: () => ReactNode;
  renderRemoteAccessTab?: () => ReactNode;
  renderPeerGroupTab?: () => ReactNode;
  renderImportTab?: () => ReactNode;
  renderAboutTab?: () => ReactNode;
  onOpenImportedSession?: (workspaceId: string, sessionId: string) => void;
  onOpenUpdater?: () => void;
}

/**
 * 一般・外観・プロンプト・キーバインド・通知音・辞書・プロバイダー・遠隔アクセス・PC グループ・引き継ぎ・閉じ方・アプリ情報を
 * 左縦タブで切り替える設定モーダル。各設定は対応するストアまたはコールバックへ即時に反映する。
 * 閉じ方のタブはデスクトップシェルのブリッジがあるときだけ表示し、無い環境で `initialTab="close"` は一般タブを開く。
 * `render*Tab` を渡したタブはその描画を優先し、未指定時は既存モーダルの埋め込みまたは案内を表示する。
 * Escape は子要素が `preventDefault()` していない場合だけモーダルを閉じる。
 */
export function SettingsModal({
  onClose,
  initialTab,
  initialGlossaryRequest,
  theme,
  onThemeChange,
  onLanguageChange,
  composerInputMode,
  onComposerInputModeChange,
  renderKeybindingsTab,
  renderGlossaryTab,
  renderProvidersTab,
  renderRemoteAccessTab,
  renderPeerGroupTab,
  renderImportTab,
  renderAboutTab,
  onOpenImportedSession,
  onOpenUpdater,
}: SettingsModalProps) {
  const { t } = useTranslation();
  const tabs = isDesktopCloseSupported() ? TABS : TABS.filter((item) => item.id !== "close");
  const [tab, setTab] = useState<SettingsTab>(() =>
    initialTab && tabs.some((item) => item.id === initialTab) ? initialTab : "general",
  );
  const tabRefs = useRef(new Map<SettingsTab, HTMLButtonElement>());
  const glossaryRequest = useMemo<GlossaryModalRequest | null>(
    () =>
      initialGlossaryRequest
        ? { tab: "custom", term: initialGlossaryRequest.term, contextExcerpt: initialGlossaryRequest.contextExcerpt }
        : null,
    [initialGlossaryRequest],
  );

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.isComposing || event.keyCode === 229) return;
      if (event.key === "Escape" && !event.defaultPrevented) onClose();
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [onClose]);

  const moveFocus = (event: ReactKeyboardEvent<HTMLElement>) => {
    const index = tabs.findIndex((item) => item.id === tab);
    const next =
      event.key === "ArrowDown" || event.key === "ArrowRight"
        ? (index + 1) % tabs.length
        : event.key === "ArrowUp" || event.key === "ArrowLeft"
          ? (index - 1 + tabs.length) % tabs.length
          : event.key === "Home"
            ? 0
            : event.key === "End"
              ? tabs.length - 1
              : null;
    if (next === null) return;
    event.preventDefault();
    setTab(tabs[next].id);
    tabRefs.current.get(tabs[next].id)?.focus();
  };

  return (
    <div className="rpwa-backdrop" data-settings-modal-root="true" onClick={onClose}>
      <section
        className="rpwa-modal nx-settings-modal"
        role="dialog"
        aria-modal="true"
        aria-label={t("settings.title")}
        onClick={(event) => event.stopPropagation()}
      >
        <header className="rpwa-modal-header">
          <h2>{t("settings.title")}</h2>
          <button type="button" className="icon-button ghost" aria-label={t("common.close")} onClick={onClose}>
            <Icon name="x" />
          </button>
        </header>
        <div className="nx-settings-body">
          <nav
            className="nx-settings-nav"
            role="tablist"
            aria-orientation="vertical"
            aria-label={t("settings.navLabel")}
            onKeyDown={moveFocus}
          >
            {tabs.map((item) => (
              <button
                key={item.id}
                ref={(node) => {
                  if (node) tabRefs.current.set(item.id, node);
                  else tabRefs.current.delete(item.id);
                }}
                type="button"
                role="tab"
                id={`settings-tab-${item.id}`}
                aria-selected={tab === item.id}
                aria-controls="settings-tabpanel"
                tabIndex={tab === item.id ? 0 : -1}
                onClick={() => setTab(item.id)}
              >
                <Icon name={item.icon} />
                <span>{t(item.label)}</span>
              </button>
            ))}
          </nav>
          <div className="nx-settings-pane" role="tabpanel" id="settings-tabpanel" aria-labelledby={`settings-tab-${tab}`}>
            {tab === "general" && <GeneralTab theme={theme} onThemeChange={onThemeChange} onLanguageChange={onLanguageChange} />}
            {tab === "appearance" && <AppearanceTab />}
            {tab === "prompt" && (
              <PromptTab
                composerInputMode={composerInputMode}
                onComposerInputModeChange={onComposerInputModeChange}
                onOpenKeybindings={() => {
                  setTab("keybindings");
                  tabRefs.current.get("keybindings")?.focus();
                }}
              />
            )}
            {tab === "keybindings" &&
              (renderKeybindingsTab ? (
                renderKeybindingsTab()
              ) : (
                <Guide id="settings.guideKeybindings" ja="キーバインドの設定パネルは準備中です。" en="The keybindings panel is coming soon." />
              ))}
            {tab === "sound" && <SoundTab />}
            {tab === "glossary" &&
              (renderGlossaryTab ? (
                renderGlossaryTab()
              ) : glossaryRequest ? (
                <EmbeddedHost>
                  <GlossaryModal request={glossaryRequest} onClose={noop} />
                </EmbeddedHost>
              ) : (
                <OpenFromGuide entry="glossary.open" />
              ))}
            {tab === "providers" &&
              (renderProvidersTab ? (
                renderProvidersTab()
              ) : (
                <Suspense fallback={null}>
                  <ProviderSettingsPanel />
                </Suspense>
              ))}
            {tab === "remoteAccess" &&
              (renderRemoteAccessTab ? renderRemoteAccessTab() : <OpenFromGuide entry="remoteSettings.open" />)}
            {tab === "peerGroup" &&
              (renderPeerGroupTab ? (
                renderPeerGroupTab()
              ) : (
                <Suspense fallback={null}>
                  <PeerGroupSettingsPanel />
                </Suspense>
              ))}
            {tab === "import" &&
              (renderImportTab ? (
                renderImportTab()
              ) : onOpenImportedSession ? (
                <EmbeddedHost>
                  <SessionImportModal onClose={noop} onOpenSession={onOpenImportedSession} />
                </EmbeddedHost>
              ) : (
                <OpenFromGuide entry="sessionImport.open" />
              ))}
            {tab === "close" && <CloseTab />}
            {tab === "about" &&
              (renderAboutTab ? (
                renderAboutTab()
              ) : (
                <EmbeddedHost>
                  <AboutNoticesModal onClose={noop} onOpenUpdater={onOpenUpdater} />
                </EmbeddedHost>
              ))}
          </div>
        </div>
      </section>
    </div>
  );
}

export default SettingsModal;
