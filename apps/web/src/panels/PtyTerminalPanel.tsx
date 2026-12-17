import "@xterm/xterm/css/xterm.css";
import "./pty-terminal.css";
import type { PtyInfo } from "@nexum/rpc-types";
import { FitAddon } from "@xterm/addon-fit";
import { Terminal, type ITheme } from "@xterm/xterm";
import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import { useAction } from "../components/useAction";
import { useCore, useCoreState } from "../core-store";
import { comparable } from "../file-viewer/fileLinkParser";
import { connectPtySocket, type PtySocket } from "../daemon-client/pty-socket";

/** `--nx-*` トークンから端末配色を組み立てる。 */
function terminalTheme(): ITheme {
  const style = getComputedStyle(document.documentElement);
  const token = (name: string) => style.getPropertyValue(name).trim();
  return {
    background: token("--nx-bg"),
    foreground: token("--nx-text"),
    cursor: token("--nx-accent"),
    cursorAccent: token("--nx-bg"),
    selectionBackground: token("--nx-accent-soft"),
    red: token("--nx-status-error"),
    green: token("--nx-status-done"),
    yellow: token("--nx-status-attention"),
    blue: token("--nx-status-running"),
    magenta: token("--nx-status-lease-wait"),
  };
}

type SocketState = { kind: "open" } | { kind: "exited"; exitCode?: number } | { kind: "disconnected" };

/**
 * `@xterm/xterm` と PTY WebSocket を接続した端末パネル。Dock から独立チャンクとして遅延ロードする。
 *
 * デーモンとの接続が `reconnecting` / `connecting` から `connected` に戻ったとき、PTY が終了していなければ
 * 旧 PTY WebSocket を閉じて張り直す（トークンが変わらない Cookie 認証などでも追従する）。旧ソケットの切断通知が
 * 再接続より後に届いても、現在のソケット以外からの通知は無視する。
 * 再接続後の初回出力はスクロールバックのスナップショットなので、画面を初期化してから書き込む。
 */
/** 再割り当てなどでワークスペースルート外になった旧 cwd は使わず、現在のルートで再起動する。 */
function restartCwd(cwd: string, root: string | undefined): string {
  if (root === undefined) return cwd;
  const current = comparable(cwd);
  const base = comparable(root);
  return current === base || current.startsWith(`${base}/`) ? cwd : root;
}

