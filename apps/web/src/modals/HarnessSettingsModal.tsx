import { lazy, Suspense, useCallback, useRef } from "react";
import { useTranslation } from "react-i18next";
import { Modal } from "../views/RemotePwaShared";
import "../right-pane/right-inspector.css";

const HarnessStudioView = lazy(() => import("../views/HarnessStudioView"));

/** `HarnessStudioView` が未保存変更時にエディタ見出しへ表示する「未保存」タグ。 */
const DIRTY_MARKER_SELECTOR = '.hs-main-header .tag[data-tone="attention"]';

/**
 * 「ハーネス設定」モーダル。既存の `HarnessStudioView` を遅延読み込みして大モーダルにホストする。
 * 未保存変更がある状態で閉じようとした場合は破棄確認を出し、拒否されたら閉じない。
 */
export function HarnessSettingsModal({ workspaceId, onClose }: { workspaceId: string | null; onClose: () => void }) {
  const { t } = useTranslation();
  const rootRef = useRef<HTMLDivElement>(null);
  const requestClose = useCallback(() => {
    if (rootRef.current?.querySelector(DIRTY_MARKER_SELECTOR) && !window.confirm(t("harnessModal.discardCloseConfirm"))) {
      return;
    }
    onClose();
  }, [onClose, t]);

  return (
    <Modal title={t("harnessModal.title")} onClose={requestClose}>
      <div ref={rootRef} className="nx-harness-modal">
        {workspaceId ? (
          <Suspense fallback={null}>
            <HarnessStudioView key={workspaceId} workspaceId={workspaceId} />
          </Suspense>
        ) : (
          <p>{t("dock.noWorkspaceTitle")}</p>
        )}
      </div>
    </Modal>
  );
}

export default HarnessSettingsModal;
