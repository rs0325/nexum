import "./settings-modal.css";
import { useEffect, useState, type ChangeEvent } from "react";
import { useTranslation } from "react-i18next";
import {
  BACKGROUND_IMAGE_MIME_TYPES,
  BackgroundImageError,
  removeBackgroundImage,
  saveBackgroundImage,
  setBackgroundMode,
  setBackgroundOpacity,
  setCanvasDotGrid,
  useAppearanceSettings,
  type BackgroundMode,
  type BackgroundSlot,
} from "../appearance/appearanceStore";
import { setDefaultMessageViewMode, setPromptSendKeybind, usePromptSettings } from "../composer/promptSettingsStore";
import { useAction } from "../components/useAction";
import { getCloseBehavior, isDesktopCloseSupported, setCloseBehavior } from "../desktop-close/desktopCloseBridge";
import { updateSoundSettings, useSoundSettings } from "../sound/soundSettingsStore";
import { testPlaySound, type SoundKind } from "../sound/soundSynth";
import { FailureNotice, Modal } from "../views/RemotePwaShared";

type SettingsTab = "appearance" | "sound" | "prompt" | "close";

const TAB_LABELS: Record<SettingsTab, string> = {
  appearance: "settings.tabAppearance",
  sound: "settings.tabSound",
  prompt: "settings.tabPrompt",
  close: "settings.tabClose",
};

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
    </>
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

function PromptTab() {
  const { t } = useTranslation();
  const settings = usePromptSettings();
  return (
    <>
      <RadioGroup
        name="settings-send-keybind"
        label={t("settings.sendKeybind")}
        value={settings.sendKeybind}
        options={[
          { value: "enter", label: t("settings.sendKeybindEnter") },
          { value: "mod_enter", label: t("settings.sendKeybindModEnter") },
        ]}
        onChange={setPromptSendKeybind}
      />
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

/**
 * 外観・通知音・プロンプト操作・閉じ方の設定をまとめたモーダル。設定は各ストアへ即時に反映する。
 * 閉じ方のタブはデスクトップシェルのブリッジがあるときだけ表示する。
 */
export default function SettingsModal({ onClose }: { onClose: () => void }) {
  const { t } = useTranslation();
  const [tab, setTab] = useState<SettingsTab>("appearance");
  const tabs: SettingsTab[] = isDesktopCloseSupported() ? ["appearance", "sound", "prompt", "close"] : ["appearance", "sound", "prompt"];
  return (
    <Modal title={t("settings.title")} onClose={onClose}>
      <div className="settings-modal" data-settings-modal-root="">
        <nav className="settings-nav" role="tablist" aria-orientation="vertical" aria-label={t("settings.title")}>
          {tabs.map((id) => (
            <button
              key={id}
              type="button"
              role="tab"
              id={`settings-tab-${id}`}
              aria-selected={tab === id}
              aria-controls="settings-tabpanel"
              onClick={() => setTab(id)}
            >
              {t(TAB_LABELS[id])}
            </button>
          ))}
        </nav>
        <div className="settings-pane" role="tabpanel" id="settings-tabpanel" aria-labelledby={`settings-tab-${tab}`}>
          {tab === "appearance" && <AppearanceTab />}
          {tab === "sound" && <SoundTab />}
          {tab === "prompt" && <PromptTab />}
          {tab === "close" && <CloseTab />}
        </div>
      </div>
    </Modal>
  );
}
