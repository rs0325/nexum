import type { HarnessConfig, HarnessInspectPromptResult } from "@nexum/rpc-types";
import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { ModelIcon } from "../components/ModelIcon";
import { useCore } from "../core-store";
import { StudioError } from "./StudioError";

export const INSPECT_DEBOUNCE_MS = 300;
const PRIMARY_ROLE = "";

/**
 * 編集中の設定から組み立てたシステムプロンプトを 5 層に分けて表示する。
 * 入力が落ち着いてから `harness.inspect_prompt` を呼び、古い要求の応答は捨てる。
 */
export function HarnessPromptInspector({
  workspaceId,
  config,
  roles,
}: {
  workspaceId: string;
  config: HarnessConfig | null;
  roles: string[];
}) {
  const { t } = useTranslation();
  const { store } = useCore();
  const [role, setRole] = useState(PRIMARY_ROLE);
  const [result, setResult] = useState<HarnessInspectPromptResult | null>(null);
  const [failure, setFailure] = useState<unknown>(null);
  const [loading, setLoading] = useState(false);
  const activeRole = roles.includes(role) ? role : PRIMARY_ROLE;

  useEffect(() => {
    if (!config) {
      setResult(null);
      setFailure(null);
      setLoading(false);
      return;
    }
    let cancelled = false;
    setLoading(true);
    const timer = setTimeout(() => {
      store
        .inspectPrompt({
          workspace_id: workspaceId,
          config_override: config,
          ...(activeRole ? { role: activeRole } : {}),
        })
        .then(
          (next) => {
            if (cancelled) return;
            setResult(next);
            setFailure(null);
          },
          (err: unknown) => {
            if (!cancelled) setFailure(err);
          },
        )
        .finally(() => {
          if (!cancelled) setLoading(false);
        });
    }, INSPECT_DEBOUNCE_MS);
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  }, [store, workspaceId, config, activeRole]);

  const route = result?.resolved_model;
  return (
    <section className="hs-panel hs-inspector" aria-labelledby="hs-inspector-title">
      <header className="hs-panel-header">
        <h3 id="hs-inspector-title" className="hs-panel-title">
          {t("harness.inspector.title")}
        </h3>
        {loading && config && <span className="hs-hint">{t("harness.inspector.updating")}</span>}
      </header>
      <div className="hs-inspector-body">
        <label className="hs-field">
          <span className="hs-label">{t("harness.inspector.role")}</span>
          <select value={activeRole} disabled={!config} onChange={(e) => setRole(e.target.value)}>
            <option value={PRIMARY_ROLE}>primary</option>
            {roles.map((r) => (
              <option key={r} value={r}>
                {r}
              </option>
            ))}
          </select>
        </label>
        {!config && <p className="hs-hint">{t("harness.inspector.empty")}</p>}
        <StudioError failure={failure} />
        {result && (
          <>
            <dl className="hs-stats">
              <div>
                <dt>{t("harness.inspector.totalTokens")}</dt>
                <dd className="mono" data-testid="inspector-total">
                  {result.total_estimated_tokens.toLocaleString()}
                </dd>
              </div>
              {route && (
                <div>
                  <dt>{t("harness.inspector.model")}</dt>
                  <dd className="mono">
                    <ModelIcon provider={route.provider_id} model={route.model_id} />
                    {route.provider_id}/{route.model_id}
                    {route.reasoning_effort && <span className="tag">{route.reasoning_effort}</span>}
                  </dd>
                </div>
              )}
            </dl>
            <ol className="hs-sections">
              {result.sections.map((section, index) => {
                const share = result.total_estimated_tokens > 0 ? section.estimated_tokens / result.total_estimated_tokens : 0;
                return (
                  <li key={`${section.kind}-${index}`} className="hs-prompt-section" data-kind={section.kind}>
                    <div className="hs-prompt-section-head">
                      <span className="hs-prompt-kind">{t(`harness.inspector.kind.${section.kind}`)}</span>
                      <span className="mono">
                        {t("harness.inspector.tokens", { count: section.estimated_tokens })} ·{" "}
                        {t("harness.inspector.chars", { count: section.char_count })}
                      </span>
                    </div>
                    <div className="hs-meter" aria-hidden="true">
                      <span style={{ width: `${Math.round(share * 100)}%` }} />
                    </div>
                    <p className="hs-hint mono">{section.label}</p>
                    {section.source_path && <p className="hs-hint mono">{section.source_path}</p>}
                  </li>
                );
              })}
            </ol>
            <details className="hs-combined" open>
              <summary>{t("harness.inspector.combined")}</summary>
              <pre className="mono">{result.combined_prompt}</pre>
            </details>
          </>
        )}
      </div>
    </section>
  );
}
