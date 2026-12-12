// 外部依存ゼロ。/api と /ws は常にネットワーク直結。
const SHELL_CACHE = "shell-v1";
const NO_CACHE = /^\/(?:api(?:\/|$)|ws(?:\/|$))/;
const ORIGIN = self.location.origin;

self.addEventListener("install", () => self.skipWaiting());

self.addEventListener("activate", (event) => {
  event.waitUntil(
    caches
      .keys()
      .then((keys) => Promise.all(keys.filter((key) => key !== SHELL_CACHE).map((key) => caches.delete(key))))
      .then(() => self.clients.claim()),
  );
});

function cacheCopy(key, response) {
  if (response.status === 200 && response.type !== "opaque") {
    const copy = response.clone();
    caches.open(SHELL_CACHE).then((cache) => cache.put(key, copy)).catch(() => {});
  }
  return response;
}

// 遷移はネットワーク優先、/assets/* はキャッシュ優先。
self.addEventListener("fetch", (event) => {
  const { request } = event;
  const url = new URL(request.url);
  if (request.method !== "GET" || url.origin !== ORIGIN || NO_CACHE.test(url.pathname)) return;
  if (request.mode === "navigate") {
    event.respondWith(
      fetch(request)
        .then((response) => cacheCopy("/", response))
        .catch(() => caches.match("/").then((hit) => hit || Response.error())),
    );
  } else if (url.pathname.startsWith("/assets/")) {
    event.respondWith(caches.match(request).then((hit) => hit || fetch(request).then((response) => cacheCopy(request, response))));
  }
});

function text(value, max) {
  return typeof value === "string" ? value.slice(0, max) : "";
}

// 同一オリジンの相対パス以外は空文字。
function safePath(raw) {
  if (typeof raw !== "string" || !raw.startsWith("/") || raw.startsWith("//") || /[\\\x00-\x1f]/.test(raw)) return "";
  try {
    return new URL(raw, ORIGIN).origin === ORIGIN ? raw : "";
  } catch {
    return "";
  }
}

// サイレント Push 回避のため必ず通知する。
self.addEventListener("push", (event) => {
  let data = {};
  try {
    data = (event.data && event.data.json()) || {};
  } catch {}
  const attentionId = text(data.attention_id, 200);
  const url =
    safePath(text(data.url, 2000)) ||
    (attentionId ? `/?view=triage&attention=${encodeURIComponent(attentionId)}` : "/");
  event.waitUntil(
    self.registration.showNotification(text(data.title, 120) || "Attention", {
      body: text(data.body, 300),
      tag: text(data.tag, 200) || undefined,
      data: { url, attentionId },
    }),
  );
});

self.addEventListener("notificationclick", (event) => {
  event.notification.close();
  const data = event.notification.data || {};
  const target = safePath(data.url) || "/";
  event.waitUntil(
    self.clients.matchAll({ type: "window", includeUncontrolled: true }).then((windows) => {
      const client = windows.find((w) => new URL(w.url).origin === ORIGIN);
      if (!client) return self.clients.openWindow(target);
      client.postMessage({ type: "nexum:open-attention", attentionId: text(data.attentionId, 200) });
      return client.focus();
    }),
  );
});
