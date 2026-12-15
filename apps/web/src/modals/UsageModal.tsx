import type { SessionSummary, WorkspaceRecord } from "@nexum/rpc-types";
import { useTranslation } from "react-i18next";
import type { RpcCaller } from "../daemon-client/rpc-methods";
import { UsageQuotaTab } from "../right-pane/UsageQuotaTab";
import { Modal } from "../views/RemotePwaShared";
import "../right-pane/right-inspector.css";
import "./usage-modal.css";

/**
 * 使用量・上限モーダルの入力。
 * `sessions` はセッション別内訳のモデル・Effort 表示に、`contextUsedTokens` は直近ターンのコンテキスト占有トークン数
 * （未取得なら省略）に使う。`onOpenSession` を渡すとセッション別内訳の行から該当セッションへ遷移し、モーダルを閉じる。
 */
export interface UsageModalProps {
  workspace: WorkspaceRecord | null;
  activeSessionId?: string | null;
  sessions?: SessionSummary[];
  contextUsedTokens?: number | null;
  rpc: RpcCaller;
  onClose: () => void;
  onOpenSession?: (sessionId: string, workspaceId: string) => void;
}

/** 使用量・上限の純 SVG グラフ表示モーダル。`React.lazy` で遅延読み込みする前提で default export する。 */
export function UsageModal({ onClose, onOpenSession, ...rest }: UsageModalProps) {
  const { t } = useTranslation();
  return (
    <Modal title={t("usageModal.title")} onClose={onClose}>
      <div className="nx-usage-modal" data-usage-modal-root="true">
        <UsageQuotaTab
          {...rest}
          onOpenSession={
            onOpenSession &&
            ((sessionId, workspaceId) => {
              onOpenSession(sessionId, workspaceId);
              onClose();
            })
          }
        />
      </div>
    </Modal>
  );
}

export default UsageModal;