export default function PtyTerminalPanel({
  ptyId,
  onRestarted,
  onClose,
}: {
  ptyId: string;
  onRestarted: (pty: PtyInfo) => void;
  onClose: () => void;
}) {
  const { t } = useTranslation();
  const { store, connection } = useCore();
  const pty = useCoreState((s) => s.ptys[ptyId]);
  const workspace = useCoreState((s) => (pty ? s.workspaces[pty.info.workspace_id] : undefined));
  const rootMissing = workspace?.root_missing === true;
  const hydrated = useCoreState((s) => s.hydrated);
  const config = useSyncExternalStore(connection.subscribe, () => connection.getSnapshot().config);
  const present = pty !== undefined;
  const containerRef = useRef<HTMLDivElement>(null);
  const [socketState, setSocketState] = useState<SocketState>({ kind: "open" });
  const action = useAction();
  const reconnectRef = useRef<() => void>(() => {});

  useEffect(() => {
    const container = containerRef.current;
    if (!container || !config || !present) return;
    const terminal = new Terminal({
      fontFamily: getComputedStyle(document.documentElement).getPropertyValue("--nx-font-mono").trim(),
      fontSize: 12,
      cursorBlink: true,
      scrollback: 5000,
      theme: terminalTheme(),
    });
    const fit = new FitAddon();
    terminal.loadAddon(fit);
    terminal.open(container);

    let exited = false;
    let resetOnOutput = false;
    const connect = (): PtySocket => {
      setSocketState({ kind: "open" });
      const next = connectPtySocket(config, ptyId, {
        onOutput: (data) => {
          if (socket !== next) return;
          if (resetOnOutput) {
            resetOnOutput = false;
            terminal.reset();
          }
          terminal.write(data);
        },
        onExit: (exitCode) => {
          if (socket !== next) return;
          exited = true;
          setSocketState({ kind: "exited", exitCode });
        },
        onClose: () => {
          if (socket !== next) return;
          setSocketState((prev) => (prev.kind === "exited" ? prev : { kind: "disconnected" }));
        },
      });
      return next;
    };
    let socket = connect();
    terminal.onData((data) => socket.sendInput(data));
    terminal.onResize(({ cols, rows }) => socket.sendResize(cols, rows));

    const reconnect = () => {
      socket.close();
      resetOnOutput = true;
      socket = connect();
      socket.sendResize(terminal.cols, terminal.rows);
    };
    reconnectRef.current = reconnect;

    let lastStatus = connection.getSnapshot().status;
    const unsubscribe = connection.subscribe(() => {
      const previous = lastStatus;
      lastStatus = connection.getSnapshot().status;
      if (lastStatus !== "connected" || (previous !== "reconnecting" && previous !== "connecting")) return;
      if (exited || store.getState().ptys[ptyId]?.exited) return;
      reconnect();
    });

    const refit = () => {
      if (container.clientWidth === 0 || container.clientHeight === 0) return;
      try {
        fit.fit();
      } catch {
        // フォント未計測などで寸法を求められない間は現在の大きさを維持する。
      }
    };
    refit();
    socket.sendResize(terminal.cols, terminal.rows);
    const resizeObserver = new ResizeObserver(refit);
    resizeObserver.observe(container);
    const themeObserver = new MutationObserver(() => {
      terminal.options.theme = terminalTheme();
    });
    themeObserver.observe(document.documentElement, { attributes: true, attributeFilter: ["data-theme"] });

    return () => {
      unsubscribe();
      resizeObserver.disconnect();
      themeObserver.disconnect();
      socket.close();
      terminal.dispose();
      reconnectRef.current = () => {};
    };
  }, [config, connection, store, ptyId, present]);

  if (!pty) {
    return (
      <div className="panel-placeholder">
        <p>{hydrated ? t("pty.notFound") : t("pty.loading")}</p>
        {hydrated && (
          <button type="button" className="button" onClick={onClose}>
            {t("pty.close")}
          </button>
        )}
      </div>
    );
  }

  const exitCode = socketState.kind === "exited" ? socketState.exitCode : pty.exitCode;
  const exited = pty.exited || socketState.kind === "exited";
  const tone = exited ? "stopped" : socketState.kind === "disconnected" ? "attention" : "running";
  const statusLabel = exited
    ? exitCode === undefined
      ? t("pty.exitedUnknown")
      : t("pty.exited", { code: exitCode })
    : socketState.kind === "disconnected"
      ? t("pty.disconnected")
      : t("pty.running");

  const restart = () =>
    void action.run(async () => {
      const next = await store.createPty({
        workspace_id: pty.info.workspace_id,
        cwd: restartCwd(pty.info.cwd, workspace?.root_path),
        shell: pty.info.shell,
        cols: pty.info.cols,
        rows: pty.info.rows,
      });
      onRestarted(next);
    });

  return (
    <div className="pty-panel">
      <header className="pty-header">
        <Icon name="terminal" />
        <span className="pty-cwd mono">{pty.info.cwd}</span>
        <span className="tone-badge" data-tone={tone}>
          {statusLabel}
        </span>
        {!exited && socketState.kind === "disconnected" && (
          <button type="button" className="button" onClick={() => reconnectRef.current()}>
            <Icon name="refresh" />
            {t("recovery.reconnectTerminal")}
          </button>
        )}
        {exited && (
          <>
            <button type="button" className="button" disabled={action.pending || rootMissing} onClick={restart}>
              <Icon name="refresh" />
              {t("recovery.restartTerminal")}
            </button>
            <button type="button" className="button" onClick={onClose}>
              <Icon name="x" />
              {t("pty.close")}
            </button>
          </>
        )}
      </header>
      {action.error && (
        <p className="form-error mono" role="alert">
          {action.error}
        </p>
      )}
      <div ref={containerRef} className="pty-surface" />
    </div>
  );
}
