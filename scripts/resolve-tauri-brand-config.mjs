#!/usr/bin/env node
// branding/brand.toml と VERSION から Tauri CLI v2 の --config 用上書き JSON を生成する。
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const SIMVER_RE = /^\d+\.\d+(?:\.[1-9]\d*)?$/;

function toManifestVersion(simver) {
  return simver.split(".").length === 3 ? simver : `${simver}.0`;
}

function parseArgs(argv) {
  let root = null;
  let out = null;
  const externalBins = [];
  let updaterMode = "off";
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--root") {
      const value = argv[i + 1];
      if (!value) {
        throw new Error("--root オプションにはディレクトリパスを指定してください。");
      }
      root = path.resolve(value);
      i += 1;
    } else if (arg.startsWith("--root=")) {
      const value = arg.slice("--root=".length);
      if (!value) {
        throw new Error("--root オプションにはディレクトリパスを指定してください。");
      }
      root = path.resolve(value);
    } else if (arg === "--out") {
      const value = argv[i + 1];
      if (!value) {
        throw new Error("--out オプションには出力ファイルパスを指定してください。");
      }
      out = path.resolve(value);
      i += 1;
    } else if (arg.startsWith("--out=")) {
      const value = arg.slice("--out=".length);
      if (!value) {
        throw new Error("--out オプションには出力ファイルパスを指定してください。");
      }
      out = path.resolve(value);
    } else if (arg === "--external-bin") {
      const value = argv[i + 1];
      if (!value || value.startsWith("-")) {
        throw new Error("--external-bin オプションにはバイナリパスを指定してください。");
      }
      externalBins.push(value);
      i += 1;
    } else if (arg.startsWith("--external-bin=")) {
      const value = arg.slice("--external-bin=".length);
      if (!value) {
        throw new Error("--external-bin オプションにはバイナリパスを指定してください。");
      }
      externalBins.push(value);
    } else if (arg === "--updater") {
      updaterMode = "on";
    } else if (arg === "--updater=auto") {
      updaterMode = "auto";
    } else if (arg === "--no-updater") {
      updaterMode = "off";
    } else if (arg.startsWith("--updater=")) {
      throw new Error(
        `--updater オプションの値が不正です: ${arg}（指定可能: --updater / --updater=auto / --no-updater）`,
      );
    } else if (arg === "-h" || arg === "--help") {
      console.log(
        "Usage: node scripts/resolve-tauri-brand-config.mjs [--root <dir>] [--out <file>] [--external-bin <path>] [--updater | --updater=auto | --no-updater]",
      );
      process.exit(0);
    } else {
      throw new Error(`不明な引数です: ${arg}`);
    }
  }
  if (!root) {
    const scriptDir = path.dirname(fileURLToPath(import.meta.url));
    root = path.resolve(scriptDir, "..");
  }
  return { root, out, externalBins, updaterMode };
}

function isValidHttpsUrl(raw) {
  if (typeof raw !== "string" || raw.length === 0) return false;
  try {
    const parsed = new URL(raw);
    return parsed.protocol === "https:" && parsed.hostname.length > 0;
  } catch {
    return false;
  }
}

function stripTomlComment(line) {
  let inDouble = false;
  let inSingle = false;
  let escaped = false;
  for (let i = 0; i < line.length; i += 1) {
    const ch = line[i];
    if (inDouble) {
      if (escaped) {
        escaped = false;
      } else if (ch === "\\") {
        escaped = true;
      } else if (ch === "\"") {
        inDouble = false;
      }
    } else if (inSingle) {
      if (ch === "'") {
        inSingle = false;
      }
    } else if (ch === "\"") {
      inDouble = true;
    } else if (ch === "'") {
      inSingle = true;
    } else if (ch === "#") {
      return line.slice(0, i);
    }
  }
  return line;
}

function parseTomlStringValue(raw) {
  const trimmed = raw.trim();
  if (trimmed.startsWith("\"") && trimmed.endsWith("\"") && trimmed.length >= 2) {
    try {
      const parsed = JSON.parse(trimmed);
      return typeof parsed === "string" ? parsed : null;
    } catch {
      return null;
    }
  }
  if (trimmed.startsWith("'") && trimmed.endsWith("'") && trimmed.length >= 2) {
    const inner = trimmed.slice(1, -1);
    if (inner.includes("'")) {
      return null;
    }
    return inner;
  }
  return null;
}

