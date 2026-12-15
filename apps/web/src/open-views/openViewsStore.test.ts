import { beforeEach, describe, expect, it } from "vitest";
import {
  activateView,
  closeAllViews,
  closeView,
  getOpenViewsState,
  MAX_OPEN_VIEWS,
  minimizeViews,
  openBrowserView,
  openFileView,
  resetOpenViews,
  restoreViews,
  subscribeOpenViews,
  updateBrowserViewMeta,
} from "./openViewsStore";

const scope = {
  workspaceId: "ws1",
  sessionId: "ses1",
  workspaceRoot: "/repo",
};

describe("openViewsStore", () => {
  beforeEach(() => {
    resetOpenViews();
  });

  it("ファイルビューの追加・同一ファイル重複統合（行番号更新）を行う", () => {
    const id1 = openFileView({ path: "src\\App.tsx", startLine: 10 }, scope);
    expect(id1).toBe("file:ses1:src/App.tsx");
    let st = getOpenViewsState();
    expect(st.views).toHaveLength(1);
    expect(st.activeViewId).toBe(id1);
    expect(st.minimized).toBe(false);
    expect(st.views[0].title).toBe("App.tsx");
    expect(st.views[0].subtitle).toBe("src/App.tsx");

    // 同一ファイルを開くと重複追加せず行番号を更新して前面復帰する
    minimizeViews();
    expect(getOpenViewsState().minimized).toBe(true);

    const id2 = openFileView({ path: "src/App.tsx", startLine: 42, endLine: 50 }, scope);
    expect(id2).toBe(id1);
    st = getOpenViewsState();
    expect(st.views).toHaveLength(1);
    expect(st.minimized).toBe(false);
    expect(st.views[0].kind === "file" && st.views[0].target.startLine).toBe(42);
  });

  it("ブラウザービューの追加・重複統合・newTab 強制新規作成・メタ更新ができる", () => {
    const b1 = openBrowserView({ kind: "url", url: "https://github.com/org/repo" });
    const b1Dup = openBrowserView({ kind: "url", url: "https://github.com/org/repo" });
    expect(b1Dup).toBe(b1);
    expect(getOpenViewsState().views).toHaveLength(1);

    const b2 = openBrowserView({ kind: "url", url: "https://github.com/org/repo" }, { newTab: true });
    expect(b2).not.toBe(b1);
    expect(getOpenViewsState().views).toHaveLength(2);

    updateBrowserViewMeta(b2, { currentUrl: "https://docs.rs/tauri" });
    const entry = getOpenViewsState().views.find((v) => v.id === b2);
    expect(entry?.kind).toBe("browser");
    if (entry?.kind === "browser") {
      expect(entry.currentUrl).toBe("https://docs.rs/tauri");
      expect(entry.title).toBe("docs.rs");
      expect(entry.subtitle).toBe("https://docs.rs/tauri");
    }

    const local1 = openBrowserView({
      kind: "local_html",
      workspaceId: "ws1",
      sessionId: "ses1",
      path: "dist/index.html",
    });
    const local1Dup = openBrowserView({
      kind: "local_html",
      workspaceId: "ws1",
      sessionId: "ses1",
      path: "dist/index.html",
    });
    expect(local1Dup).toBe(local1);
    expect(getOpenViewsState().views).toHaveLength(3);
  });

  it("最大 24 件の上限を超えると最古の非アクティブビューから自動破棄する", () => {
    let firstId = "";
    for (let i = 0; i < MAX_OPEN_VIEWS + 5; i += 1) {
      const id = openFileView({ path: `src/file-${i}.ts` }, scope);
      if (i === 0) firstId = id;
    }
    const st = getOpenViewsState();
    expect(st.views).toHaveLength(MAX_OPEN_VIEWS);
    expect(st.views.some((v) => v.id === firstId)).toBe(false);
    expect(st.activeViewId).toBe(`file:ses1:src/file-${MAX_OPEN_VIEWS + 4}.ts`);
  });

  it("最小化・復帰・ビュー切替・個別閉鎖・全閉鎖・購読通知が正しく動作する", () => {
    let notifications = 0;
    const unsub = subscribeOpenViews(() => {
      notifications += 1;
    });

    const f1 = openFileView({ path: "src/a.ts" }, scope);
    const b1 = openBrowserView({ kind: "url", url: "https://example.com" });
    const f2 = openFileView({ path: "src/b.ts" }, scope);

    expect(getOpenViewsState().activeViewId).toBe(f2);
    minimizeViews();
    expect(getOpenViewsState().minimized).toBe(true);

    restoreViews(b1);
    expect(getOpenViewsState().minimized).toBe(false);
    expect(getOpenViewsState().activeViewId).toBe(b1);

    activateView(f1);
    expect(getOpenViewsState().activeViewId).toBe(f1);

    // アクティブビューを閉じると隣接ビューへ遷移する
    closeView(f1);
    expect(getOpenViewsState().views).toHaveLength(2);
    expect(getOpenViewsState().activeViewId).toBe(b1);

    closeAllViews();
    expect(getOpenViewsState()).toEqual({
      views: [],
      activeViewId: null,
      minimized: false,
    });
    expect(notifications).toBeGreaterThan(0);
    unsub();
  });
});
