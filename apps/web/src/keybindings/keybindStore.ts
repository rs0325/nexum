import { useSyncExternalStore } from "react";
import brand from "virtual:nexum-brand";
import { getPromptSettings, setPromptSendKeybind } from "../composer/promptSettingsStore";

export type KeybindCategory = "navigation" | "sessionSplit" | "search" | "modals" | "editor" | "attention";
export type KeybindScope = "global" | "nonInput" | "split" | "fileViewer" | "composer" | "attention" | "canvas";
export type KeybindPlatform = "mac" | "other";

/**
 * 正規化済みキー組み合わせ。修飾子を `Mod` / `Ctrl` / `Meta` / `Alt` / `Shift` の順に並べ、
 * 末尾に `KeyboardEvent.code`（物理キー）を `+` で連結する（例: `Mod+Shift+Backslash`）。
 * `Mod` は macOS では `⌘`、それ以外では `Ctrl` を表す。
 * `canvas` スコープだけは物理キーを省いた修飾キーのみの組み合わせ（例: `Ctrl`, `Alt+Shift`）も取る。
 */
export type KeyCombo = string;

export const KEYBIND_ACTIONS = [
  { id: "view.sessions", category: "navigation", scope: "nonInput", defaultCombo: "Alt+Digit1" },
  { id: "view.canvas", category: "navigation", scope: "nonInput", defaultCombo: "Alt+Digit2" },
  { id: "view.inbox", category: "navigation", scope: "nonInput", defaultCombo: "Alt+Digit3" },
  { id: "pane.toggleLeft", category: "navigation", scope: "nonInput", defaultCombo: "Mod+KeyB" },
  { id: "pane.toggleRight", category: "navigation", scope: "nonInput", defaultCombo: "Mod+Alt+KeyB" },
  { id: "app.reload", category: "navigation", scope: "global", defaultCombo: "Mod+KeyR" },
  { id: "session.new", category: "sessionSplit", scope: "nonInput", defaultCombo: "Mod+KeyN" },
  { id: "pane.splitRight", category: "sessionSplit", scope: "global", defaultCombo: "Mod+Backslash" },
  { id: "pane.splitDown", category: "sessionSplit", scope: "global", defaultCombo: "Mod+Shift+Backslash" },
  { id: "pane.closeActive", category: "sessionSplit", scope: "split", defaultCombo: "Mod+KeyW" },
  { id: "search.focusSidebar", category: "search", scope: "global", defaultCombo: "Mod+KeyK" },
  { id: "search.focusMessages", category: "search", scope: "global", defaultCombo: "Mod+Shift+KeyF" },
  { id: "modal.settings", category: "modals", scope: "global", defaultCombo: "Mod+Comma" },
  { id: "modal.harness", category: "modals", scope: "global", defaultCombo: "Mod+Shift+KeyH" },
  { id: "modal.usage", category: "modals", scope: "global", defaultCombo: "Mod+Shift+KeyU" },
  { id: "modal.github", category: "modals", scope: "global", defaultCombo: "Mod+Shift+KeyG" },
  { id: "modal.remoteTools", category: "modals", scope: "global", defaultCombo: "Mod+Shift+KeyL" },
  { id: "modal.resources", category: "modals", scope: "global", defaultCombo: "Mod+Shift+KeyR" },
  { id: "composer.submit", category: "editor", scope: "composer", defaultCombo: "Enter" },
  { id: "fileViewer.openExternal", category: "editor", scope: "fileViewer", defaultCombo: "Mod+KeyO" },
  { id: "composer.toggleMarkdown", category: "editor", scope: "composer", defaultCombo: "Mod+Shift+KeyM" },
  { id: "attention.approve", category: "attention", scope: "attention", defaultCombo: "KeyY" },
  { id: "attention.deny", category: "attention", scope: "attention", defaultCombo: "KeyN" },
  { id: "canvas.dragConnected", category: "navigation", scope: "canvas", defaultCombo: "Ctrl" },
] as const satisfies readonly {
  id: string;
  category: KeybindCategory;
  scope: KeybindScope;
  defaultCombo: KeyCombo;
}[];

export type KeybindAction = (typeof KEYBIND_ACTIONS)[number];
export type KeybindActionId = KeybindAction["id"];
export type KeybindMap = Readonly<Record<KeybindActionId, KeyCombo | null>>;

export const KEYBIND_CATEGORIES: readonly KeybindCategory[] = [
  "navigation",
  "sessionSplit",
  "search",
  "modals",
  "editor",
  "attention",
];

