import { Component, type ReactNode } from "react";
import { useTranslation } from "react-i18next";

interface ErrorBoundaryProps {
  /** `app` は再読み込み・接続リセット、`panel` は再試行・パネルを閉じる操作を出す。 */
  scope: "app" | "panel";
  /** 値が変わると失敗状態を解除して子を再描画する（パネル ID 等）。 */
  resetKey?: string;
  /** 指定するとモーダル内の失敗として、回復画面をこの名前のダイアログに重ねて表示する。 */
  dialogLabel?: string;
  onClosePanel?: () => void;
  onResetConnection?: () => void;
  children: ReactNode;
}

interface ErrorBoundaryState {
  failed: boolean;
  resetKey?: string;
}

/**
 * 描画中の例外を捕捉し、内部情報（スタックトレース・例外文言）を出さずに翻訳済みの回復画面へ置き換える。
 */
export class ErrorBoundary extends Component<ErrorBoundaryProps, ErrorBoundaryState> {
  state: ErrorBoundaryState = { failed: false, resetKey: this.props.resetKey };

  static getDerivedStateFromError(): Partial<ErrorBoundaryState> {
    return { failed: true };
  }

  static getDerivedStateFromProps(props: ErrorBoundaryProps, state: ErrorBoundaryState): Partial<ErrorBoundaryState> | null {
    return props.resetKey === state.resetKey ? null : { failed: false, resetKey: props.resetKey };
  }

  private retry = () => this.setState({ failed: false });

  private resetConnection = () => {
    this.props.onResetConnection?.();
    this.retry();
  };

  render() {
    if (!this.state.failed) return this.props.children;
    const { dialogLabel, onClosePanel } = this.props;
    const fallback = (
      <Fallback
        scope={this.props.scope}
        onRetry={this.retry}
        onClosePanel={onClosePanel}
        onResetConnection={this.props.onResetConnection && this.resetConnection}
      />
    );
    if (dialogLabel === undefined) return fallback;
    return (
      <div className="rpwa-backdrop" onClick={onClosePanel}>
        <section
          className="rpwa-modal"
          role="dialog"
          aria-modal="true"
          aria-label={dialogLabel}
          onClick={(event) => event.stopPropagation()}
        >
          {fallback}
        </section>
      </div>
    );
  }
}

function Fallback({
  scope,
  onRetry,
  onClosePanel,
  onResetConnection,
}: {
  scope: "app" | "panel";
  onRetry: () => void;
  onClosePanel?: () => void;
  onResetConnection?: () => void;
}) {
  const { t } = useTranslation();
  const app = scope === "app";
  return (
    <div className="panel-placeholder" role="alert" data-error-boundary={scope}>
      <h2>{t(app ? "errorBoundary.appTitle" : "errorBoundary.panelTitle")}</h2>
      <p className="muted">{t(app ? "errorBoundary.appBody" : "errorBoundary.panelBody")}</p>
      <div className="panel-placeholder-actions">
        {app ? (
          <button type="button" className="button primary" onClick={() => window.location.reload()}>
            {t("errorBoundary.reload")}
          </button>
        ) : (
          <button type="button" className="button primary" onClick={onRetry}>
            {t("errorBoundary.retry")}
          </button>
        )}
        {onResetConnection && (
          <button type="button" className="button" onClick={onResetConnection}>
            {t("errorBoundary.resetConnection")}
          </button>
        )}
        {onClosePanel && (
          <button type="button" className="button" onClick={onClosePanel}>
            {t("errorBoundary.closePanel")}
          </button>
        )}
      </div>
    </div>
  );
}
