import type { PeerGroupRecord, PeerGroupStatusResult, PeerMemberSummary } from "@nexum/rpc-types";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { CoreProvider, CoreStore } from "../core-store";
import type { DaemonConnection, RpcCaller } from "../daemon-client";
import "../i18n";
import PeerGroupSettingsPanel from "./PeerGroupSettingsPanel";
import SettingsModal from "./SettingsModal";

const QR_SVG = '<svg xmlns="http://www.w3.org/2000/svg"><rect width="1" height="1"/></svg>';

const member = (peerId: string, name: string, extra: Partial<PeerMemberSummary> = {}): PeerMemberSummary => ({
  peer_id: peerId,
  display_name: name,
  role: "member",
  is_self: false,
  status: "online",
  workspace_count: 2,
  session_count: 3,
  drivers: [],
  ...extra,
});

const group = (extra: Partial<PeerGroupRecord> = {}): PeerGroupRecord => ({
  group_id: "g1",
  name: "Home Lab",
  role: "owner",
  coordinator_url: "http://192.0.2.10:48200",
  candidate_urls: ["https://host.example.ts.net", "http://192.0.2.10:48200"],
  public_url: "https://host.example.ts.net",
  lan_enabled: true,
  lan_port: 48200,
  created_at_ms: 1,
  updated_at_ms: 1,
  ...extra,
});

const status = (extra: Partial<PeerGroupStatusResult> = {}): PeerGroupStatusResult => ({
  local_peer: {
    peer_id: "peer-local-0123456789",
    display_name: "Main PC",
    detected_lan_urls: ["http://192.0.2.10:48200"],
    lan_listener_active: true,
    lan_listen_port: 48200,
  },
  members: [],
  peer_workspaces: [],
  peer_sessions: [],
  peer_attentions: [],
  ...extra,
});

const ownerStatus = () =>
  status({
    group: group(),
    members: [
      member("peer-local-0123456789", "Main PC", { is_self: true, role: "owner" }),
      member("peer-a", "Desk PC", { last_seen_at_ms: Date.UTC(2026, 11, 15) }),
      member("peer-b", "Old PC", { status: "revoked" }),
    ],
  });

const memberStatus = () =>
  status({
    group: group({ role: "member", public_url: undefined }),
    members: [member("peer-owner", "Host PC", { role: "owner" }), member("peer-local-0123456789", "Main PC", { is_self: true })],
  });

type Handler = (params: never) => unknown;

