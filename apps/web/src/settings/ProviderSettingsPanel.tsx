import type { ProviderConnectionUpdateParams, ProviderConnectionView } from "@nexum/rpc-types";
import { useEffect, useId, useRef, useState, type FormEvent } from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import { ModelIcon } from "../components/ModelIcon";
import { useAction } from "../components/useAction";
import { useCore, useCoreState } from "../core-store";
import { formatUserErrorMessage, isUnsafeInternalMessage } from "../errors/formatUserError";
import { modelsSourceKey, providerStatus } from "./providerStatus";
import "./provider-settings.css";

type Translate = ReturnType<typeof useTranslation>["t"];
type CliUpdateNotice = { ok: boolean; text: string };

const UNSAFE_CLI_UPDATE_MESSAGE_RE =
  /failed to spawn|cli update process|invalid home_dir|timed out after|enoent|eacces|exit status|broken pipe|command not found|permission denied|npm err/i;

function sanitizeCliUpdateFailureMessage(raw: string, t: Translate): string {
  const trimmed = raw.trim();
  if (!trimmed || isUnsafeInternalMessage(trimmed) || UNSAFE_CLI_UPDATE_MESSAGE_RE.test(trimmed)) {
    return t("error.generic");
  }
  return formatUserErrorMessage(trimmed, "error.generic");
}

function statusSummary(t: Translate, provider: ProviderConnectionView): string {
  const { key } = providerStatus(provider);
  const label = t(`providerSettings.status.${key}`);
  if (key !== "authenticated" || provider.auth_status.status !== "authenticated") return label;
  const detail =
    provider.auth_status.plan_label ?? (provider.has_api_key ? t("providerSettings.apiKeyKeyringLabel") : provider.auth_status.detail);
  return detail ? `${label} · ${detail}` : label;
}

function sourceProps(provider: ProviderConnectionView) {
  return provider.kind === "plan_cli" ? { driverId: provider.driver_id } : { provider: provider.provider_id };
}

function useNow(intervalMs: number) {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const timer = window.setInterval(() => setNow(Date.now()), intervalMs);
    return () => window.clearInterval(timer);
  }, [intervalMs]);
  return now;
}

function checkedLabel(t: Translate, checkedAtMs: number, now: number): string {
  const minutes = Math.floor(Math.max(0, now - checkedAtMs) / 60_000);
  if (minutes < 1) return t("providerSettings.checkedJustNow");
  if (minutes < 60) return t("providerSettings.checkedMinutesAgo", { count: minutes });
  return t("providerSettings.checkedHoursAgo", { count: Math.floor(minutes / 60) });
}

function Switch({
  checked,
  label,
  disabled,
  onChange,
}: {
  checked: boolean;
  label: string;
  disabled?: boolean;
  onChange: (next: boolean) => void;
}) {
  return (
    <button
      type="button"
      role="switch"
      aria-checked={checked}
      aria-label={label}
      className="nx-prov-switch"
      disabled={disabled}
      onClick={(event) => {
        event.stopPropagation();
        onChange(!checked);
      }}
    >
      <span className="nx-prov-switch-thumb" />
    </button>
  );
}

/** 保存・既定に戻すを持つ 1 行の設定欄。空欄で保存した場合は既定へ戻す。 */
function FieldEditor({
  label,
  value,
  placeholder,
  hint,
  pending,
  onSave,
  onClear,
}: {
  label: string;
  value: string;
  placeholder?: string;
  hint?: string;
  pending: boolean;
  onSave: (value: string) => void;
  onClear: () => void;
}) {
  const { t } = useTranslation();
  const hintId = useId();
  const [draft, setDraft] = useState(value);
  useEffect(() => setDraft(value), [value]);
  const submit = (event: FormEvent) => {
    event.preventDefault();
    const next = draft.trim();
    if (pending || next === value) return;
    if (next) onSave(next);
    else onClear();
  };
  return (
    <form className="nx-prov-field" onSubmit={submit}>
      <label>
        <span>{label}</span>
        <input
          type="text"
          className="mono"
          value={draft}
          placeholder={placeholder}
          spellCheck={false}
          autoComplete="off"
          aria-describedby={hint ? hintId : undefined}
          onChange={(event) => setDraft(event.target.value)}
        />
      </label>
      {hint && (
        <p id={hintId} className="nx-prov-note">
          {hint}
        </p>
      )}
      <div className="nx-prov-actions">
        <button type="submit" className="button" disabled={pending || draft.trim() === value}>
          {t("providerSettings.save")}
        </button>
        <button type="button" className="button" disabled={pending || !value} onClick={onClear}>
          {t("providerSettings.reset")}
        </button>
      </div>
    </form>
  );
}

