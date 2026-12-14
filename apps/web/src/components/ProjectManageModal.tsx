import type { ProjectRecord } from "@nexum/rpc-types";
import { useEffect, useState, type FormEvent } from "react";
import { useTranslation } from "react-i18next";
import { useCore } from "../core-store";
import { Icon } from "./icons";
import { PROJECT_COLORS } from "./Sidebar";
import { useAction } from "./useAction";

interface ProjectManageModalProps {
  /** 未指定なら新規作成。 */
  project?: ProjectRecord;
  onClose: () => void;
}

/** プロジェクトの作成・編集（名前・カラー・説明）と、所属セッションを残す削除を行うモーダル。 */
export default function ProjectManageModal({ project, onClose }: ProjectManageModalProps) {
  const { t } = useTranslation();
  const { store } = useCore();
  const [name, setName] = useState(project?.name ?? "");
  const [color, setColor] = useState(project?.color ?? PROJECT_COLORS[0]);
  const [description, setDescription] = useState(project?.description ?? "");
  const action = useAction();
  const title = project ? t("projects.editTitle") : t("projects.createTitle");

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape" && !event.isComposing) onClose();
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [onClose]);

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    if (!name.trim()) return;
    const trimmed = description.trim();
    const ok = await action.run(() =>
      project
        ? store.updateProject({
            project_id: project.project_id,
            name: name.trim(),
            update_color: true,
            color,
            update_description: true,
            ...(trimmed ? { description: trimmed } : {}),
          })
        : store.createProject({ name: name.trim(), color, ...(trimmed ? { description: trimmed } : {}) }),
    );
    if (ok) onClose();
  };

  const remove = async () => {
    if (!project || !window.confirm(t("projects.deleteConfirm", { name: project.name }))) return;
    if (await action.run(() => store.deleteProject(project.project_id))) onClose();
  };

  return (
    <div className="nx-palette-backdrop" onMouseDown={onClose}>
      <section
        className="nx-project-modal"
        role="dialog"
        aria-modal="true"
        aria-label={title}
        data-project-manage-modal-root=""
        onMouseDown={(e) => e.stopPropagation()}
      >
        <header className="nx-project-modal-header">
          <h2>{title}</h2>
          <button type="button" className="icon-button ghost" aria-label={t("common.close")} onClick={onClose}>
            <Icon name="x" />
          </button>
        </header>
        <form className="nx-project-form" onSubmit={submit}>
          <label>
            <span>{t("projects.name")}</span>
            <input autoFocus required value={name} placeholder={t("projects.namePlaceholder")} onChange={(e) => setName(e.target.value)} />
          </label>
          <fieldset className="nx-project-colors">
            <legend>{t("projects.color")}</legend>
            {PROJECT_COLORS.map((value) => (
              <button
                key={value}
                type="button"
                className="nx-project-swatch"
                style={{ background: value }}
                aria-label={value}
                aria-pressed={color === value}
                onClick={() => setColor(value)}
              />
            ))}
          </fieldset>
          <label>
            <span>
              {t("projects.description")} <span className="muted">({t("common.optional")})</span>
            </span>
            <textarea
              rows={3}
              value={description}
              placeholder={t("projects.descriptionPlaceholder")}
              onChange={(e) => setDescription(e.target.value)}
            />
          </label>
          {action.error && (
            <p className="form-error mono" role="alert">
              {action.error}
            </p>
          )}
          <div className="nx-project-actions">
            {project && (
              <button type="button" className="button danger" disabled={action.pending} onClick={() => void remove()}>
                <Icon name="trash" />
                {t("sidebar.deleteProject")}
              </button>
            )}
            <span className="nx-sb-spacer" />
            <button type="submit" className="button primary" disabled={action.pending || !name.trim()}>
              {project ? t("projects.save") : t("common.create")}
            </button>
          </div>
        </form>
      </section>
    </div>
  );
}