function renderPanel(
  initial: PeerGroupStatusResult,
  handlers: Record<string, Handler> = {},
  { initialStatus, inModal = false }: { initialStatus?: PeerGroupStatusResult; inModal?: boolean } = {},
) {
  const calls: { method: string; params: unknown }[] = [];
  const callRpc = (async (method: string, params?: unknown) => {
    calls.push({ method, params });
    const handler = handlers[method];
    if (handler) return handler(params as never);
    if (method === "peer_group.status") return initial;
    throw new Error(`unexpected rpc ${method}`);
  }) as RpcCaller;
  const onStatusChange = vi.fn();
  const onClose = vi.fn();
  const panel = <PeerGroupSettingsPanel initialStatus={initialStatus} onStatusChange={onStatusChange} />;
  const view = render(
    <CoreProvider value={{ store: new CoreStore(callRpc), connection: { callRpc } as DaemonConnection }}>
      {inModal ? <SettingsModal onClose={onClose} initialTab="peerGroup" renderPeerGroupTab={() => panel} /> : panel}
    </CoreProvider>,
  );
  const sent = (method: string) => calls.filter((c) => c.method === method).map((c) => c.params);
  return { sent, onStatusChange, onClose, unmount: view.unmount };
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

const flush = () => act(() => new Promise((resolve) => setTimeout(resolve, 0)));
const card = (title: string) => screen.getByRole("heading", { name: title }).closest(".nx-pg-card")! as HTMLElement;

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("PeerGroupSettingsPanel", () => {
  it("未参加時はこの PC の情報と作成・参加フォームを表示し、グループを作成する", async () => {
    const created = ownerStatus();
    const { sent, onStatusChange } = renderPanel(status(), { "peer_group.create": () => created });
    expect(await screen.findByText("新しい PC グループを作成")).toBeTruthy();
    const local = card("この PC の情報");
    expect(within(local).getByText("peer-local-0123456789")).toBeTruthy();
    expect(within(local).getByText("http://192.0.2.10:48200")).toBeTruthy();

    const create = card("新しい PC グループを作成");
    const submit = within(create).getByRole("button", { name: "グループを作成" }) as HTMLButtonElement;
    expect(submit.disabled).toBe(true);
    fireEvent.change(within(create).getByRole("textbox", { name: "グループ名" }), { target: { value: " Home Lab " } });
    expect((within(create).getByRole("textbox", { name: "表示名" }) as HTMLInputElement).value).toBe("Main PC");
    const port = within(create).getByRole("textbox", { name: "LAN ポート番号" });
    fireEvent.change(port, { target: { value: "70000" } });
    expect(submit.disabled).toBe(true);
    fireEvent.change(port, { target: { value: "48300" } });
    fireEvent.change(within(create).getByRole("textbox", { name: /公開 URL/ }), { target: { value: "https://host.example.ts.net" } });
    fireEvent.click(submit);
    await flush();

    expect(sent("peer_group.create")).toEqual([
      { name: "Home Lab", enable_lan_listener: true, display_name: "Main PC", lan_port: 48300, public_url: "https://host.example.ts.net" },
    ]);
    expect(onStatusChange).toHaveBeenLastCalledWith(created);
    expect(await screen.findByText("グループ設定")).toBeTruthy();
    expect(screen.queryByText("新しい PC グループを作成")).toBeNull();
  });

  it("招待 URI、または接続先 URL と招待コードでグループに参加する", async () => {
    const { sent } = renderPanel(status(), { "peer_group.join": () => memberStatus() });
    await screen.findByText("既存の PC グループに参加");
    const join = card("既存の PC グループに参加");
    const submit = within(join).getByRole("button", { name: "グループに参加" }) as HTMLButtonElement;
    expect(submit.disabled).toBe(true);
    fireEvent.change(within(join).getByRole("textbox", { name: "接続先 URL" }), { target: { value: "http://192.0.2.10:48200" } });
    expect(submit.disabled).toBe(true);
    fireEvent.change(within(join).getByRole("textbox", { name: "招待コード" }), { target: { value: "ABCD-1234" } });
    fireEvent.change(within(join).getByRole("textbox", { name: /表示名/ }), { target: { value: "Sub PC" } });
    fireEvent.click(submit);
    await flush();
    expect(sent("peer_group.join")).toEqual([
      { coordinator_url: "http://192.0.2.10:48200", invite_code: "ABCD-1234", display_name: "Sub PC" },
    ]);
    expect(await screen.findByText("グループ設定")).toBeTruthy();
  });

  it("招待 URI を入力すると URI だけで参加する", async () => {
    const { sent } = renderPanel(status(), { "peer_group.join": () => memberStatus() });
    await screen.findByText("既存の PC グループに参加");
    const join = card("既存の PC グループに参加");
    fireEvent.change(within(join).getByRole("textbox", { name: "招待 URI" }), { target: { value: "nexum-peer://join?code=XYZ" } });
    expect((within(join).getByRole("textbox", { name: "接続先 URL" }) as HTMLInputElement).disabled).toBe(true);
    fireEvent.click(within(join).getByRole("button", { name: "グループに参加" }));
    await flush();
    expect(sent("peer_group.join")).toEqual([{ invite_uri: "nexum-peer://join?code=XYZ" }]);
  });

  it("オーナーは 60 秒の招待を発行し、カウントダウン・コピー・安全な QR を表示して期限切れで隠す", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval", "Date"] });
    const start = Date.UTC(2026, 11, 17, 0, 0, 0);
    vi.setSystemTime(start);
    const writeText = vi.fn(async () => {});
    Object.defineProperty(navigator, "clipboard", { value: { writeText }, configurable: true });
    const { sent } = renderPanel(ownerStatus(), {
      "peer_group.create_invite": () => ({
        invite_code: "K7Q2-9XPA",
        invite_uri: "nexum-peer://join?code=K7Q2-9XPA",
        join_url: "http://192.0.2.10:48200/join",
        expires_at_ms: start + 60_000,
        qr_svg: QR_SVG,
      }),
    });
    await screen.findByText("他の PC を招待");
    const invite = card("他の PC を招待");
    fireEvent.click(within(invite).getByRole("button", { name: "招待コードを発行" }));
    await flush();
    expect(sent("peer_group.create_invite")).toEqual([{ ttl_secs: 60 }]);
    expect(within(invite).getByRole("timer").textContent).toContain("残り 60 秒");
    const qr = within(invite).getByRole("img", { name: "招待 URI の QR コード" }) as HTMLImageElement;
    expect(qr.getAttribute("src")).toBe(`data:image/svg+xml;charset=utf-8,${encodeURIComponent(QR_SVG)}`);
    expect(invite.querySelector("svg rect")).toBeNull();
    expect(within(invite).getByText("K7Q2-9XPA")).toBeTruthy();

    fireEvent.click(within(invite).getByRole("button", { name: "招待 URI をコピー" }));
    await flush();
    expect(writeText).toHaveBeenCalledWith("nexum-peer://join?code=K7Q2-9XPA");
    expect(within(invite).getByRole("status").textContent).toBe("コピーしました");
    fireEvent.click(within(invite).getByRole("button", { name: "コードをコピー" }));
    await flush();
    expect(writeText).toHaveBeenLastCalledWith("K7Q2-9XPA");

    act(() => vi.advanceTimersByTime(59_000));
    expect(within(invite).getByRole("timer").textContent).toContain("残り 1 秒");
    act(() => vi.advanceTimersByTime(1_000));
    expect(within(invite).getByText("招待コードの有効期限が切れました。再発行してください。")).toBeTruthy();
    expect(within(invite).queryByText("K7Q2-9XPA")).toBeNull();
    expect(within(invite).queryByRole("img")).toBeNull();
    expect(within(invite).getByRole("button", { name: "再発行" })).toBeTruthy();
  });

  it("オーナーは設定を差分だけ保存し、ポートと公開 URL の消去を clear フラグで送る", async () => {
    const { sent } = renderPanel(ownerStatus(), { "peer_group.update_settings": () => ownerStatus() });
    await screen.findByText("グループ設定");
    const settings = card("グループ設定");
    const save = within(settings).getByRole("button", { name: "設定を保存" }) as HTMLButtonElement;
    expect(save.disabled).toBe(true);
    fireEvent.change(within(settings).getByRole("textbox", { name: "LAN ポート番号" }), { target: { value: "" } });
    fireEvent.change(within(settings).getByRole("textbox", { name: /公開 URL/ }), { target: { value: "" } });
    fireEvent.change(within(settings).getByRole("textbox", { name: "グループ名" }), { target: { value: "Studio" } });
    fireEvent.click(save);
    await flush();
    expect(sent("peer_group.update_settings")).toEqual([{ name: "Studio", clear_lan_port: true, clear_public_url: true }]);

    fireEvent.click(within(card("グループ設定")).getByRole("button", { name: "公開 URL をクリア" }));
    await flush();
    expect(sent("peer_group.update_settings")[1]).toEqual({ clear_public_url: true });
  });

  it("オーナーは自分以外の有効なメンバーをインライン確認の上で失効させる", async () => {
    const revoked = ownerStatus();
    const { sent } = renderPanel(ownerStatus(), { "peer_group.revoke_member": () => revoked });
    await screen.findByText("メンバー PC 一覧");
    const members = card("メンバー PC 一覧");
    expect(within(members).getByText("この PC")).toBeTruthy();
    expect(within(members).getByText("失効済み")).toBeTruthy();
    expect(within(members).getAllByText("オンライン")).toHaveLength(2);
    expect(within(members).getAllByText("ワークスペース 2")).toHaveLength(3);
    expect(within(members).getAllByRole("button", { name: "失効" })).toHaveLength(1);

    fireEvent.click(within(members).getByRole("button", { name: "失効" }));
    const dialog = within(members).getByRole("alertdialog", { name: "メンバー PC を失効しますか？" });
    expect(dialog.textContent).toContain("「Desk PC」の接続トークンを無効化");
    fireEvent.click(within(dialog).getByRole("button", { name: "キャンセル" }));
    expect(within(members).queryByRole("alertdialog")).toBeNull();
    expect(sent("peer_group.revoke_member")).toEqual([]);

    fireEvent.click(within(members).getByRole("button", { name: "失効" }));
    fireEvent.click(within(members).getByRole("button", { name: "失効する" }));
    await flush();
    expect(sent("peer_group.revoke_member")).toEqual([{ peer_id: "peer-a" }]);
    expect(within(card("メンバー PC 一覧")).queryByRole("alertdialog")).toBeNull();
  });

  it("メンバーには招待とオーナー設定を出さず、再接続とインライン確認付きの退出を行う", async () => {
    const reconnected = memberStatus();
    const { sent, onStatusChange } = renderPanel(memberStatus(), {
      "peer_group.reconnect": () => reconnected,
      "peer_group.leave": () => ({ left: true }),
    });
    await screen.findByText("グループ設定");
    expect(screen.queryByText("他の PC を招待")).toBeNull();
    const settings = card("グループ設定");
    expect(within(settings).getByText("メンバー")).toBeTruthy();
    expect(within(settings).queryByRole("textbox", { name: "グループ名" })).toBeNull();
    expect(within(settings).queryByRole("textbox", { name: "LAN ポート番号" })).toBeNull();
    expect(screen.queryByRole("button", { name: "失効" })).toBeNull();

    fireEvent.click(within(settings).getByRole("button", { name: "再接続" }));
    await flush();
    expect(sent("peer_group.reconnect")).toEqual([undefined]);
    expect(onStatusChange).toHaveBeenLastCalledWith(reconnected);

    fireEvent.click(within(card("グループ設定")).getByRole("button", { name: "グループから退出" }));
    const dialog = screen.getByRole("alertdialog", { name: "PC グループから退出しますか？" });
    expect(dialog.textContent).toContain("グループ「Home Lab」との接続を解除します。");
    fireEvent.click(within(dialog).getByRole("button", { name: "退出する" }));
    await waitFor(() => expect(sent("peer_group.leave")).toHaveLength(1));
    await waitFor(() => expect(sent("peer_group.status")).toHaveLength(2));
  });

  it("RPC の失敗は formatUserErrorMessage を通し、内部パスなどの生のメッセージを表示しない", async () => {
    const { onStatusChange } = renderPanel(memberStatus(), {
      "peer_group.reconnect": () => {
        throw new Error("/var/lib/nexum/peers.sqlite: database is locked");
      },
    });
    await screen.findByText("グループ設定");
    onStatusChange.mockClear();
    fireEvent.click(screen.getByRole("button", { name: "再接続" }));
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toBe("処理に失敗しました。しばらく待ってから再度お試しください。");
    expect(document.body.textContent).not.toContain("peers.sqlite");
    expect(onStatusChange).not.toHaveBeenCalled();
  });
  it("LAN ポートは 1〜65535 の 10 進整数だけを受け付け、不正な入力を空欄扱いにしない", async () => {
    const { sent } = renderPanel(ownerStatus(), { "peer_group.update_settings": () => ownerStatus() });
    await screen.findByText("グループ設定");
    const settings = card("グループ設定");
    const port = within(settings).getByRole("textbox", { name: "LAN ポート番号" }) as HTMLInputElement;
    const save = within(settings).getByRole("button", { name: "設定を保存" }) as HTMLButtonElement;
    for (const value of ["0", "-1", "65536", "12.5", "abc", "1e2"]) {
      fireEvent.change(port, { target: { value } });
      expect(port.value).toBe(value);
      expect(port.getAttribute("aria-invalid")).toBe("true");
      expect(save.disabled).toBe(true);
    }
    fireEvent.change(port, { target: { value: "abc" } });
    fireEvent.submit(save.closest("form")!);
    await flush();
    expect(sent("peer_group.update_settings")).toEqual([]);
  });

  it("作成フォームでも不正な LAN ポートでは送信しない", async () => {
    const { sent } = renderPanel(status(), { "peer_group.create": () => ownerStatus() });
    await screen.findByText("新しい PC グループを作成");
    const create = card("新しい PC グループを作成");
    fireEvent.change(within(create).getByRole("textbox", { name: "グループ名" }), { target: { value: "Home Lab" } });
    fireEvent.change(within(create).getByRole("textbox", { name: "LAN ポート番号" }), { target: { value: "1e2" } });
    fireEvent.submit(create);
    await flush();
    expect(sent("peer_group.create")).toEqual([]);
  });

  it("設定モーダル内のインライン確認は Escape で確認だけを閉じ、モーダルは開いたままにする", async () => {
    const { onClose } = renderPanel(memberStatus(), {}, { inModal: true });
    await screen.findByText("グループ設定");
    fireEvent.click(screen.getByRole("button", { name: "グループから退出" }));
    expect(screen.getByRole("alertdialog")).toBeTruthy();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.queryByRole("alertdialog")).toBeNull();
    expect(onClose).not.toHaveBeenCalled();
    expect(screen.getByRole("dialog", { name: "設定" })).toBeTruthy();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("SVG ではない qr_svg は img として描画しない", async () => {
    renderPanel(ownerStatus(), {
      "peer_group.create_invite": () => ({
        invite_code: "K7Q2-9XPA",
        invite_uri: "nexum-peer://join?code=K7Q2-9XPA",
        join_url: "http://192.0.2.10:48200/join",
        expires_at_ms: Date.now() + 60_000,
        qr_svg: "<html><body>not svg</body></html>",
      }),
    });
    await screen.findByText("他の PC を招待");
    const invite = card("他の PC を招待");
    fireEvent.click(within(invite).getByRole("button", { name: "招待コードを発行" }));
    await flush();
    expect(within(invite).getByText("K7Q2-9XPA")).toBeTruthy();
    expect(within(invite).queryByRole("img")).toBeNull();
  });

  it("作成後に解決した古い初回 peer_group.status は適用しない", async () => {
    const initial = deferred<PeerGroupStatusResult>();
    const created = ownerStatus();
    const { onStatusChange } = renderPanel(
      status(),
      { "peer_group.status": () => initial.promise, "peer_group.create": () => created },
      { initialStatus: status() },
    );
    const create = card("新しい PC グループを作成");
    fireEvent.change(within(create).getByRole("textbox", { name: "グループ名" }), { target: { value: "Home Lab" } });
    fireEvent.click(within(create).getByRole("button", { name: "グループを作成" }));
    await flush();
    expect(await screen.findByText("グループ設定")).toBeTruthy();

    initial.resolve(status());
    await flush();
    expect(screen.getByText("グループ設定")).toBeTruthy();
    expect(screen.queryByText("新しい PC グループを作成")).toBeNull();
    expect(onStatusChange).toHaveBeenCalledTimes(1);
    expect(onStatusChange).toHaveBeenLastCalledWith(created);
  });

  it("アンマウント後に解決した初回 peer_group.status は通知しない", async () => {
    const initial = deferred<PeerGroupStatusResult>();
    const { onStatusChange, unmount } = renderPanel(status(), { "peer_group.status": () => initial.promise });
    unmount();
    initial.resolve(ownerStatus());
    await flush();
    expect(onStatusChange).not.toHaveBeenCalled();
  });

  it("メンバーは接続先 URL を編集して保存でき、候補 URL 一覧の表示とコピーを行える", async () => {
    const writeText = vi.fn(async () => {});
    Object.defineProperty(navigator, "clipboard", { value: { writeText }, configurable: true });
    const updated = status({
      group: group({
        role: "member",
        public_url: undefined,
        coordinator_url: "http://100.64.1.2:48200",
        candidate_urls: ["http://100.64.1.2:48200", "http://192.0.2.10:48200"],
      }),
      members: [member("peer-owner", "Host PC", { role: "owner" }), member("peer-local-0123456789", "Main PC", { is_self: true })],
    });
    const { sent } = renderPanel(memberStatus(), {
      "peer_group.update_settings": () => updated,
    });
    await screen.findByText("グループ設定");
    const settings = card("グループ設定");
    expect(within(settings).getByText("https://host.example.ts.net")).toBeTruthy();

    const copyButtons = within(settings).getAllByRole("button", { name: "コピー" });
    fireEvent.click(copyButtons[0]);
    await flush();
    expect(writeText).toHaveBeenCalledWith("https://host.example.ts.net");

    const coordInput = within(settings).getByRole("textbox", { name: "接続先 URL" }) as HTMLInputElement;
    expect(coordInput.value).toBe("http://192.0.2.10:48200");
    fireEvent.change(coordInput, { target: { value: " http://100.64.1.2:48200 " } });
    fireEvent.click(within(settings).getByRole("button", { name: "設定を保存" }));
    await flush();
    expect(sent("peer_group.update_settings")).toEqual([{ coordinator_url: "http://100.64.1.2:48200" }]);
  });

  it("オーナーは閲覧専用招待（Viewer）を選択して発行でき、メンバー一覧で Viewer ロールの表示と失効ができる", async () => {
    const withViewer = status({
      group: group(),
      members: [
        member("peer-local-0123456789", "Main PC", { is_self: true, role: "owner" }),
        member("peer-viewer-1", "Pocket Viewer", { role: "viewer", workspace_count: 0, session_count: 0 }),
      ],
    });
    const { sent } = renderPanel(withViewer, {
      "peer_group.create_invite": () => ({
        invite_code: "VIEW-9999",
        invite_uri: "nexum-group://viewer-invite",
        join_url: "http://192.0.2.10:48200",
        candidate_urls: ["http://192.0.2.10:48200"],
        expires_at_ms: Date.now() + 60_000,
        qr_svg: QR_SVG,
        granted_role: "viewer",
      }),
      "peer_group.revoke_member": () => withViewer,
    });

    await screen.findByText("他の PC を招待");
    const invite = card("他の PC を招待");
    const viewerRadio = within(invite).getByRole("radio", { name: "閲覧専用招待（Viewer / iOS 等）" }) as HTMLInputElement;
    fireEvent.click(viewerRadio);
    expect(viewerRadio.checked).toBe(true);

    fireEvent.click(within(invite).getByRole("button", { name: "招待コードを発行" }));
    await flush();
    expect(sent("peer_group.create_invite")).toEqual([{ ttl_secs: 60, role: "viewer" }]);
    expect(within(invite).getByText("VIEW-9999")).toBeTruthy();
    expect(within(invite).getByText("閲覧専用")).toBeTruthy();

    const members = card("メンバー PC 一覧");
    expect(within(members).getByText("Pocket Viewer")).toBeTruthy();
    expect(within(members).getByText("閲覧専用")).toBeTruthy();
    fireEvent.click(within(members).getByRole("button", { name: "失効" }));
    fireEvent.click(within(members).getByRole("button", { name: "失効する" }));
    await flush();
    expect(sent("peer_group.revoke_member")).toEqual([{ peer_id: "peer-viewer-1" }]);
  });

  it("オーナーのメンバー一覧で client_only の Member にクライアントバッジを表示し失効できる", async () => {
    const withClientOnly = status({
      group: group(),
      members: [
        member("peer-local-0123456789", "Main PC", { is_self: true, role: "owner" }),
        member("peer-mobile-1", "iPhone Control", { role: "member", client_only: true, workspace_count: 0, session_count: 0 }),
      ],
    });
    const { sent } = renderPanel(withClientOnly, {
      "peer_group.revoke_member": () => withClientOnly,
    });

    await screen.findByText("メンバー PC 一覧");
    const members = card("メンバー PC 一覧");
    expect(within(members).getByText("iPhone Control")).toBeTruthy();
    expect(within(members).getByText("メンバー")).toBeTruthy();
    expect(within(members).getByText("クライアント")).toBeTruthy();

    fireEvent.click(within(members).getByRole("button", { name: "失効" }));
    fireEvent.click(within(members).getByRole("button", { name: "失効する" }));
    await flush();
    expect(sent("peer_group.revoke_member")).toEqual([{ peer_id: "peer-mobile-1" }]);
  });

  it("旧 Hub が granted_role を返さない・または member を返した場合、Viewer 招待のコードと QR を表示せずエラーを示す", async () => {
    for (const legacyResponse of [
      {
        invite_code: "LEGACY-MEMBER-1",
        invite_uri: "nexum-group://legacy-member-1",
        join_url: "http://192.0.2.10:48200",
        candidate_urls: ["http://192.0.2.10:48200"],
        expires_at_ms: Date.now() + 60_000,
        qr_svg: QR_SVG,
      },
      {
        invite_code: "LEGACY-MEMBER-2",
        invite_uri: "nexum-group://legacy-member-2",
        join_url: "http://192.0.2.10:48200",
        candidate_urls: ["http://192.0.2.10:48200"],
        expires_at_ms: Date.now() + 60_000,
        qr_svg: QR_SVG,
        granted_role: "member",
      },
    ]) {
      renderPanel(ownerStatus(), {
        "peer_group.create_invite": () => legacyResponse,
      });
      await screen.findByText("他の PC を招待");
      const invite = card("他の PC を招待");
      fireEvent.click(within(invite).getByRole("radio", { name: "閲覧専用招待（Viewer / iOS 等）" }));
      fireEvent.click(within(invite).getByRole("button", { name: "招待コードを発行" }));
      await flush();

      expect(within(invite).queryByText(legacyResponse.invite_code)).toBeNull();
      expect(within(invite).queryByRole("img")).toBeNull();
      const alert = within(invite).getByRole("alert");
      expect(alert.textContent).toContain("閲覧専用（Viewer）招待に対応していません");
      cleanup();
    }
  });
});