function ApiKeySection({ provider }: { provider: ProviderConnectionView }) {
  const { t } = useTranslation();
  const { store } = useCore();
  const action = useAction();
  // 平文キーは React state に載せず、送信後すぐ入力欄から消す。
  const inputRef = useRef<HTMLInputElement>(null);
  const save = (event: FormEvent) => {
    event.preventDefault();
    const input = inputRef.current;
    const key = input?.value.trim() ?? "";
    if (!input || !key) return;
    void action.run(async () => {
      try {
        await store.setProviderKey(provider.provider_id, key);
      } finally {
        input.value = "";
      }
    });
  };
  return (
    <section className="nx-prov-section">
      <h4>{t("providerSettings.apiKeyTitle")}</h4>
      <span className={`nx-prov-pill is-${provider.has_api_key ? "ok" : "off"}`}>
        {t(provider.has_api_key ? "providerSettings.apiKeySet" : "providerSettings.apiKeyUnset")}
      </span>
      <form className="nx-prov-field" onSubmit={save}>
        <label>
          <span>{t("providerSettings.apiKeyInput")}</span>
          <input ref={inputRef} type="password" autoComplete="off" spellCheck={false} className="mono" />
        </label>
        <div className="nx-prov-actions">
          <button type="submit" className="button" disabled={action.pending}>
            {t("providerSettings.apiKeySave")}
          </button>
          {provider.has_api_key && (
            <button
              type="button"
              className="button nx-prov-danger"
              disabled={action.pending}
              onClick={() => void action.run(() => store.deleteProviderKey(provider.provider_id))}
            >
              {t("providerSettings.apiKeyDelete")}
            </button>
          )}
        </div>
      </form>
      {action.error && (
        <p className="form-error" role="alert">
          {action.error}
        </p>
      )}
    </section>
  );
}

