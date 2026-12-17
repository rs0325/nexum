import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import i18n from "../i18n";
import { ErrorBoundary } from "./ErrorBoundary";

const control = { fail: true };

function Boom() {
  if (control.fail) throw new Error("secret-internal-detail at C:\\Users\\someone\\file.ts:1:2");
  return <p>復帰しました</p>;
}

describe("ErrorBoundary", () => {
  beforeEach(async () => {
    control.fail = true;
    await i18n.changeLanguage("ja");
    // React は捕捉済みの例外も console.error へ出すため、テスト出力から除外する。
    vi.spyOn(console, "error").mockImplementation(() => {});
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("パネル範囲では内部情報を出さず、再試行とパネルを閉じる操作を出す", () => {
    const onClosePanel = vi.fn();
    render(
      <ErrorBoundary scope="panel" onClosePanel={onClosePanel}>
        <Boom />
      </ErrorBoundary>,
    );

    const alert = screen.getByRole("alert");
    expect(alert.textContent).toContain("このパネルの表示中に問題が発生しました");
    expect(alert.textContent).not.toContain("secret-internal-detail");
    expect(alert.textContent).not.toContain("file.ts");

    fireEvent.click(screen.getByRole("button", { name: "パネルを閉じる" }));
    expect(onClosePanel).toHaveBeenCalledTimes(1);

    control.fail = false;
    fireEvent.click(screen.getByRole("button", { name: "再試行" }));
    expect(screen.getByText("復帰しました")).toBeTruthy();
  });

  it("resetKey が変わると失敗状態を解除する", () => {
    const { rerender } = render(
      <ErrorBoundary scope="panel" resetKey="session:a">
        <Boom />
      </ErrorBoundary>,
    );
    expect(screen.getByRole("alert")).toBeTruthy();

    control.fail = false;
    rerender(
      <ErrorBoundary scope="panel" resetKey="session:b">
        <Boom />
      </ErrorBoundary>,
    );
    expect(screen.getByText("復帰しました")).toBeTruthy();
  });

  it("アプリ範囲では再読み込みと接続リセットを出し、接続リセット後に再描画する", () => {
    const onResetConnection = vi.fn(() => {
      control.fail = false;
    });
    render(
      <ErrorBoundary scope="app" onResetConnection={onResetConnection}>
        <Boom />
      </ErrorBoundary>,
    );

    expect(screen.getByRole("alert").textContent).toContain("画面の表示中に問題が発生しました");
    expect(screen.getByRole("button", { name: "再読み込み" })).toBeTruthy();
    expect(screen.queryByRole("button", { name: "パネルを閉じる" })).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "接続をリセット" }));
    expect(onResetConnection).toHaveBeenCalledTimes(1);
    expect(screen.getByText("復帰しました")).toBeTruthy();
  });

  it("ダイアログ名を指定するとモーダル上に回復画面を重ね、背景クリックで閉じられる", () => {
    const onClosePanel = vi.fn();
    render(
      <ErrorBoundary scope="panel" dialogLabel="設定" onClosePanel={onClosePanel}>
        <Boom />
      </ErrorBoundary>,
    );

    const dialog = screen.getByRole("dialog", { name: "設定" });
    expect(dialog.querySelector("[role='alert']")).toBeTruthy();
    fireEvent.click(dialog);
    expect(onClosePanel).not.toHaveBeenCalled();
    fireEvent.click(dialog.parentElement as HTMLElement);
    expect(onClosePanel).toHaveBeenCalledTimes(1);
  });
});