/** 同時に有効になり得るスコープの組。`global` はすべてのスコープと重なる。 */
const OVERLAPPING_SCOPES: Readonly<Record<KeybindScope, readonly KeybindScope[]>> = {
  global: ["global", "nonInput", "split", "fileViewer", "composer", "attention"],
  nonInput: ["global", "nonInput", "split", "attention"],
  split: ["global", "nonInput", "split", "attention"],
  attention: ["global", "nonInput", "split", "attention"],
  fileViewer: ["global", "fileViewer"],
  composer: ["global", "composer"],
  // ドラッグ中に押し続ける修飾キーとして判定し、キー押下で発火する他スコープとは衝突しない。
  canvas: ["canvas"],
};

/** 文字入力と同時に有効なため、修飾キーなしの単一キーを割り当てられないスコープ。 */
const TYPING_SCOPES: ReadonlySet<KeybindScope> = new Set(["global", "composer"]);

const MODIFIER_KEYS = new Set(["Control", "Shift", "Alt", "Meta", "AltGraph", "OS"]);
const COMBO_PATTERN = /^(?:(?:Mod|Ctrl|Meta|Alt|Shift)\+)*[A-Za-z0-9]+$/;
const COMBO_MODIFIERS = new Set(["Mod", "Ctrl", "Meta", "Alt", "Shift"]);

const KEY_LABELS: Readonly<Record<string, string>> = {
  Backslash: "\\",
  Slash: "/",
  Comma: ",",
  Period: ".",
  Semicolon: ";",
  Quote: "'",
  Backquote: "`",
  BracketLeft: "[",
  BracketRight: "]",
  Minus: "-",
  Equal: "=",
  ArrowUp: "↑",
  ArrowDown: "↓",
  ArrowLeft: "←",
  ArrowRight: "→",
  IntlYen: "¥",
  IntlRo: "\\",
};

const MAC_MODIFIER_LABELS: Readonly<Record<string, string>> = { Mod: "⌘", Ctrl: "⌃", Alt: "⌥", Shift: "⇧", Meta: "⌘" };
const OTHER_MODIFIER_LABELS: Readonly<Record<string, string>> = { Mod: "Ctrl", Ctrl: "Ctrl", Alt: "Alt", Shift: "Shift", Meta: "Win" };

const STORAGE_KEY = `${brand.cliName}.keybindings.v1`;
const ACTION_BY_ID = new Map<string, KeybindAction>(KEYBIND_ACTIONS.map((action) => [action.id, action]));
const DEFAULT_KEYBINDS = Object.fromEntries(
  KEYBIND_ACTIONS.map((action) => [action.id, action.defaultCombo]),
) as KeybindMap;

export function detectPlatform(): KeybindPlatform {
  if (typeof navigator === "undefined") return "other";
  return /Mac|iPhone|iPad/i.test(navigator.platform || navigator.userAgent) ? "mac" : "other";
}

export function getKeybindAction(id: KeybindActionId): KeybindAction {
  return ACTION_BY_ID.get(id) as KeybindAction;
}

type KeyEventLike = Pick<KeyboardEvent, "key" | "code" | "ctrlKey" | "metaKey" | "altKey" | "shiftKey" | "isComposing" | "keyCode">;

/** Enter 単体や修飾キー＋Enter を送信操作として扱うアクション。 */
const SUBMIT_ACTION_ID = "composer.submit";

export interface ComboFromEventOptions {
  /** `true` のとき `NumpadEnter` を `Enter` へ正規化する（`composer.submit` の録音・判定用）。 */
  allowEnterCombos?: boolean;
}

/**
 * キーボードイベントを {@link KeyCombo} へ正規化する。
 * 修飾キー単体の押下中と IME 変換中（`isComposing` / `keyCode === 229`）は確定させず `null` を返す。
 */
export function comboFromEvent(
  event: KeyEventLike,
  platform: KeybindPlatform = detectPlatform(),
  { allowEnterCombos = false }: ComboFromEventOptions = {},
): KeyCombo | null {
  if (event.isComposing || event.keyCode === 229) return null;
  const rawCode = allowEnterCombos && !event.code && event.key === "Enter" ? "Enter" : event.code;
  if (MODIFIER_KEYS.has(event.key) || !rawCode || /^(?:Control|Shift|Alt|Meta|OS)(?:Left|Right)?$/.test(rawCode)) {
    return null;
  }
  const mac = platform === "mac";
  const parts: string[] = [];
  if (mac ? event.metaKey : event.ctrlKey) parts.push("Mod");
  if (mac && event.ctrlKey) parts.push("Ctrl");
  if (!mac && event.metaKey) parts.push("Meta");
  if (event.altKey) parts.push("Alt");
  if (event.shiftKey) parts.push("Shift");
  parts.push(allowEnterCombos && rawCode === "NumpadEnter" ? "Enter" : rawCode);
  return parts.join("+");
}

