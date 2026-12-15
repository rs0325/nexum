import type { WorkspaceRecord } from "@nexum/rpc-types";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import type { RpcCaller } from "../daemon-client/rpc-methods";
import { GithubInspectorTab } from "../right-pane/GithubInspectorTab";
import type { NewSessionRequest } from "../right-pane/types";
import { Modal } from "../views/RemotePwaShared";
import "../right-pane/right-inspector.css";

/**
 * GitHub モーダルの入力。`initialWorkspaceId` が一覧に無ければ先頭のワークスペースを表示する。
 * `onRequestNewSession` は Issue からのセッション作成要求で、要求後にモーダルを閉じる。
 * `onOpenUrl` は Issue リンクの左クリックの委譲先（統合ブラウザー等）。
 */
export interface GithubModalProps {
  workspaces: WorkspaceRecord[];
  initialWorkspaceId?: string | null;
  rpc: RpcCaller;
  onRequestNewSession: (request: NewSessionRequest) => void;
  onOpenUrl?: (url: string) => void;
  onClose: () => void;
}

/** ワークスペース切替付きの GitHub マイルストーン・Issue モーダル。`React.lazy` 前提で default export する。 */
export function GithubModal({ workspaces, initialWorkspaceId, rpc, onRequestNewSession, onOpenUrl, onClose }: GithubModalProps) {
  const { t } = useTranslation();
  const [selectedId, setSelectedId] = useState(initialWorkspaceId ?? "");
  const workspace = workspaces.find((item) => item.workspace_id === selectedId) ?? workspaces[0] ?? null;

  return (
    <Modal title={t("githubModal.title")} onClose={onClose}>
      <div className="nx-gh-modal" data-github-modal-root="true">
        {workspaces.length > 1 && (
          <label className="nx-gh-modal-picker">
            {t("githubModal.workspaceLabel")}
            <select value={workspace?.workspace_id ?? ""} onChange={(event) => setSelectedId(event.target.value)}>
              {workspaces.map((item) => (
                <option key={item.workspace_id} value={item.workspace_id}>
                  {item.name}
                </option>
              ))}
            </select>
          </label>
        )}
        <GithubInspectorTab
          key={workspace?.workspace_id}
          workspace={workspace}
          rpc={rpc}
          actions={{
            requestNewSession: (request) => {
              onRequestNewSession(request);
              onClose();
            },
          }}
          onOpenUrl={onOpenUrl}
        />
      </div>
    </Modal>
  );
}

export default GithubModal;
