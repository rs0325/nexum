import type { CloudPresetDescriptor, LeaseRevokeResult } from "@nexum/rpc-types";
import { act, cleanup, fireEvent, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { DaemonRpcError } from "../daemon-client/http";
import LeaseMonitorPanel from "./LeaseMonitorPanel";
import { auditLog, deferred, lease, mountPanel, settle, target } from "./remoteTestSupport";

const colab: CloudPresetDescriptor = {
  preset_id: "colab-enterprise",
  display_name: "Colab Enterprise",
  description: "",
  auth_layer: "api_key_or_iam",
  required_binaries: ["gcloud"],
  available: true,
  missing_binaries: [],
  profiles: [
    {
      profile_id: "colab-enterprise-iap",
      display_name: "IAP",
      transport: "gcp_iap",
      supports_sftp: true,
      command: "gcloud",
      args_template: [],
      required_params: ["instance", "project"],
      default_port: 22,
    },
  ],
  unsupported_notice_i18n_key: "clouds.colabFreeUnsupported",
};

const baseHandlers = {
  "remote.preset.list": () => ({ presets: [colab] }),
  "remote.audit.list": () => ({ entries: [], has_more: false }),
};

const input = (label: string) => screen.getByLabelText(label) as HTMLInputElement;

describe("LeaseMonitorPanel", () => {
  afterEach(cleanup);

  it("クラウドプリセットを選ぶと無料 Colab 非対応バナーを出し、パスフレーズは送信時に入力欄から消してストアに残さない", async () => {
    const { store, callsOf } = await mountPanel(
      {
        ...baseHandlers,
        "remote.target.create": (params) => {
          const { passphrase: _secret, ...rest } = params as Record<string, unknown>;
          return target("t9", { ...(rest as object), workspace_id: "w1" });
        },
      },
      <LeaseMonitorPanel workspaceId="w1" />,
    );
    fireEvent.click(screen.getByRole("button", { name: "ターゲットを追加" }));
    const form = screen.getByRole("form", { name: "ターゲットを追加" });
    expect(within(form).queryByRole("note")).toBeNull();

    fireEvent.change(input("接続方式"), { target: { value: "preset:colab-enterprise:colab-enterprise-iap" } });
    expect(within(form).getByRole("note").textContent).toContain("無料版 Google Colab");
    fireEvent.change(input("名前"), { target: { value: "colab" } });
    fireEvent.change(input("ホスト"), { target: { value: "runtime-1" } });
    fireEvent.change(input("OS ユーザー"), { target: { value: "jupyter" } });
    fireEvent.change(input("instance"), { target: { value: "vm-1" } });
    fireEvent.change(input("project"), { target: { value: "proj" } });
    fireEvent.change(input("認証"), { target: { value: "private_key_file" } });
    fireEvent.change(input("秘密鍵のパス"), { target: { value: "~/.ssh/id_ed25519" } });
    const passphrase = input("パスフレーズ");
    expect(passphrase.type).toBe("password");
    expect(passphrase.autocomplete).toBe("off");
    fireEvent.change(passphrase, { target: { value: "s3cret-pass" } });
    fireEvent.submit(form);
    expect(passphrase.value).toBe("");
    await settle();

    expect(callsOf("remote.target.create")).toEqual([
      expect.objectContaining({
        workspace_id: "w1",
        transport: "gcp_iap",
        cloud_preset_id: "colab-enterprise",
        cloud_params: { instance: "vm-1", project: "proj" },
        auth: { kind: "private_key_file", key_path: "~/.ssh/id_ed25519" },
        passphrase: "s3cret-pass",
      }),
    ]);
    expect(store.getState().remoteTargets.map((t) => t.target_id)).toEqual(["t9"]);
    expect(JSON.stringify(store.getState())).not.toContain("s3cret-pass");
    expect(screen.queryByRole("form", { name: "ターゲットを追加" })).toBeNull();
    expect(document.body.innerHTML).not.toContain("s3cret-pass");
  });

  it("稼働中・待機中のリースを epoch・残り TTL 付きで表示し、強制回収は二重送信せず結果を反映する", async () => {
    const revoke = deferred<LeaseRevokeResult>();
    const { callsOf } = await mountPanel(
      {
        ...baseHandlers,
        "remote.target.list": () => ({ targets: [target("t1")] }),
        "lease.list": () => ({
          leases: [
            lease("l1", { expires_at_ms: Date.now() + 60_000 }),
            lease("l2", { state: "queued", queue_position: 1, lease_epoch: 0 }),
          ],
        }),
        "lease.revoke": () => revoke.promise,
      },
      <LeaseMonitorPanel workspaceId="w1" />,
    );
    const row = document.querySelector('[data-lease-id="l1"]') as HTMLTableRowElement;
    expect(row.textContent).toContain("deploy@gpu-t1 [*]");
    expect(row.cells[3].textContent).toBe("3");
    expect(row.cells[4].textContent).toMatch(/^(59|60|61) 秒$/);
    expect(document.querySelector('[data-lease-id="l2"]')!.textContent).toContain("待機中 #1");

    const button = within(row).getByRole("button", { name: "強制回収" });
    fireEvent.click(button);
    fireEvent.click(within(row).getByRole("button", { name: "回収中…" }));
    expect(callsOf("lease.revoke")).toEqual([{ lease_id: "l1" }]);

    await act(async () => {
      revoke.resolve({
        revoked: lease("l1", { state: "revoked", updated_at_ms: 5 }),
        new_fencing_epoch: 4,
        promoted_leases: [lease("l2", { state: "active", lease_epoch: 4, updated_at_ms: 5 })],
      });
    });
    expect(document.querySelector('[data-lease-id="l1"]')).toBeNull();
    expect(document.querySelector('[data-lease-id="l2"]')!.getAttribute("data-state")).toBe("active");
  });

  it("強制回収の失敗はエラーコードの翻訳付きで表示する", async () => {
    await mountPanel(
      {
        ...baseHandlers,
        "lease.list": () => ({ leases: [lease("l1")] }),
        "lease.revoke": () => {
          throw new DaemonRpcError({ code: "lease_fencing_rejected", message: "stale epoch" });
        },
      },
      <LeaseMonitorPanel workspaceId="w1" />,
    );
    fireEvent.click(screen.getByRole("button", { name: "強制回収" }));
    await settle();
    const alert = document.querySelector('[data-code="lease_fencing_rejected"]') as HTMLElement;
    expect(alert.textContent).toContain("リースのフェンシング検証で拒否されました");
    expect(alert.textContent).not.toContain("stale epoch");
  });

  it("監査ログをイベントで追記し、ターゲットで絞り込む", async () => {
    const { emit, callsOf } = await mountPanel(
      {
        ...baseHandlers,
        "remote.target.list": () => ({ targets: [target("t1"), target("t2")] }),
        "remote.audit.list": () => ({ entries: [auditLog("a1")], has_more: false }),
      },
      <LeaseMonitorPanel workspaceId="w1" />,
    );
    emit({ type: "remote_audit_logged", entry: auditLog("a2", { target_id: "t2", command_or_path_masked: "rm ****" }) });
    const audit = screen.getByRole("region", { name: "監査ログ" });
    expect(within(audit).getAllByRole("row").map((r) => r.textContent)).toEqual([
      expect.stringContaining("rm ****"),
      expect.stringContaining("/srv/a1"),
    ]);

    fireEvent.change(within(audit).getByLabelText("ターゲットで絞り込み"), { target: { value: "t1" } });
    await settle();
    expect(within(audit).getAllByRole("row")).toHaveLength(1);
    expect(callsOf("remote.audit.list").at(-1)).toEqual({ target_id: "t1", limit: 100 });
  });

  it("範囲外のポートはフォームエラーにして送信せず、パスフレーズは消す", async () => {
    const { callsOf } = await mountPanel(baseHandlers, <LeaseMonitorPanel workspaceId="w1" />);
    fireEvent.click(screen.getByRole("button", { name: "ターゲットを追加" }));
    const form = screen.getByRole("form", { name: "ターゲットを追加" });
    fireEvent.change(input("認証"), { target: { value: "private_key_file" } });
    for (const value of ["0", "65536", "22.5", ""]) {
      fireEvent.change(input("ポート"), { target: { value } });
      fireEvent.change(input("パスフレーズ"), { target: { value: "s3cret-pass" } });
      fireEvent.submit(form);
      expect(input("パスフレーズ").value).toBe("");
      expect(within(form).getByRole("alert").textContent).toBe("ポートは 1〜65535 の整数で指定してください。");
    }
    await settle();
    expect(callsOf("remote.target.create")).toEqual([]);
  });

  it("待機列は表示中のターゲットで待機者のいるものだけを出す", async () => {
    const queue = (targetId: string, count: number) => ({
      target_id: targetId,
      os_user: "deploy",
      current_fencing_epoch: 3,
      active_leases: [],
      queued_leases: Array.from({ length: count }, (_, i) =>
        lease(`${targetId}-q${i}`, { state: "queued", queue_position: i + 1, key: { target_id: targetId, os_user: "deploy", scope: "*" } }),
      ),
    });
    const { emit } = await mountPanel(
      { ...baseHandlers, "remote.target.list": () => ({ targets: [target("t1"), target("t2")] }) },
      <LeaseMonitorPanel workspaceId="w1" targetId="t1" />,
    );
    emit({ type: "lease_queue_updated", queue: queue("t1", 1) });
    emit({ type: "lease_queue_updated", queue: queue("t2", 1) });
    emit({ type: "lease_queue_updated", queue: { ...queue("t1", 0), os_user: "root" } });
    emit({ type: "lease_queue_updated", queue: queue("hidden", 1) });
    expect([...document.querySelectorAll("[data-queue]")].map((el) => el.getAttribute("data-queue"))).toEqual(["t1::deploy"]);
  });
});
