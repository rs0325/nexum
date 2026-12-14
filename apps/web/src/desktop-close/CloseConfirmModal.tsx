import "./close-confirm-modal.css";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { Icon, type IconName } from "../components/icons";
import { useAction } from "../components/useAction";
import { FailureNotice, Modal } from "../views/RemotePwaShared";
import { executeCloseAction } from "./desktopCloseBridge";

const CHOICES: { action: DesktopCloseAction; label: string; icon: IconName }[] = [
  { action: "tray", label: "closeConfirm.tray", icon: "winMinimize" },
  { action: "quit_app", label: "closeConfirm.quitApp", icon: "winClose" },
  { action: "quit_all", label: "closeConfirm.quitAll", icon: "stop" },
];

/** ウィンドウ `×` 押下時に閉じ方を選ばせるダイアログ。選んだ動作を実行してから閉じる。 */
export default function CloseConfirmModal({ onClose }: { onClose: () => void }) {
  const { t } = useTranslation();
  const [remember, setRemember] = useState(false);
  const action = useAction();
  const choose = async (choice: DesktopCloseAction) => {
    if (await action.run(() => executeCloseAction(choice, remember))) onClose();
  };
  return (
    <Modal title={t("closeConfirm.title")} onClose={onClose}>
      <div className="close-confirm" data-close-confirm-modal-root="">
        <p className="muted">{t("closeConfirm.body")}</p>
        <div className="close-confirm-choices">
          {CHOICES.map((choice) => (
            <button
              key={choice.action}
              type="button"
              className="close-confirm-choice"
              data-action={choice.action}
              disabled={action.pending}
              onClick={() => void choose(choice.action)}
            >
              <Icon name={choice.icon} />
              <span>{t(choice.label)}</span>
            </button>
          ))}
        </div>
        <label className="close-confirm-remember">
          <input type="checkbox" checked={remember} disabled={action.pending} onChange={(e) => setRemember(e.target.checked)} />
          {t("closeConfirm.rememberChoice")}
        </label>
        {action.failure !== null && <FailureNotice failure={action.failure} />}
        <div className="close-confirm-footer">
          <button type="button" className="button" disabled={action.pending} onClick={onClose}>
            {t("closeConfirm.cancel")}
          </button>
        </div>
      </div>
    </Modal>
  );
}