export function parseFlatTomlStrings(content) {
  const result = new Map();
  let inSection = false;
  for (const rawLine of content.split(/\r?\n/)) {
    const line = stripTomlComment(rawLine).trim();
    if (!line) continue;
    if (/^\[/.test(line)) {
      inSection = true;
      continue;
    }
    if (inSection) continue;
    const eqIndex = line.indexOf("=");
    if (eqIndex <= 0) continue;
    const key = line.slice(0, eqIndex).trim();
    const rawVal = line.slice(eqIndex + 1).trim();
    const parsed = parseTomlStringValue(rawVal);
    if (parsed !== null) {
      result.set(key, parsed);
    }
  }
  return result;
}

export function resolveTauriBrandConfig(
  root,
  { externalBins = [], updaterMode = "off", env = process.env } = {},
) {
  const brandPath = path.join(root, "branding", "brand.toml");
  let brandRaw;
  try {
    brandRaw = readFileSync(brandPath, "utf8");
  } catch (err) {
    throw new Error(`branding/brand.toml の読み込みに失敗しました: ${err.message}`);
  }

  const brandFields = parseFlatTomlStrings(brandRaw);
  const appName = brandFields.get("app_name");
  const bundleIdentifier = brandFields.get("bundle_identifier");

  if (!appName || appName.trim().length === 0) {
    throw new Error("branding/brand.toml に必須フィールド app_name が未定義または空です。");
  }
  if (!bundleIdentifier || bundleIdentifier.trim().length === 0) {
    throw new Error(
      "branding/brand.toml に必須フィールド bundle_identifier が未定義または空です。",
    );
  }

  const versionPath = path.join(root, "VERSION");
  let versionRaw;
  try {
    versionRaw = readFileSync(versionPath, "utf8");
  } catch (err) {
    throw new Error(`VERSION の読み込みに失敗しました: ${err.message}`);
  }

  const simver = versionRaw.replace(/\r?\n$/, "");
  if (!SIMVER_RE.test(simver)) {
    throw new Error(
      `VERSION の形式が不正です: ${JSON.stringify(simver)} (期待形式: MAJOR.MINOR or MAJOR.MINOR.PATCH)`,
    );
  }

  const config = {
    productName: appName,
    version: toManifestVersion(simver),
    identifier: bundleIdentifier,
  };

  // 既存の tauri.conf.json に静的ウィンドウ定義がある場合のみ先頭ウィンドウのタイトルを上書きする。
  // 静的ウィンドウが空配列（Rust 動的ウィンドウ生成構成）の場合は空のまま維持する。
  const tauriConfPath = path.join(root, "crates", "nexum-desktop", "tauri.conf.json");
  if (existsSync(tauriConfPath)) {
    const tauriConf = JSON.parse(readFileSync(tauriConfPath, "utf8"));
    const windows = tauriConf?.app?.windows;
    if (Array.isArray(windows) && windows.length > 0) {
      config.app = {
        windows: windows.map((win, index) =>
          index === 0 ? { ...win, title: appName } : { ...win },
        ),
      };
    }
  }

  if (Array.isArray(externalBins) && externalBins.length > 0) {
    config.bundle = {
      externalBin: [...externalBins],
    };
  }

  // Developer ID 証明書が環境変数で与えられ、かつ APPLE_SIGNING_IDENTITY が明示されていない場合、
  // ベース設定の signingIdentity: "-" と証明書 CN 部分一致検査の競合を避けるため null で上書きする。
  const appleCertificate =
    typeof env?.APPLE_CERTIFICATE === "string" ? env.APPLE_CERTIFICATE.trim() : "";
  const appleSigningIdentity =
    typeof env?.APPLE_SIGNING_IDENTITY === "string" ? env.APPLE_SIGNING_IDENTITY.trim() : "";
  if (appleCertificate.length > 0 && appleSigningIdentity.length === 0) {
    config.bundle = {
      ...(config.bundle ?? {}),
      macOS: {
        ...(config.bundle?.macOS ?? {}),
        signingIdentity: null,
      },
    };
  }

  if (updaterMode !== "off" && updaterMode !== "on" && updaterMode !== "auto") {
    throw new Error(`未対応の updaterMode です: ${String(updaterMode)}`);
  }

  if (updaterMode === "on" || updaterMode === "auto") {
    const updaterPubkey = (brandFields.get("updater_pubkey") ?? "").trim();
    const updaterEndpoint = (brandFields.get("updater_endpoint") ?? "").trim();

    if (updaterMode === "on") {
      if (!updaterPubkey) {
        throw new Error(
          "branding/brand.toml に updater_pubkey が未定義または空です（--updater 指定時は必須）。",
        );
      }
      if (!updaterEndpoint) {
        throw new Error(
          "branding/brand.toml に updater_endpoint が未定義または空です（--updater 指定時は必須）。",
        );
      }
      if (!isValidHttpsUrl(updaterEndpoint)) {
        throw new Error(
          `branding/brand.toml の updater_endpoint は有効な https:// URL である必要があります: ${JSON.stringify(updaterEndpoint)}`,
        );
      }
      config.bundle = {
        ...(config.bundle ?? {}),
        createUpdaterArtifacts: true,
      };
      config.plugins = {
        updater: {
          pubkey: updaterPubkey,
          endpoints: [updaterEndpoint],
        },
      };
    } else {
      const signingPrivateKey =
        typeof env?.TAURI_SIGNING_PRIVATE_KEY === "string"
          ? env.TAURI_SIGNING_PRIVATE_KEY.trim()
          : "";
      if (updaterPubkey && isValidHttpsUrl(updaterEndpoint) && signingPrivateKey.length > 0) {
        config.bundle = {
          ...(config.bundle ?? {}),
          createUpdaterArtifacts: true,
        };
        config.plugins = {
          updater: {
            pubkey: updaterPubkey,
            endpoints: [updaterEndpoint],
          },
        };
      }
    }
  }

  return config;
}

function main() {
  let root;
  let out;
  let externalBins;
  let updaterMode;
  try {
    ({ root, out, externalBins, updaterMode } = parseArgs(process.argv.slice(2)));
  } catch (err) {
    console.error(`Tauri ブランド設定解決エラー: ${err.message}`);
    process.exit(1);
  }

  let config;
  try {
    config = resolveTauriBrandConfig(root, { externalBins, updaterMode, env: process.env });
  } catch (err) {
    console.error(`Tauri ブランド設定解決エラー: ${err.message}`);
    process.exit(1);
  }

  const json = `${JSON.stringify(config, null, 2)}\n`;
  if (out) {
    mkdirSync(path.dirname(out), { recursive: true });
    writeFileSync(out, json, "utf8");
  } else {
    process.stdout.write(json);
  }
}

const isDirectRun =
  process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isDirectRun) {
  main();
}