function ProviderDetail({
  provider,
  cliUpdating,
  cliUpdateNotice,
  onRunCliUpdate,
}: {
  provider: ProviderConnectionView;
  cliUpdating: boolean;
  cliUpdateNotice: CliUpdateNotice | null;
  onRunCliUpdate: () => void;
}) {
  const { t } = useTranslation();
  const { store } = useCore();
  const update = useAction();
  const test = useAction();
  const copy = useAction();
  const [testMessage, setTestMessage] = useState<string | null>(null);
  const status = providerStatus(provider);
  const auth = provider.auth_status;

  const patch = (params: Omit<ProviderConnectionUpdateParams, "provider_id">) =>
    void update.run(() => store.updateProviderConnection({ provider_id: provider.provider_id, ...params }));
  const runTest = () =>
    void test.run(async () => {
      setTestMessage(null);
      const result = await store.testProviderConnection(provider.provider_id);
      setTestMessage(result.message);
    });

  const statusMessage =
    auth.status === "unauthenticated"
      ? auth.hint
      : auth.status === "not_installed"
        ? t("providerSettings.notInstalledHint", { command: auth.expected_command })
        : auth.status === "error"
          ? auth.message
          : auth.status === "authenticated"
            ? auth.detail
            : undefined;

  return (
    <div className="nx-prov-detail" data-provider-id={provider.provider_id}>
      <header className="nx-prov-detail-head">
        <ModelIcon {...sourceProps(provider)} size={24} />
        <h3>{provider.display_name}</h3>
        {provider.detected_version && <span className="nx-prov-version mono">{provider.detected_version}</span>}
        {provider.latest_version &&
          (provider.update_available ? (
            <span className="nx-prov-pill is-warn nx-prov-latest-badge" title={t("providerSettings.updateAvailable")}>
              {t("providerSettings.latestVersion", { version: provider.latest_version })}
            </span>
          ) : provider.update_available === false ? (
            <span className="nx-prov-pill is-ok nx-prov-latest-badge">{t("providerSettings.upToDate")}</span>
          ) : null)}
        <button
          type="button"
          className="icon-button ghost"
          aria-label={t("providerSettings.recheck")}
          title={t("providerSettings.recheck")}
          disabled={test.pending}
          onClick={runTest}
        >
          <Icon name="refresh" />
        </button>
      </header>

      <section className="nx-prov-section">
        <h4>{t("providerSettings.statusTitle")}</h4>
        <div className="nx-prov-status-row">
          <span className={`nx-prov-pill is-${status.tone}`}>{statusSummary(t, provider)}</span>
          <button type="button" className="button" disabled={test.pending} onClick={runTest}>
            {t("providerSettings.checkNow")}
          </button>
          {provider.update_supported && (
            <button
              type="button"
              className="button"
              disabled={cliUpdating || !provider.enabled}
              title={
                provider.update_command_label
                  ? t("providerSettings.updateCommandHint", { command: provider.update_command_label })
                  : undefined
              }
              onClick={onRunCliUpdate}
            >
              {cliUpdating ? t("providerSettings.updating") : t("providerSettings.updateNow")}
            </button>
          )}
        </div>
        {cliUpdateNotice &&
          (cliUpdateNotice.ok ? (
            <p className="nx-prov-note" role="status">
              {cliUpdateNotice.text}
            </p>
          ) : (
            <p className="form-error" role="alert">
              {cliUpdateNotice.text}
            </p>
          ))}
        {statusMessage && <p className="nx-prov-note">{statusMessage}</p>}
        {auth.status === "unauthenticated" && provider.login_command_hint && (
          <div className="nx-prov-command">
            <span>{t("providerSettings.loginCommand")}</span>
            <code className="mono">{provider.login_command_hint}</code>
            <button
              type="button"
              className="icon-button ghost"
              aria-label={t("providerSettings.copyCommand")}
              title={t("providerSettings.copyCommand")}
              onClick={() => void copy.run(() => navigator.clipboard.writeText(provider.login_command_hint!))}
            >
              <Icon name="copy" />
            </button>
          </div>
        )}
        {copy.error && (
          <p className="form-error" role="alert">
            {copy.error}
          </p>
        )}
        {testMessage && (
          <p className="nx-prov-note" role="status">
            {testMessage}
          </p>
        )}
        {test.error && (
          <p className="form-error" role="alert">
            {test.error}
          </p>
        )}
      </section>

      <section className="nx-prov-section">
        <FieldEditor
          label={t("providerSettings.displayName")}
          value={provider.display_name === provider.default_display_name ? "" : provider.display_name}
          placeholder={provider.default_display_name}
          pending={update.pending}
          onSave={(display_name) => patch({ display_name })}
          onClear={() => patch({ clear_display_name: true })}
        />
      </section>

      {provider.kind === "plan_cli" ? (
        <>
          <section className="nx-prov-section">
            <div className="nx-prov-switch-row">
              <span>
                <strong>{t("providerSettings.usageAccess")}</strong>
                <span className="nx-prov-note">{t("providerSettings.usageAccessHint")}</span>
              </span>
              <Switch
                checked={provider.usage_access_enabled}
                label={t("providerSettings.usageAccess")}
                disabled={update.pending}
                onChange={(usage_access_enabled) => patch({ usage_access_enabled })}
              />
            </div>
          </section>
          <section className="nx-prov-section">
            <h4>{t("providerSettings.runtimeTitle")}</h4>
            <FieldEditor
              label={t("providerSettings.binaryPath")}
              value={provider.binary_path_override ?? ""}
              placeholder={provider.default_command}
              hint={t("providerSettings.pathHint")}
              pending={update.pending}
              onSave={(binary_path) => patch({ binary_path })}
              onClear={() => patch({ clear_binary_path: true })}
            />
            {provider.home_dir_env_name && (
              <FieldEditor
                label={t("providerSettings.homeDir", { env: provider.home_dir_env_name })}
                value={provider.home_dir_override ?? ""}
                placeholder={provider.default_home_dir}
                hint={t("providerSettings.pathHint")}
                pending={update.pending}
                onSave={(home_dir) => patch({ home_dir })}
                onClear={() => patch({ clear_home_dir: true })}
              />
            )}
          </section>
        </>
      ) : (
        <>
          {(provider.kind === "api_key" || provider.kind === "cloud_iam") && <ApiKeySection provider={provider} />}
          <section className="nx-prov-section">
            <FieldEditor
              label={t("providerSettings.endpoint")}
              value={provider.endpoint_override ?? ""}
              placeholder={provider.default_endpoint}
              hint={t("providerSettings.urlHint")}
              pending={update.pending}
              onSave={(endpoint_override) => patch({ endpoint_override })}
              onClear={() => patch({ clear_endpoint_override: true })}
            />
          </section>
        </>
      )}
      {update.error && (
        <p className="form-error" role="alert">
          {update.error}
        </p>
      )}

      <section className="nx-prov-section">
        <div className="nx-prov-models-head">
          <h4>{t("providerSettings.modelsTitle")}</h4>
          {provider.models_source && (
            <span className="nx-prov-source-badge">{t(modelsSourceKey(provider.models_source))}</span>
          )}
        </div>
        {!provider.usable ? (
          <p className="nx-prov-note">{t("providerSettings.modelsUnavailable")}</p>
        ) : provider.available_models.length === 0 ? (
          <p className="nx-prov-note">{t("providerSettings.modelsEmpty")}</p>
        ) : (
          <ul className="nx-prov-models" aria-label={t("providerSettings.modelsTitle")}>
            {provider.available_models.map((model) => (
              <li key={model.model_id}>
                <span>{model.display_name}</span>
                <code className="mono">{model.model_id}</code>
              </li>
            ))}
          </ul>
        )}
      </section>
    </div>
  );
}

