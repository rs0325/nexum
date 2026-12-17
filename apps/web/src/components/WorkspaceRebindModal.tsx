import type { WorkspaceRecord } from "@nexum/rpc-types";
import { useState, type FormEvent } from "react";
import { useTranslation } from "react-i18next";
import { useCore } from "../core-store";
import { DaemonRpcError } from "../daemon-client/http";
import { formatUserErrorMessage } from "../errors/formatUserError";
import { Modal } from "../views/RemotePwaShared";
import { PathPickerInput } from "./PathPickerInput";
import { useAction } from "./useAction";

const DUPLICATE_ROOT_PATTERN = /root_path|already (?:exists|registered)|duplicate/i;

/** 登録済みディレクトリとの重複による Conflict だけを専用の案内へ置き換える。 */
function isDuplicateRootConflict(failure: unknown): boolean {
  return (
    failure instanceof DaemonRpcError &&
    failure.rpcError.code === "conflict" &&
    DUPLICATE_ROOT_PATTERN.test(failure.rpcError.message)
  );
}

/**
 * 消失したワークスペースのディレクトリを再指定するモーダル。
 * 既存のセッション履歴は保持したまま `workspace.rebind` で紐づけだけを更新する。
 */
export default function WorkspaceRebindModal({ workspace, onClose }: { workspace: WorkspaceRecord; onClose: () => void }) {
  const { t } = useTranslation();
  const { store } = useCore();
  const [path, setPath] = useState("");
  const [updateName, setUpdateName] = useState(false);
  const action = useAction();
  const failure = action.failure;
  const error = isDuplicateRootConflict(failure)
    ? t("workspaceMissing.conflictHint")
    : failure === null
      ? null
      : formatUserErrorMessage(failure);
  const close = () => {
    if (!action.pending) onClose();
  };

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    if (!path.trim()) return;
    const ok = await action.run(() =>
      store.rebindWorkspace({
        workspace_id: workspace.workspace_id,
        new_root_path: path.trim(),
        ...(updateName ? { update_name: true } : {}),
      }),
    );
    if (ok) onClose();
  };

  return (
    <Modal title={t("workspaceMissing.modalTitle")} onClose={close}>
      <form className="side-form" data-workspace-rebind-modal-root="" onSubmit={submit}>
        <p className="muted">{t("workspaceMissing.modalDescription")}</p>
        <p>
          <strong>{workspace.name}</strong>
        </p>
        <label>
          <span>{t("workspaceMissing.previousPathLabel")}</span>
          <input className="mono" value={workspace.root_path} readOnly />
        </label>
        <PathPickerInput
          label={t("workspaceMissing.newPathLabel")}
          mode="directory"
          required
          mono
          value={path}
          placeholder={t("workspaceMissing.newPathPlaceholder")}
          browseLabel={t("workspaceMissing.browseButton")}
          onChange={setPath}
        />
        <label className="checkbox">
          <input type="checkbox" checked={updateName} onChange={(e) => setUpdateName(e.target.checked)} />
          {t("workspaceMissing.updateNameLabel")}
        </label>
        {error && (
          <p className="form-error" role="alert">
            {error}
          </p>
        )}
        <div className="panel-placeholder-actions">
          <button type="button" className="button" disabled={action.pending} onClick={close}>
            {t("workspaceMissing.cancel")}
          </button>
          <button type="submit" className="button primary" disabled={action.pending || !path.trim()}>
            {t(action.pending ? "workspaceMissing.submitting" : "workspaceMissing.submit")}
          </button>
        </div>
      </form>
    </Modal>
  );
}
