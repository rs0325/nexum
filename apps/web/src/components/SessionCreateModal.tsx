import type { SessionSummary } from "@nexum/rpc-types";
import { useEffect, useMemo, useState, type KeyboardEvent, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { useCore, useCoreState } from "../core-store";
import { ModelIcon } from "./icons";
import { colorFor, Monogram } from "./Sidebar";
import { useAction } from "./useAction";

type Step = "workspace" | "project" | "driver";

interface Option {
  id: string | null;
  label: string;
  sub?: string;
  disabled?: boolean;
  badge: ReactNode;
}

interface SessionCreateModalProps {
  initialWorkspaceId?: string;
  /** `null` は「プロジェクトなし」を選択済みとして扱い、プロジェクト選択を飛ばす。 */
  initialProjectId?: string | null;
  /** 作成するセッションの worktree と題名の初期値（右ペインのワークツリー・Issue から起動した場合）。 */
  initialWorktreePath?: string;
  initialTitle?: string;
  onClose: () => void;
  onCreated: (session: SessionSummary) => void;
}

const SHORTCUT_COUNT = 9;

/** ワークスペース → プロジェクト → ドライバーを順に選び、選び終えた時点でセッションを作るコマンドパレット。 */
export default function SessionCreateModal({
  initialWorkspaceId,
  initialProjectId,
  initialWorktreePath,
  initialTitle,
  onClose,
  onCreated,
}: SessionCreateModalProps) {
  const { t } = useTranslation();
  const { store } = useCore();
  const workspaces = useCoreState((s) => s.workspaces);
  const workspaceOrder = useCoreState((s) => s.workspaceOrder);
  const activeId = useCoreState((s) => s.activeWorkspaceId);
  const projects = useCoreState((s) => s.projects);
  const drivers = useCoreState((s) => s.drivers);
  const [workspaceId, setWorkspaceId] = useState(initialWorkspaceId);
  const [projectId, setProjectId] = useState(initialProjectId);
  const [history, setHistory] = useState<Step[]>([]);
  const [step, setStep] = useState<Step>(() =>
    !initialWorkspaceId ? "workspace" : initialProjectId === undefined ? "project" : "driver",
  );
  const [query, setQuery] = useState("");
  const [highlight, setHighlight] = useState(0);
  const action = useAction();

  const options = useMemo<Option[]>(() => {
    if (step === "workspace") {
      return workspaceOrder.map((id) => ({
        id,
        label: workspaces[id].name,
        sub: workspaces[id].root_path,
        badge: <Monogram name={workspaces[id].name} color={colorFor(id)} />,
      }));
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
    return drivers.map((driver) => ({
      id: driver.driver_id,
      label: driver.availability.available ? driver.display_name : `${driver.display_name} (${t("sessions.unavailable")})`,
      sub: driver.driver_id,
      disabled: !driver.availability.available,
      badge: <ModelIcon driverId={driver.driver_id} size={22} />,
    }));
  }, [step, workspaceOrder, workspaces, projects, drivers, t]);

  const filtered = useMemo(() => {
    const needle = query.trim().toLowerCase();
    return needle ? options.filter((o) => `${o.label}\n${o.sub ?? ""}`.toLowerCase().includes(needle)) : options;
  }, [options, query]);
  const current = Math.min(highlight, filtered.length - 1);

  // 段階が変わったら、選択済みの値（なければ最初の選択可能な候補）を強調する。
  useEffect(() => {
    const selected = step === "workspace" ? (workspaceId ?? activeId) : step === "project" ? projectId : undefined;
    const index = options.findIndex((o) => (selected !== undefined ? o.id === selected : !o.disabled));
    setHighlight(Math.max(0, index));
  }, [step, options, workspaceId, projectId, activeId]);

  // 選択済みのワークスペースが削除されたら、ワークスペース選択からやり直す。
  useEffect(() => {
    if (!workspaceId || workspaces[workspaceId]) return;
    setWorkspaceId(undefined);
    setHistory([]);
    setStep("workspace");
    setQuery("");
  }, [workspaceId, workspaces]);

  const advance = (next: Step) => {
    setHistory([...history, step]);
    setStep(next);
    setQuery("");
  };

  const choose = (option: Option | undefined) => {
    if (!option || option.disabled || action.pending) return;
    if (step === "workspace") {
      setWorkspaceId(option.id!);
      advance(projectId === undefined ? "project" : "driver");
    } else if (step === "project") {
      setProjectId(option.id);
      advance("driver");
    } else {
      if (!workspaceId || !workspaces[workspaceId]) return;
      void action.run(async () => {
        const session = await store.createSession({
          workspace_id: workspaceId,
          driver_id: option.id!,
          ...(projectId ? { project_id: projectId } : {}),
          ...(initialWorktreePath ? { worktree_path: initialWorktreePath } : {}),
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
    projectId === undefined ? undefined : projectId === null ? t("sidebar.noProject") : projects.find((p) => p.project_id === projectId)?.name;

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
          {workspaceId && step !== "workspace" && <span className="nx-palette-chip">{workspaces[workspaceId]?.name}</span>}
          {selectedProjectName && step === "driver" && <span className="nx-palette-chip">{selectedProjectName}</span>}
          <span className="nx-palette-step">{stepLabels[step]}</span>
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
              {step === "workspace" && workspaceOrder.length === 0
                ? t("workspaces.empty")
                : step === "driver" && drivers.length === 0
                  ? t("sessions.noDrivers")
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
                {index < SHORTCUT_COUNT && <kbd className="nx-palette-kbd">Ctrl+{index + 1}</kbd>}
              </li>
            ))
          )}
        </ul>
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
