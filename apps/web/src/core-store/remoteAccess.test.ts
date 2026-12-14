import type {
  DaemonEvent,
  ImportedSessionRecord,
  PasskeyDeviceRecord,
  PushSubscriptionSummary,
  SessionSummary,
} from "@nexum/rpc-types";
import { describe, expect, it } from "vitest";
import type { RpcCaller } from "../daemon-client";
import { CoreStore } from "./coreStore";

function device(id: string, overrides: Partial<PasskeyDeviceRecord> = {}): PasskeyDeviceRecord {
  return {
    device_id: id,
    device_name: `phone ${id}`,
    rp_id: "host.example.ts.net",
    aaguid: "00000000-0000-0000-0000-000000000000",
    transports: ["internal"],
    created_at_ms: 1,
    active_session_count: 1,
    ...overrides,
  };
}

function subscription(id: string, deviceId?: string): PushSubscriptionSummary {
  return {
    subscription_id: id,
    device_id: deviceId,
    endpoint_masked: `push.example…${id}`,
    enabled_kinds: ["tool_approval"],
    created_at_ms: 1,
    updated_at_ms: 1,
    consecutive_failures: 0,
  };
}

const imported: SessionSummary = {
  session_id: "s-imported",
  workspace_id: "w1",
  driver_id: "claude-cli",
  title: "Imported chat",
  status: "idle",
  target: { kind: "local", working_dir: "/w" },
  sort_order: 0,
  project_sort_order: 0,
  created_at_ms: 1,
  updated_at_ms: 1,
};

const importRecord: ImportedSessionRecord = {
  import_id: "i1",
  session_id: imported.session_id,
  workspace_id: "w1",
  source_kind: "claude_code",
  source_session_key: "k1",
  source_file_sha256: "00",
  source_display_hint: "~/.claude/projects/x.jsonl",
  native_resume_supported: true,
  imported_turn_count: 2,
  imported_message_count: 4,
  imported_event_count: 4,
  imported_at_ms: 1,
};

async function hydratedStore(handlers: Record<string, (params: unknown) => unknown> = {}) {
  const all: Record<string, (params: unknown) => unknown> = {
    "workspace.list": () => ({
      workspaces: [{ workspace_id: "w1", name: "repo", root_path: "/w", is_git_repo: false, created_at_ms: 1, updated_at_ms: 1 }],
    }),
    "driver.list": () => ({ drivers: [] }),
    "session.list": () => ({ sessions: [] }),
    "pty.list": () => ({ ptys: [] }),
    "attention.list": () => ({ items: [] }),
    "worktree.list": () => ({ worktrees: [] }),
    "workflow.list": () => ({ runs: [] }),
    ...handlers,
  };
  const rpc = (async (method: string, params?: unknown) => all[method](params)) as RpcCaller;
  const store = new CoreStore(rpc);
  store.onEnvelope({ seq_id: 1, timestamp_ms: 1, event: { type: "connected", server_version: "0.6", current_seq_id: 1 } });
  await new Promise((resolve) => setTimeout(resolve, 0));
  let seq = 1;
  const emit = (event: DaemonEvent, seqId = ++seq) => store.onEnvelope({ seq_id: seqId, timestamp_ms: seqId, event });
  return { store, emit };
}

describe("CoreStore M5 同期", () => {
  it("端末のペアリング・失効を冪等に反映し、失効端末の Web Push 購読も取り除く", async () => {
    const { store, emit } = await hydratedStore({
      "remote_access.device.list": () => ({
        devices: [device("d1"), device("old", { revoked_at_ms: 5 })],
        current_device_id: "d1",
      }),
      "push.subscription.list": () => ({ subscriptions: [subscription("p1", "d2"), subscription("p2", "d1")] }),
    });
    await store.loadRemoteDevices();
    await store.loadPushSubscriptions();
    expect(store.getState().remoteDevices.map((d) => d.device_id)).toEqual(["d1"]);
    expect(store.getState().currentDeviceId).toBe("d1");

    emit({ type: "remote_device_paired", device: device("d2") }, 10);
    emit({ type: "remote_device_paired", device: device("d2", { device_name: "stale" }) }, 10);
    expect(store.getState().remoteDevices.map((d) => d.device_name)).toEqual(["phone d1", "phone d2"]);

    emit({ type: "remote_device_revoked", device_id: "d2" }, 11);
    emit({ type: "remote_device_revoked", device_id: "d2" }, 12);
    expect(store.getState().remoteDevices.map((d) => d.device_id)).toEqual(["d1"]);
    expect(store.getState().pushSubscriptions.map((s) => s.subscription_id)).toEqual(["p2"]);
  });

  it("Web Push 購読の更新・削除イベントを一覧へ反映する", async () => {
    const { store, emit } = await hydratedStore();
    emit({ type: "push_subscription_updated", subscription: subscription("p1") });
    emit({ type: "push_subscription_updated", subscription: { ...subscription("p1"), consecutive_failures: 2 } });
    expect(store.getState().pushSubscriptions).toEqual([{ ...subscription("p1"), consecutive_failures: 2 }]);

    emit({ type: "push_subscription_removed", subscription_id: "p1", reason: "gone" });
    emit({ type: "push_subscription_removed", subscription_id: "p1", reason: "gone" });
    expect(store.getState().pushSubscriptions).toEqual([]);
  });

  it("session_imported でセッションを追加し、削除済みワークスペース宛ては無視する", async () => {
    const { store, emit } = await hydratedStore();
    emit({ type: "session_imported", import_record: importRecord, session: imported });
    expect(store.getState().sessions["s-imported"]).toEqual(imported);

    emit({ type: "workspace_deleted", workspace_id: "w1" });
    emit({ type: "session_imported", import_record: importRecord, session: { ...imported, session_id: "s2" } });
    expect(store.getState().sessions).toEqual({});
  });

  it("取り込みとフォークの結果をセッション一覧へ即時反映する", async () => {
    const forked = { ...imported, session_id: "s-fork", driver_id: "mock", parent_session_id: "s-imported" };
    const { store } = await hydratedStore({
      "import.execute": () => ({
        import_record: importRecord,
        session: imported,
        workspace: { workspace_id: "w1", name: "repo", root_path: "/w", is_git_repo: false, created_at_ms: 1, updated_at_ms: 1 },
        workspace_created: false,
        continuation_mode: "native_resume",
      }),
      "session.fork": () => forked,
    });
    await store.importSession({ source_kind: "claude_code", source_path: "/x.jsonl", source_session_key: "k1" });
    await store.forkSession({ source_session_id: "s-imported", target_driver_id: "mock" });
    expect(Object.keys(store.getState().sessions).sort()).toEqual(["s-fork", "s-imported"]);
  });
});
