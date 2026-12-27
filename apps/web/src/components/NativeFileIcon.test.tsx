import { readFileSync } from "node:fs";
import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { AttachmentBar } from "../composer/AttachmentBar";
import { RichMessageView } from "../rich-message/RichMessageView";
import { NativeFileIcon } from "./NativeFileIcon";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

it("出力と未送信チップで同一拡張子の取得中・取得後の PNG を共有する", async () => {
  const getFileIcon = vi.fn(async () => ({ mimeType: "image/png", dataBase64: "AQ==", width: 32, height: 32 }));
  vi.stubGlobal("__NEXUM_DESKTOP_SHELL__", { getFileIcon });
  const { container } = render(
    <>
      <RichMessageView text="[実装](src/main.rs)" />
      <AttachmentBar attachments={[{ id: "1", kind: "text_file", displayName: "other.RS" }]}
        onAddFiles={vi.fn()} onRemove={vi.fn()} />
    </>,
  );
  expect(container.querySelectorAll(".fv-file-badge")).toHaveLength(2);
  await waitFor(() => expect(container.querySelectorAll(".rm-file-chip img, .nx-attachment-chip img")).toHaveLength(2));
  expect(container.querySelector(".rm-file-chip img")?.getAttribute("width")).toBe("16");
  expect(container.querySelector(".nx-attachment-chip img")?.getAttribute("width")).toBe("32");
  const next = render(<NativeFileIcon path="again.rs" />);
  await waitFor(() => expect(next.container.querySelector("img")?.getAttribute("src")).toBe("data:image/png;base64,AQ=="));
  expect(getFileIcon).toHaveBeenCalledTimes(1);
});

it("ブラウザと取得失敗時にはバッジを維持し、リモートの実体パスを渡さない", async () => {
  const { container, rerender } = render(<NativeFileIcon path="web.md" />);
  expect(container.querySelector(".fv-file-badge")?.textContent).toBe("M↓");
  const getFileIcon = vi.fn().mockRejectedValue(new Error("失敗"));
  vi.stubGlobal("__NEXUM_DESKTOP_SHELL__", { getFileIcon });
  rerender(<NativeFileIcon remote path="/remote/example.exe" />);
  await waitFor(() => expect(getFileIcon).toHaveBeenCalledWith("example.exe", false));
  expect(container.querySelector(".fv-file-icon")).toBeTruthy();
  rerender(<NativeFileIcon directory path="docs" />);
  expect(container.querySelector("svg")).toBeTruthy();
});

it("通常フォルダと各 .app のアイコンを別々に取得する", async () => {
  const getFileIcon = vi.fn().mockResolvedValue(null);
  vi.stubGlobal("__NEXUM_DESKTOP_SHELL__", { getFileIcon });
  render(
    <>
      <NativeFileIcon directory path="/docs" />
      <NativeFileIcon directory path="/Applications/A.app" />
      <NativeFileIcon directory path="/Applications/B.APP/" />
    </>,
  );
  expect(getFileIcon).toHaveBeenCalledTimes(3);
  expect(getFileIcon).toHaveBeenCalledWith("/Applications/A.app", true);
  expect(getFileIcon).toHaveBeenCalledWith("/Applications/B.APP/", true);
});

it("デコードに失敗したアイコンを破棄し、次の表示で再取得する", async () => {
  const getFileIcon = vi.fn().mockResolvedValueOnce({ dataBase64: "AA==" }).mockResolvedValue({ dataBase64: "AQ==" });
  vi.stubGlobal("__NEXUM_DESKTOP_SHELL__", { getFileIcon });
  const { container, rerender } = render(<NativeFileIcon path="broken.pdf" />);
  await waitFor(() => expect(container.querySelector("img")).toBeTruthy());
  fireEvent.error(container.querySelector("img")!);
  expect(container.querySelector(".fv-file-icon")).toBeTruthy();
  rerender(<NativeFileIcon path="other.pdf" />);
  await waitFor(() => expect(container.querySelector("img")?.getAttribute("src")).toBe("data:image/png;base64,AQ=="));
  expect(getFileIcon).toHaveBeenCalledTimes(2);
});

it("画像と動画は正方形に切り抜き、拡大時は全体を表示する", () => {
  const css = readFileSync("src/rich-message/rich-message.css", "utf8").replaceAll("\r\n", "\n");
  const rule = (selector: string) => css.split(selector + " {")[1].split("}")[0];
  const media = rule(".rm-media-thumb-img,\n.rm-media-thumb-video");
  expect(media).toContain("width: 100%");
  expect(media).toContain("height: 100%");
  expect(media).toContain("object-fit: cover");
  expect(rule(".rm-media-thumb")).toContain("width: 96px");
  expect(rule(".rm-media-thumb")).toContain("height: 96px");
  expect(rule(".rm-lightbox-media")).toContain("object-fit: contain");
});