/**
 * 設定 → プロバイダー。左ペインにエージェント CLI と内蔵ハーネスプロバイダーの一覧と有効化スイッチ、
 * 右ペインに選択プロバイダーの認証状態・ランタイム・API キー・エンドポイント・利用可能モデルを表示する。
 */
export default function ProviderSettingsPanel() {
  const { t } = useTranslation();
  const { store } = useCore();
  const providers = useCoreState((s) => s.providerConnections);
  const checkedAtMs = useCoreState((s) => s.providerConnectionsCheckedAtMs);
  const loaded = useCoreState((s) => s.providerConnectionsLoaded);
  const loading = useCoreState((s) => s.providerConnectionsLoading);
  const now = useNow(30_000);
  const refresh = useAction();
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [toggling, setToggling] = useState<ReadonlySet<string>>(new Set());
  const togglingRef = useRef(new Set<string>());
  const [toggleError, setToggleError] = useState<string | null>(null);
  const [cliUpdating, setCliUpdating] = useState<Record<string, boolean>>({});
  const cliUpdatingRef = useRef<Record<string, boolean>>({});
  const [cliUpdateNotices, setCliUpdateNotices] = useState<Record<string, CliUpdateNotice | undefined>>({});

  const runCliUpdate = async (providerId: string) => {
    if (cliUpdatingRef.current[providerId]) return;
    cliUpdatingRef.current = { ...cliUpdatingRef.current, [providerId]: true };
    setCliUpdating({ ...cliUpdatingRef.current });
    setCliUpdateNotices((prev) => ({ ...prev, [providerId]: undefined }));
    try {
      const result = await store.updateProviderCli(providerId);
      if (!result.ok) {
        const safeMessage = sanitizeCliUpdateFailureMessage(result.message, t);
        setCliUpdateNotices((prev) => ({
          ...prev,
          [providerId]: {
            ok: false,
            text: t("providerSettings.updateFailed", { message: safeMessage }),
          },
        }));
        return;
      }
      if (result.previous_version && result.new_version && result.previous_version !== result.new_version) {
        setCliUpdateNotices((prev) => ({
          ...prev,
          [providerId]: {
            ok: true,
            text: t("providerSettings.updateSucceeded", {
              version: `${result.previous_version} → ${result.new_version}`,
            }),
          },
        }));
      } else if (result.new_version && !result.previous_version) {
        setCliUpdateNotices((prev) => ({
          ...prev,
          [providerId]: {
            ok: true,
            text: t("providerSettings.updateSucceeded", { version: result.new_version }),
          },
        }));
      } else {
        setCliUpdateNotices((prev) => ({
          ...prev,
          [providerId]: {
            ok: true,
            text: t("providerSettings.updateNoChange"),
          },
        }));
      }
    } catch (err) {
      setCliUpdateNotices((prev) => ({
        ...prev,
        [providerId]: {
          ok: false,
          text: formatUserErrorMessage(err),
        },
      }));
    } finally {
      const next = { ...cliUpdatingRef.current };
      delete next[providerId];
      cliUpdatingRef.current = next;
      setCliUpdating(next);
    }
  };

  // 先行読込が失敗して空のまま確定していても、画面を開いた時点で 1 度だけ取り直す。
  const mountLoadChecked = useRef(false);
  useEffect(() => {
    if (mountLoadChecked.current) return;
    mountLoadChecked.current = true;
    if ((!loaded || providers.length === 0) && !store.getState().providerConnectionsLoading) {
      void refresh.run(() => store.loadProviderConnections());
    }
  }, [store, loaded, providers.length, refresh]);

  const selected = providers.find((p) => p.provider_id === selectedId) ?? providers[0];
  const groups = [
    { id: "cli", title: t("providerSettings.sectionCli"), items: providers.filter((p) => p.kind === "plan_cli") },
    { id: "builtin", title: t("providerSettings.sectionBuiltin"), items: providers.filter((p) => p.kind !== "plan_cli") },
  ].filter((group) => group.items.length > 0);

  const toggle = async (provider: ProviderConnectionView, enabled: boolean) => {
    const id = provider.provider_id;
    if (togglingRef.current.has(id)) return;
    togglingRef.current.add(id);
    setToggling(new Set(togglingRef.current));
    setToggleError(null);
    refresh.clearError();
    try {
      await store.updateProviderConnection({ provider_id: id, enabled });
    } catch (err) {
      setToggleError(formatUserErrorMessage(err));
    } finally {
      togglingRef.current.delete(id);
      setToggling(new Set(togglingRef.current));
    }
  };

  return (
    <div className="nx-prov" data-provider-settings-root="true">
      <header className="nx-prov-head">
        <h3>{t("providerSettings.title")}</h3>
        {checkedAtMs !== null && <span className="nx-prov-checked muted">{checkedLabel(t, checkedAtMs, now)}</span>}
        <button
          type="button"
          className="button"
          disabled={refresh.pending || loading}
          onClick={() => void refresh.run(() => store.loadProviderConnections(true))}
        >
          <Icon name="refresh" />
          {t("providerSettings.refreshAll")}
        </button>
      </header>
      {(refresh.error ?? toggleError) && (
        <p className="form-error" role="alert">
          {refresh.error ?? toggleError}
        </p>
      )}
      {loaded && providers.length === 0 && !loading ? (
        <p className="nx-settings-guide muted">{t("providerSettings.empty")}</p>
      ) : (
        <div className="nx-prov-body">
          <nav className="nx-prov-list" aria-label={t("providerSettings.listLabel")}>
            {groups.map((group) => (
              <section key={group.id} className="nx-prov-group">
                <h4>{group.title}</h4>
                <ul>
                  {group.items.map((provider) => {
                    const active = provider.provider_id === selected?.provider_id;
                    return (
                      <li key={provider.provider_id} className={active ? "nx-prov-row is-active" : "nx-prov-row"}>
                        <button
                          type="button"
                          className="nx-prov-row-main"
                          aria-pressed={active}
                          onClick={() => setSelectedId(provider.provider_id)}
                        >
                          <ModelIcon {...sourceProps(provider)} size={20} />
                          <span className="nx-prov-row-text">
                            <span className="nx-prov-row-name">
                              {provider.display_name}
                              {provider.detected_version && (
                                <span className="nx-prov-version mono">{provider.detected_version}</span>
                              )}
                              {provider.update_available === true && (
                                <span
                                  role="img"
                                  className="nx-prov-update-indicator"
                                  aria-label={
                                    provider.latest_version
                                      ? t("providerSettings.latestVersion", { version: provider.latest_version })
                                      : t("providerSettings.updateAvailable")
                                  }
                                  title={
                                    provider.latest_version
                                      ? t("providerSettings.latestVersion", { version: provider.latest_version })
                                      : t("providerSettings.updateAvailable")
                                  }
                                >
                                  ↑
                                </span>
                              )}
                            </span>
                            <span className={`nx-prov-row-status is-${providerStatus(provider).tone}`}>
                              {statusSummary(t, provider)}
                            </span>
                          </span>
                        </button>
                        <Switch
                          checked={provider.enabled}
                          label={t("providerSettings.enableToggle", { name: provider.display_name })}
                          disabled={toggling.has(provider.provider_id)}
                          onChange={(enabled) => void toggle(provider, enabled)}
                        />
                      </li>
                    );
                  })}
                </ul>
              </section>
            ))}
          </nav>
          {selected && (
            <ProviderDetail
              key={selected.provider_id}
              provider={selected}
              cliUpdating={Boolean(cliUpdating[selected.provider_id])}
              cliUpdateNotice={cliUpdateNotices[selected.provider_id] ?? null}
              onRunCliUpdate={() => void runCliUpdate(selected.provider_id)}
            />
          )}
        </div>
      )}
    </div>
  );
}
