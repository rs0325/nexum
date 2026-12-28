import { useEffect, useState } from "react";
import { getFileIcon, isDesktopShellAvailable } from "../desktop-shell";
import { FileTypeIcon } from "../file-viewer/fileViewerIcons";
import { Icon } from "./icons";

const icons = new Map<string, Promise<string | null>>();

function requestIcon(key: string, path: string, directory: boolean) {
  let request = icons.get(key);
  if (request) {
    icons.delete(key);
  } else {
    request = getFileIcon(path, directory)
      .then((icon) => icon?.dataBase64 ? `data:image/png;base64,${icon.dataBase64}` : null)
      .catch(() => null);
    void request.then((url) => {
      if (!url && icons.get(key) === request) icons.delete(key);
    });
    if (icons.size >= 256) icons.delete(icons.keys().next().value!);
  }
  icons.set(key, request);
  return request;
}

export function NativeFileIcon({ path, directory = false, remote = false, size = 16 }: {
  path: string;
  directory?: boolean;
  remote?: boolean;
  size?: number;
}) {
  const name = path.replace(/[\\/]+$/, "").split(/[\\/]/).pop() ?? "";
  const ext = /^.+\.([^./\\]+)$/.exec(name)?.[1]?.toLowerCase() ?? "";
  const source = remote ? name : path;
  const key = directory && ext !== "app" ? "dir" : /^(exe|ico|lnk|app)$/.test(ext) ? "path:" + source : "ext:" + ext;
  const desktop = isDesktopShellAvailable();
  const [loaded, setLoaded] = useState<{ key: string; url: string; request: Promise<string | null> } | null>(null);

  useEffect(() => {
    if (!desktop) return;
    let active = true;
    const request = requestIcon(key, source, directory);
    void request.then((url) => {
      if (active && url) setLoaded({ key, url, request });
    });
    return () => { active = false; };
  }, [desktop, key, source, directory]);

  if (desktop && loaded?.key === key) {
    return <img alt="" width={size} height={size} style={{ flexShrink: 0 }} src={loaded.url} draggable={false} onError={() => {
      if (icons.get(key) === loaded.request) icons.delete(key);
      setLoaded(null);
    }} />;
  }
  const fallback = directory ? <Icon name="folder" /> : <FileTypeIcon name={name} />;
  return size === 16 ? fallback : (
    <span className="nx-attachment-icon" style={{ width: size, height: size }}>{fallback}</span>
  );
}
