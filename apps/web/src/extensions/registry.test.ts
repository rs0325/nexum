import { afterEach, describe, expect, it } from "vitest";
import {
  getCanvasNodeExtension,
  getDockPanelExtension,
  listCanvasNodeExtensions,
  listDockPanelExtensions,
  registerCanvasNodeExtension,
  registerDockPanelExtension,
  unregisterCanvasNodeExtension,
  unregisterDockPanelExtension,
} from "./registry";

const Panel = () => null;
const OtherPanel = () => null;
const Node = () => null;

describe("extensions registry", () => {
  afterEach(() => {
    unregisterDockPanelExtension("notes");
    unregisterCanvasNodeExtension("gate");
  });

  it("カスタム Dock パネルを登録・取得・置換・解除できる", () => {
    registerDockPanelExtension({ panelTypeId: "notes", title: "Notes", component: Panel });
    expect(getDockPanelExtension("notes")?.component).toBe(Panel);
    expect(listDockPanelExtensions().map((ext) => ext.panelTypeId)).toEqual(["notes"]);

    registerDockPanelExtension({ panelTypeId: "notes", title: "Notes 2", component: OtherPanel });
    expect(listDockPanelExtensions()).toHaveLength(1);
    expect(getDockPanelExtension("notes")?.title).toBe("Notes 2");

    unregisterDockPanelExtension("notes");
    expect(getDockPanelExtension("notes")).toBeUndefined();
    expect(listDockPanelExtensions()).toEqual([]);
  });

  it("カスタム Canvas ノードを登録・取得・解除できる", () => {
    registerCanvasNodeExtension({ nodeType: "gate", component: Node });
    expect(getCanvasNodeExtension("gate")?.component).toBe(Node);
    expect(listCanvasNodeExtensions().map((ext) => ext.nodeType)).toEqual(["gate"]);

    unregisterCanvasNodeExtension("gate");
    expect(getCanvasNodeExtension("gate")).toBeUndefined();
    expect(listCanvasNodeExtensions()).toEqual([]);
  });
});
