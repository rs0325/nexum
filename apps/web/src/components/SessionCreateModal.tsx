import type { DriverDescriptor, PermissionMode, ProviderConnectionView, SessionSummary } from "@nexum/rpc-types";
import { useEffect, useMemo, useState, type KeyboardEvent, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { formatPeerScopedId, PEER_SCRATCH_WORKSPACE_SENTINEL, useCore, useCoreState } from "../core-store";
import { providerStatus, type ProviderStatusTone } from "../settings/providerStatus";
import { ModelIcon } from "./ModelIcon";
import { colorFor, Monogram } from "./Sidebar";
import { useAction } from "./useAction";
import "./sidebar.css";

type Step = "workspace" | "project" | "driver";

interface Option {
  id: string | null;
  label: string;
  sub?: string;
  disabled?: boolean;
  badge: ReactNode;
  status?: { tone: ProviderStatusTone; label: string };
}

interface SessionCreateModalProps {
  /** `null` は「ワークスペースなし（Scratch）」を選択済みとして扱い、ワークスペース選択を飛ばす。 */
  initialWorkspaceId?: string | null;
  /** `null` は「プロジェクトなし」を選択済みとして扱い、プロジェクト選択を飛ばす。 */
  initialProjectId?: string | null;
  /** 作成するセッションの worktree と題名の初期値（右ペインのワークツリー・Issue から起動した場合）。 */
  initialWorktreePath?: string;
  initialTitle?: string;
  /** 指定時はその PC 上にセッションを作る。プロジェクト選択はローカル専用のため飛ばす。 */
  targetPeerId?: string | null;
  onClose: () => void;
  onCreated: (session: SessionSummary) => void;
  /** 指定時はドライバー選択にプロバイダー設定へのショートカットを出す。 */
  onOpenProviderSettings?: () => void;
}

const SHORTCUT_COUNT = 9;
const NO_DRIVERS: DriverDescriptor[] = [];
const PERMISSION_MODES: readonly PermissionMode[] = ["approval_required", "auto_edit", "auto", "full_access", "plan"];

/** ワークスペース → プロジェクト → ドライバーを順に選び、選び終えた時点でセッションを作るコマンドパレット。 */
export default function SessionCreateModal({
  initialWorkspaceId,
  initialProjectId,
  initialWorktreePath,
  initialTitle,
  targetPeerId,
  onClose,
  onCreated,
  onOpenProviderSettings,
}: SessionCreateModalProps) {
  const { t } = useTranslation();
  const { store } = useCore();
  const workspaces = useCoreState((s) => s.workspaces);
  const workspaceOrder = useCoreState((s) => s.workspaceOrder);
  const activeId = useCoreState((s) => s.activeWorkspaceId);
  const projects = useCoreState((s) => s.projects);
  const localDrivers = useCoreState((s) => s.drivers);
  const peerWorkspaces = useCoreState((s) => s.peerWorkspaces);
  const peerDriversByPeer = useCoreState((s) => s.peerDriversByPeer);
  const peerName = useCoreState((s) =>
    targetPeerId ? s.peerGroup?.members.find((m) => m.peer_id === targetPeerId)?.display_name ?? targetPeerId : undefined,
  );
  const peerScratchId = targetPeerId ? formatPeerScopedId(targetPeerId, PEER_SCRATCH_WORKSPACE_SENTINEL) : undefined;
  const providerConnections = useCoreState((s) => s.providerConnections);
  const peerProviders = useCoreState((s) => (targetPeerId ? s.peerProvidersByPeer[targetPeerId] : undefined));
  const connectionsLoaded = useCoreState((s) => s.providerConnectionsLoaded);
  const allDrivers = targetPeerId ? (peerDriversByPeer[targetPeerId] ?? NO_DRIVERS) : localDrivers;
  // ピア宛ては接続先 PC から同期されたプロバイダー状態を参照し、旧版・未同期ピアは空配列とする。
  // 内蔵ハーネス（nexum-harness）のように複数プロバイダーが同一 driver_id を共有する場合は、
  // driver_id 単位で全無効の除外判定と代表ステータス（enabled && usable 優先）を集約する。
  const driverStates = useMemo(() => {
    const list = targetPeerId ? (peerProviders ?? []) : providerConnections;
    const byProviderId = new Map(list.map((p) => [p.provider_id, p]));
    const byDriverId = new Map<string, ProviderConnectionView[]>();
    for (const p of list) {
      const group = byDriverId.get(p.driver_id);
      if (group) group.push(p);
      else byDriverId.set(p.driver_id, [p]);
    }
    const map = new Map<string, { hidden: boolean; connection?: ProviderConnectionView }>();
    for (const driver of allDrivers) {
      const direct = byProviderId.get(driver.driver_id);
      if (direct) {
        map.set(driver.driver_id, { hidden: !direct.enabled, connection: direct });
        continue;
      }
      const group = byDriverId.get(driver.driver_id);
      if (!group || group.length === 0) {
        map.set(driver.driver_id, { hidden: false });
        continue;
      }
      const enabled = group.filter((p) => p.enabled);
      if (enabled.length === 0) {
        map.set(driver.driver_id, { hidden: true });
      } else {
        map.set(driver.driver_id, {
          hidden: false,
          connection: enabled.find((p) => p.usable) ?? enabled[0],
        });
      }
    }
    return map;
  }, [targetPeerId, peerProviders, providerConnections, allDrivers]);
  const drivers = useMemo(
    () => allDrivers.filter((driver) => !driverStates.get(driver.driver_id)?.hidden),
    [allDrivers, driverStates],
  );
  // `null` は Scratch、`undefined`（空文字を含む）は未選択。既存の Scratch ワークスペース ID も `null` へ正規化する。
  // ピア宛てでは Scratch を `peerScratchId` で表す。
  const [workspaceId, setWorkspaceId] = useState<string | null | undefined>(() => {
    if (initialWorkspaceId === "" || initialWorkspaceId === undefined) return undefined;
    if (peerScratchId) {
      return initialWorkspaceId === null || peerWorkspaces[initialWorkspaceId]?.workspace.is_scratch
        ? peerScratchId
        : initialWorkspaceId;
    }
    if (initialWorkspaceId === null) return null;
    return workspaces[initialWorkspaceId]?.is_scratch ? null : initialWorkspaceId;
  });
  const effectiveWorkspaceId: string | null | undefined =
    typeof workspaceId !== "string"
      ? workspaceId
      : workspaces[workspaceId]?.is_scratch
        ? null
        : peerScratchId && peerWorkspaces[workspaceId]?.workspace.is_scratch
          ? peerScratchId
          : workspaceId;
  const [projectId, setProjectId] = useState(initialProjectId);
  const [history, setHistory] = useState<Step[]>([]);
  const [step, setStep] = useState<Step>(() =>
    initialWorkspaceId === undefined || initialWorkspaceId === ""
      ? "workspace"
      : initialProjectId === undefined && !targetPeerId
        ? "project"
        : "driver",
  );
  const [query, setQuery] = useState("");
  const [highlight, setHighlight] = useState(0);
  const [permissionMode, setPermissionMode] = useState<PermissionMode>("approval_required");
  const action = useAction();

  useEffect(() => {
    if (!targetPeerId && !connectionsLoaded && !store.getState().providerConnectionsLoading) {
      void store.loadProviderConnections().catch(() => {});
    }
  }, [store, targetPeerId, connectionsLoaded]);

  const options = useMemo<Option[]>(() => {
    if (step === "workspace" && targetPeerId) {
      return [
        ...Object.values(peerWorkspaces)
          .filter((w) => w.peer_id === targetPeerId && !w.workspace.is_scratch)
          .sort((a, b) => a.workspace.sort_order - b.workspace.sort_order)
          .map(({ workspace }) => ({
            id: workspace.workspace_id,
            label: workspace.name,
            sub: workspace.root_path,
            badge: <Monogram name={workspace.name} color={colorFor(workspace.workspace_id)} />,
          })),
        {
          id: peerScratchId!,
          label: t("sessionCreate.noWorkspaceOption"),
          badge: <Monogram name={t("sidebar.noWorkspace")} color="var(--nx-text-muted)" />,
        },
      ];
    }
    if (step === "workspace") {
      return [
        ...workspaceOrder
          .filter((id) => Boolean(workspaces[id]) && !workspaces[id].is_scratch)
          .map((id) => ({
            id,
            label: workspaces[id].name,
            sub: workspaces[id].root_path,
            badge: <Monogram name={workspaces[id].name} color={colorFor(id)} />,
          })),
        {
          id: null,
          label: t("sessionCreate.noWorkspaceOption"),
          badge: <Monogram name={t("sidebar.noWorkspace")} color="var(--nx-text-muted)" />,
        },
      ];
    }
    if (step === "project") {
      return [
        ...projects.map((project) => ({
          id: project.project_id,
          label: project.name,
          sub: project.description,
          badge: <Monogram name={project.name} color={colorFor(project.project_id, project.color)} />,
        })),
        {
          id: null,
          label: t("sidebar.noProject"),
          sub: t("projects.unassignedNote"),
          badge: <Monogram name={t("sidebar.noProject")} color="var(--nx-text-muted)" />,
        },
      ];
    }
    return drivers.map((driver) => {
      const connection = driverStates.get(driver.driver_id)?.connection;
      const status = connection && providerStatus(connection);
      return {
        id: driver.driver_id,
        label: driver.availability.available ? driver.display_name : `${driver.display_name} (${t("sessions.unavailable")})`,
        sub: driver.driver_id,
        disabled: !driver.availability.available,
        badge: <ModelIcon driverId={driver.driver_id} size={22} />,
        status: status && { tone: status.tone, label: t(`providerSettings.status.${status.key}`) },
      };
    });
  }, [step, workspaceOrder, workspaces, projects, drivers, driverStates, targetPeerId, peerWorkspaces, peerScratchId, t]);

  const filtered = useMemo(() => {
    const needle = query.trim().toLowerCase();
    return needle ? options.filter((o) => `${o.label}\n${o.sub ?? ""}`.toLowerCase().includes(needle)) : options;
  }, [options, query]);
  const current = Math.min(highlight, filtered.length - 1);

  // 段階が変わったら、選択済みの値（なければ最初の選択可能な候補）を強調する。
  const normalizedActiveId = targetPeerId ? undefined : activeId && workspaces[activeId]?.is_scratch ? null : activeId;
  useEffect(() => {
    const selected =
      step === "workspace"
        ? effectiveWorkspaceId !== undefined
          ? effectiveWorkspaceId
          : normalizedActiveId
        : step === "project"
          ? projectId
          : undefined;
    const index = options.findIndex((o) => (selected !== undefined ? o.id === selected : !o.disabled));
    setHighlight(Math.max(0, index));
  }, [step, options, effectiveWorkspaceId, projectId, normalizedActiveId]);

  // 遅延ロード等で選択中 ID が Scratch ワークスペースと判明したら `null` へ正規化し、削除されたら選択をやり直す。
  useEffect(() => {
    if (!workspaceId) return;
    if (targetPeerId) {
      if (workspaceId === peerScratchId) return;
      const peerTarget = peerWorkspaces[workspaceId];
      if (peerTarget?.peer_id === targetPeerId) {
        if (peerTarget.workspace.is_scratch) setWorkspaceId(peerScratchId);
        return;
      }
      setWorkspaceId(undefined);
      setHistory([]);
      setStep("workspace");
      setQuery("");
      return;
    }
    const target = workspaces[workspaceId];
    if (target?.is_scratch) {
      setWorkspaceId(null);
      return;
    }
    if (target) return;
    setWorkspaceId(undefined);
    setHistory([]);
    setStep("workspace");
    setQuery("");
  }, [workspaceId, workspaces, targetPeerId, peerScratchId, peerWorkspaces]);

  const advance = (next: Step) => {
    setHistory([...history, step]);
    setStep(next);
    setQuery("");
  };

  const choose = (option: Option | undefined) => {
    if (!option || option.disabled || action.pending) return;
    if (step === "workspace") {
      setWorkspaceId(option.id);
      advance(projectId === undefined && !targetPeerId ? "project" : "driver");
    } else if (step === "project") {
      setProjectId(option.id);
      advance("driver");
    } else if (targetPeerId) {
      if (!workspaceId) return;
      void action.run(async () => {
        const session = await store.createSession({
          workspace_id: workspaceId,
          driver_id: option.id!,
          permission_mode: permissionMode,
          ...(effectiveWorkspaceId && effectiveWorkspaceId !== peerScratchId && initialWorktreePath
            ? { worktree_path: initialWorktreePath }
            : {}),
          ...(initialTitle ? { title: initialTitle } : {}),
        });
        onCreated(session);
      });
    } else {
      if (effectiveWorkspaceId === undefined || (effectiveWorkspaceId && !workspaces[effectiveWorkspaceId])) return;
      void action.run(async () => {
        const session = await store.createSession({
          ...(effectiveWorkspaceId ? { workspace_id: effectiveWorkspaceId } : {}),
          driver_id: option.id!,
          permission_mode: permissionMode,
          ...(projectId ? { project_id: projectId } : {}),
          ...(effectiveWorkspaceId && initialWorktreePath ? { worktree_path: initialWorktreePath } : {}),
          ...(initialTitle ? { title: initialTitle } : {}),
        });
        onCreated(session);
      });
    }
  };

  const back = () => {
    const previous = history[history.length - 1];
    if (!previous) return;
    setHistory(history.slice(0, -1));
    setStep(previous);
    setQuery("");
  };

  const onKeyDown = (event: KeyboardEvent<HTMLElement>) => {
    if (event.nativeEvent.isComposing || event.keyCode === 229) return;
    if (event.target instanceof HTMLSelectElement && event.key !== "Escape") return;
    if (event.key === "Escape") {
      event.preventDefault();
      onClose();
    } else if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      if (filtered.length === 0) return;
      const delta = event.key === "ArrowDown" ? 1 : -1;
      setHighlight((current + delta + filtered.length) % filtered.length);
    } else if (event.key === "Enter") {
      event.preventDefault();
      choose(filtered[current]);
    } else if (event.key === "Backspace" && query === "") {
      event.preventDefault();
      back();
    } else if ((event.ctrlKey || event.metaKey) && /^[1-9]$/.test(event.key)) {
      event.preventDefault();
      choose(filtered[Number(event.key) - 1]);
    }
  };

  const stepLabels: Record<Step, string> = {
    workspace: t("sessionCreate.stepWorkspace", { defaultValue: "ワークスペース" }),
    project: t("sessionCreate.stepProject", { defaultValue: "プロジェクト" }),
    driver: t("sessionCreate.stepDriver", { defaultValue: "ドライバー" }),
  };
  const placeholder = t("sessionCreate.searchPlaceholder", { defaultValue: "{{step}}を検索…", step: stepLabels[step] });
  const title = t("sidebar.newSession");
  const listId = "nx-session-create-options";
  const selectedProjectName =
    targetPeerId || projectId === undefined ? undefined : projectId === null ? t("sidebar.noProject") : projects.find((p) => p.project_id === projectId)?.name;

  return (
    <div className="nx-palette-backdrop" onMouseDown={onClose}>
      <section
        className="nx-palette"
        role="dialog"
        aria-modal="true"
        aria-label={title}
        data-session-create-modal-root=""
        onMouseDown={(e) => e.stopPropagation()}
        onKeyDown={onKeyDown}
      >
        <header className="nx-palette-header">
          <span className="nx-palette-title">{title}</span>
          {peerName !== undefined && (
            <span className="nx-palette-chip" data-peer-target={targetPeerId}>
              {t("peerGroup.sessionCreatePeerHeader", { name: peerName })}
            </span>
          )}
          {effectiveWorkspaceId !== undefined && step !== "workspace" && (
            <span className="nx-palette-chip">
              {effectiveWorkspaceId === null || effectiveWorkspaceId === peerScratchId
                ? t("sidebar.noWorkspace")
                : (workspaces[effectiveWorkspaceId]?.name ?? peerWorkspaces[effectiveWorkspaceId]?.workspace.name)}
            </span>
          )}
          {selectedProjectName && step === "driver" && <span className="nx-palette-chip">{selectedProjectName}</span>}
          <span className="nx-palette-step">{stepLabels[step]}</span>
          {step === "driver" && !targetPeerId && onOpenProviderSettings && (
            <button type="button" className="nx-palette-chip nx-palette-chip-button" onClick={onOpenProviderSettings}>
              {t("sessionCreate.providerSettings")}
            </button>
          )}
        </header>
        <input
          className="nx-palette-input"
          autoFocus
          role="combobox"
          aria-expanded="true"
          aria-controls={listId}
          aria-activedescendant={current >= 0 ? `${listId}-${current}` : undefined}
          aria-label={placeholder}
          placeholder={placeholder}
          value={query}
          onChange={(e) => {
            setQuery(e.target.value);
            setHighlight(0);
          }}
        />
        <ul id={listId} className="nx-palette-list" role="listbox" aria-label={stepLabels[step]}>
          {filtered.length === 0 ? (
            <li className="side-empty">
              {step === "driver" && drivers.length === 0
                ? allDrivers.length > 0
                  ? t("sessionCreate.allDriversDisabled")
                  : t("sessions.noDrivers")
                : t("sessionCreate.noResults", { defaultValue: "一致する候補はありません。" })}
            </li>
          ) : (
            filtered.map((option, index) => (
              <li
                key={option.id ?? "none"}
                id={`${listId}-${index}`}
                role="option"
                aria-selected={index === current}
                aria-disabled={option.disabled || undefined}
                className="nx-palette-option"
                onMouseEnter={() => setHighlight(index)}
                onClick={() => choose(option)}
              >
                {option.badge}
                <span className="nx-palette-option-body">
                  <span className="nx-palette-option-label">{option.label}</span>
                  {option.sub && <span className="nx-palette-option-sub mono">{option.sub}</span>}
                </span>
                {option.status && (
                  <span className={`nx-palette-status is-${option.status.tone}`}>{option.status.label}</span>
                )}
                {index < SHORTCUT_COUNT && <kbd className="nx-palette-kbd">Ctrl+{index + 1}</kbd>}
              </li>
            ))
          )}
        </ul>
        <div className="nx-palette-permission">
          <label>
            <span>{t("sessionCreate.permissionModeLabel")}</span>
            <select value={permissionMode} onChange={(e) => setPermissionMode(e.target.value as PermissionMode)}>
              {PERMISSION_MODES.map((mode) => (
                <option key={mode} value={mode}>
                  {t(`permissionMode.${mode}`)}
                </option>
              ))}
            </select>
          </label>
          {permissionMode === "full_access" && (
            <p className="nx-palette-permission-warn" role="note">
              {t("permissionMode.full_access_warn")}
            </p>
          )}
        </div>
        {action.error && (
          <p className="form-error mono" role="alert">
            {action.error}
          </p>
        )}
        <footer className="nx-palette-guide">
          <span>
            <kbd>↑↓</kbd> {t("sessionCreate.guideMove", { defaultValue: "移動" })}
          </span>
          <span>
            <kbd>Enter</kbd> {t("sessionCreate.guideSelect", { defaultValue: "選択" })}
          </span>
          <span>
            <kbd>Backspace</kbd> {t("sessionCreate.guideBack", { defaultValue: "戻る" })}
          </span>
          <span>
            <kbd>Esc</kbd> {t("sessionCreate.guideClose", { defaultValue: "閉じる" })}
          </span>
        </footer>
      </section>
    </div>
  );
}