/** 修飾キーのみの組み合わせでは `code` を `null` にする。 */
function splitCombo(combo: KeyCombo): { modifiers: string[]; code: string | null } {
  const parts = combo.split("+");
  const last = parts[parts.length - 1];
  return COMBO_MODIFIERS.has(last) ? { modifiers: parts, code: null } : { modifiers: parts.slice(0, -1), code: last };
}

/** `scope` で割り当て可能な形式か。`canvas` スコープは 1 つ以上の修飾キー（単体含む）を必須とし、他スコープは物理キー必須。 */
export function isValidCombo(combo: KeyCombo, scope: KeybindScope): boolean {
  if (!COMBO_PATTERN.test(combo)) return false;
  const { modifiers, code } = splitCombo(combo);
  if (new Set(modifiers).size !== modifiers.length) return false;
  if (scope === "canvas") return modifiers.length > 0;
  return code !== null;
}

/**
 * 修飾キーだけを押して離したときの組み合わせ（`canvas` スコープの録音用）。
 * `Ctrl` / `Meta` / `Alt` / `Shift` をそのまま並べ、離したキー自身も含める。修飾キー以外なら `null`。
 */
export function modifierComboFromEvent(event: Pick<KeyboardEvent, "key" | "ctrlKey" | "metaKey" | "altKey" | "shiftKey">): KeyCombo | null {
  const released: Readonly<Record<string, string>> = { Control: "Ctrl", Meta: "Meta", OS: "Meta", Alt: "Alt", Shift: "Shift" };
  const key = released[event.key];
  if (!key) return null;
  const held = { Ctrl: event.ctrlKey, Meta: event.metaKey, Alt: event.altKey, Shift: event.shiftKey };
  return (["Ctrl", "Meta", "Alt", "Shift"] as const).filter((m) => m === key || held[m]).join("+");
}

function formatKey(code: string): string {
  if (code.startsWith("Key")) return code.slice(3);
  if (code.startsWith("Digit")) return code.slice(5);
  if (code.startsWith("Numpad")) return `Num ${code.slice(6)}`;
  return KEY_LABELS[code] ?? code;
}

/** 表示用ラベルへ整形する（macOS: `⌘⇧\`、Windows / Linux: `Ctrl+Shift+\`）。 */
export function formatCombo(combo: KeyCombo, platform: KeybindPlatform = detectPlatform()): string {
  const { modifiers, code } = splitCombo(combo);
  const labels = platform === "mac" ? MAC_MODIFIER_LABELS : OTHER_MODIFIER_LABELS;
  const parts = modifiers.map((modifier) => labels[modifier] ?? modifier);
  if (code !== null) parts.push(formatKey(code));
  return parts.join(platform === "mac" ? "" : "+");
}

/**
 * スコープ上、修飾キーなしでは文字入力と衝突する組み合わせなら `true`。
 * F1〜F12 は単体でも許可し、`composer.submit` は Enter 単体・修飾キー＋Enter も許可する。
 */
export function requiresModifier(id: KeybindActionId, combo: KeyCombo): boolean {
  const scope = getKeybindAction(id).scope;
  const { modifiers, code } = splitCombo(combo);
  if (scope === "canvas") return modifiers.length === 0;
  if (!TYPING_SCOPES.has(scope)) return false;
  if (code === null || /^F(?:[1-9]|1[0-2])$/.test(code)) return false;
  if (id === SUBMIT_ACTION_ID && code === "Enter") return false;
  return !modifiers.some((modifier) => modifier !== "Shift");
}

/** `combo` を `id` に割り当てたとき、同時に有効になり得るスコープで重複する他アクションを返す。 */
export function findConflicts(id: KeybindActionId, combo: KeyCombo, keybinds: KeybindMap = getKeybinds()): KeybindActionId[] {
  const overlapping = OVERLAPPING_SCOPES[getKeybindAction(id).scope];
  return KEYBIND_ACTIONS.filter(
    (action) => action.id !== id && keybinds[action.id] === combo && overlapping.includes(action.scope),
  ).map((action) => action.id);
}

const listeners = new Set<() => void>();
let cachedKeybinds: KeybindMap = loadFromStorage();

function getSafeStorage(): Storage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage ?? null;
  } catch {
    return null;
  }
}

/** 旧プロンプト設定の `sendKeybind: "mod_enter"` を `composer.submit` の初期値として引き継ぐ。 */
function migratedDefaults(): KeybindMap {
  return getPromptSettings().sendKeybind === "mod_enter"
    ? { ...DEFAULT_KEYBINDS, [SUBMIT_ACTION_ID]: "Mod+Enter" }
    : DEFAULT_KEYBINDS;
}

function loadFromStorage(): KeybindMap {
  const defaults = migratedDefaults();
  const storage = getSafeStorage();
  if (!storage) return defaults;
  try {
    const parsed: unknown = JSON.parse(storage.getItem(STORAGE_KEY) ?? "null");
    if (!parsed || typeof parsed !== "object") return defaults;
    const next: Record<string, KeyCombo | null> = { ...defaults };
    for (const [id, combo] of Object.entries(parsed)) {
      const action = ACTION_BY_ID.get(id);
      if (action && (combo === null || (typeof combo === "string" && isValidCombo(combo, action.scope)))) {
        next[id] = combo;
      }
    }
    return next as KeybindMap;
  } catch {
    return defaults;
  }
}

/**
 * 既定値との差分だけを保存し、既定値の変更が未変更のアクションへ反映されるようにする。
 * `composer.submit` は旧プロンプト設定の `sendKeybind` にも反映し、再読込時の再移行と旧参照元とのずれを防ぐ。
 */
function persist(next: KeybindMap): void {
  cachedKeybinds = next;
  setPromptSendKeybind(next[SUBMIT_ACTION_ID] === "Mod+Enter" ? "mod_enter" : "enter");
  const storage = getSafeStorage();
  if (storage) {
    try {
      const overrides = Object.fromEntries(
        KEYBIND_ACTIONS.filter((action) => next[action.id] !== action.defaultCombo).map((action) => [
          action.id,
          next[action.id],
        ]),
      );
      if (Object.keys(overrides).length === 0) storage.removeItem(STORAGE_KEY);
      else storage.setItem(STORAGE_KEY, JSON.stringify(overrides));
    } catch {
      // ストレージ容量超過やプライベートモード時はインメモリのみ維持する。
    }
  }
  for (const listener of listeners) listener();
}

export function getKeybinds(): KeybindMap {
  return cachedKeybinds;
}

/** `combo` に `null` を渡すと未割当にする。競合先の解除は呼び出し側が {@link findConflicts} で行う。 */
export function setKeybind(id: KeybindActionId, combo: KeyCombo | null): void {
  if (cachedKeybinds[id] === combo) return;
  persist({ ...cachedKeybinds, [id]: combo });
}

/** 競合先をすべて未割当にしてから `combo` を `id` へ割り当てる。 */
export function assignKeybindOverridingConflicts(id: KeybindActionId, combo: KeyCombo): void {
  const next: Record<string, KeyCombo | null> = { ...cachedKeybinds, [id]: combo };
  for (const conflict of findConflicts(id, combo)) next[conflict] = null;
  persist(next as KeybindMap);
}

export function resetKeybind(id: KeybindActionId): void {
  setKeybind(id, getKeybindAction(id).defaultCombo);
}

export function resetAllKeybinds(): void {
  persist(DEFAULT_KEYBINDS);
}

export function reloadKeybindsForTests(): void {
  cachedKeybinds = loadFromStorage();
  for (const listener of listeners) listener();
}

/** IME 変換中は常に `false`。未割当のアクションには一致しない。`composer.submit` は `NumpadEnter` も `Enter` として扱う。 */
export function matchesKeybind(event: KeyEventLike, id: KeybindActionId, platform: KeybindPlatform = detectPlatform()): boolean {
  const combo = cachedKeybinds[id];
  return combo !== null && comboFromEvent(event, platform, { allowEnterCombos: id === SUBMIT_ACTION_ID }) === combo;
}

/**
 * ドラッグ中のポインタイベントが `combo`（`canvas.dragConnected` 等）を押している状態か。
 * 組み合わせ中の修飾キーがすべて押されていれば一致とし、物理キーを含む場合は `pressedCodes` に押下中であることも要求する。
 * `Mod` は macOS では `metaKey`、それ以外では `ctrlKey` で判定する。未割当（`null`）は常に `false`。
 */
export function matchesDragModifier(
  combo: KeyCombo | null,
  event: { ctrlKey: boolean; metaKey: boolean; altKey: boolean; shiftKey: boolean },
  pressedCodes?: ReadonlySet<string>,
  platform: KeybindPlatform = detectPlatform(),
): boolean {
  if (!combo) return false;
  const { modifiers, code } = splitCombo(combo);
  const held: Readonly<Record<string, boolean>> = {
    Mod: platform === "mac" ? event.metaKey : event.ctrlKey,
    Ctrl: event.ctrlKey,
    Meta: event.metaKey,
    Alt: event.altKey,
    Shift: event.shiftKey,
  };
  return modifiers.every((modifier) => held[modifier]) && (code === null || pressedCodes?.has(code) === true);
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function useKeybindStore(): KeybindMap {
  return useSyncExternalStore(subscribe, getKeybinds, getKeybinds);
}
