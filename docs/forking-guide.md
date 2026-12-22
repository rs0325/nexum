# フォーク・独自ブランディング拡張ガイド

Nexum は、独自ブランド・プリセット・カスタムドライバー・UI 拡張を追加する際にも**コア層への変更をゼロ**に保てるよう、変更頻度の高い拡張点を以下 **4 つの末端境界** に隔離しています。

| # | フォーク境界パス | カスタマイズ対象 |
| :---: | :--- | :--- |
| 1 | `branding/` | アプリ名、CLI / デーモン名、バンドル識別子、リポジトリ URL、データディレクトリ名、既定ポート、CSS テーマ変数 |
| 2 | `presets/` | 内蔵ハーネス定義、LLM プロバイダ定義、外部エージェント CLI 定義、クラウド接続テンプレート |
| 3 | `crates/nexum-extensions/src/registry.rs` | 追加 `AgentDriver` / `CloudConnector` / `SessionImporter` の Rust 登録点 |
| 4 | `apps/web/src/extensions/` | 追加 Dock パネル・カスタム Workflow Canvas ノードの React 登録点 |

本書では架空のフォークブランド **`AcmeForge`** を例に、4 境界それぞれのカスタマイズ手順と上流追従フローを説明します。

---

## 1. フォーク境界 #1: `branding/`

### 1.1 `branding/brand.toml`

既定の内容を確認し、ブランド識別子を差し替えます。

```toml
# branding/brand.toml (AcmeForge 例)
app_name = "AcmeForge"
cli_name = "acmeforge"
daemon_name = "acmeforged"
bundle_identifier = "com.example.acmeforge"
repo_url = "https://example.com/acmeforge"
data_dir_name = "acmeforge"
default_daemon_port = 48920
```

### 1.2 `branding/theme.css`

`branding/theme.css` の CSS カスタムプロパティ（ダーク `:root` およびライト `[data-theme="light"]`）を編集して、背景色・アクセント色・5 状態カラー・タイポグラフィを変更できます。

```css
:root {
  --nx-accent: #10b981;
  --nx-accent-hover: #34d399;
  --nx-accent-soft: rgba(16, 185, 129, 0.16);
}

[data-theme="light"] {
  --nx-accent: #059669;
  --nx-accent-hover: #047857;
  --nx-accent-soft: rgba(5, 150, 105, 0.12);
}
```

### 1.3 Tauri デスクトップビルドでのブランド解決フロー

`crates/nexum-desktop/tauri.conf.json` を直接書き換える必要はありません。`scripts/resolve-tauri-brand-config.mjs` が `branding/brand.toml` と `VERSION` を読み込み、Tauri CLI v2 の `--config` に渡す上書き JSON（`productName`, `version`, `identifier`）を生成します。

```bash
# 上書き設定 JSON を生成して確認
node scripts/resolve-tauri-brand-config.mjs --out target/tauri-brand-config.json
```

また、デスクトップシェル（`crates/nexum-desktop/src/daemon.rs` の `resolve_daemon_binary`）は実行ディレクトリとその親ディレクトリから次の優先順でデーモンバイナリを解決します。

1. `brand.daemon_binary_name()`（例: `acmeforged` / Windows は `acmeforged.exe`）
2. 開発ビルド時のフォールバック: Cargo 既定の `nexumd`（Windows は `nexumd.exe`）

### 1.4 自動アップデートの配布先と署名公開鍵

デスクトップ版の更新確認先と署名検証用公開鍵も `branding/brand.toml` に隔離されています。フォーク版では自分の配布先と鍵へ差し替えてください。

```toml
# branding/brand.toml (AcmeForge 例)
updater_endpoint = "https://example.com/acmeforge/releases/latest/download/latest.json"
updater_pubkey = "<minisign 公開鍵（Base64）>"
```

- `scripts/resolve-tauri-brand-config.mjs` は `--updater` 指定時に両項目を必須とし、`updater_endpoint` は `https://` URL のみを受け付けます。自動モードでは両項目と署名用秘密鍵（環境変数 `TAURI_SIGNING_PRIVATE_KEY`）が揃った場合だけ Tauri アップデーター設定を出力します。
- リリース時は `latest.json` と各インストーラの `.sig`（Ed25519 / Minisign 署名）を決定論的に配布します。デスクトップ UI は起動 5 秒後・4 時間ごと・フォアグラウンド復帰時に更新を確認し、署名検証・稼働中デーモンのグレースフル停止・適用・再起動までを 1 クリックで行います。

### 1.5 macOS バンドル署名（既定 Ad-hoc / Developer ID 証明書）

- 既定では `crates/nexum-desktop/tauri.conf.json` に `bundle.macOS.signingIdentity = "-"` を設定しており、macOS ビルド時に Tauri 標準の Ad-hoc バンドル署名（`Contents/_CodeSignature/CodeResources` 封緘）が `.app` / `.app.tar.gz` / `.dmg` の全経路で一貫適用されます。
- フォーク環境で Apple Developer ID 証明書による署名へ切り替える場合は、環境変数 `APPLE_CERTIFICATE`（Base64 証明書）と `APPLE_CERTIFICATE_PASSWORD`（必要に応じて `APPLE_SIGNING_IDENTITY`）を設定してください。
- `APPLE_CERTIFICATE` が非空かつ `APPLE_SIGNING_IDENTITY` が未指定/空のときは、`scripts/resolve-tauri-brand-config.mjs` が自動的に `bundle.macOS.signingIdentity: null` を上書き出力して Tauri 標準の証明書自動検出へ委譲するため、`tauri.conf.json` を直接編集する必要はありません。

---

## 2. フォーク境界 #2: `presets/`

コードを変更せず TOML / Markdown を編集（プロバイダ・外部エージェント項目やワークスペース別ハーネスは追加）するだけで、標準プリセットを差し替え・カスタマイズできます。

```text
presets/
├── clouds/
│   ├── aws-ssm.toml
│   ├── colab-enterprise.toml
│   └── gcp-iap.toml
├── drivers/
│   └── external-agents.toml
├── harnesses/
│   ├── default.toml
│   └── prompts/
│       ├── base.md
│       └── compaction.md
└── providers/
    └── default.toml
```

- **内蔵ハーネス**: 組み込みハーネスは `presets/harnesses/default.toml`（および `prompts/base.md`、`prompts/compaction.md`）を編集して差し替えます（7 軸: `[prompt]`, `[context]`, `[tools]`, `[policy]`, `[hooks]`, `[models]`, `[workflow]`）。ワークスペース別の追加ハーネスは `<workspace>/.<data_dir_name>/harnesses/<name>.toml` に配置します。
- **LLM プロバイダ追加**: `presets/providers/default.toml` に `[[providers]]` ブロックを追加（認証二層分離のため、`ProviderAuthScheme` の許可値は `keyring_api_key` / `cloud_iam` / `none_local_only` の 3 種のみ）。
- **外部エージェント追加**: `presets/drivers/external-agents.toml` に `[[drivers]]` ブロックを追加。
- **クラウド接続プリセット**: 組み込みクラウドプリセットは既存 3 ファイル（`presets/clouds/gcp-iap.toml`, `aws-ssm.toml`, `colab-enterprise.toml`）のカスタマイズが境界 #2 です。新規クラウド接続プリセットを追加する場合は、フォーク境界 #3（`crates/nexum-extensions/src/registry.rs` の `extra_cloud_connectors()`）で登録します。

---

## 3. フォーク境界 #3: `crates/nexum-extensions/src/registry.rs`

コア層を変更せず、`crates/nexum-extensions/src/registry.rs` の 3 つの公開フック関数へ追加実装を登録します。

- `pub fn extra_drivers() -> Vec<Arc<dyn AgentDriver>>`
- `pub fn extra_cloud_connectors() -> Vec<CloudPresetDescriptor>`
- `pub fn extra_importers() -> Vec<Arc<dyn SessionImporter>>`

```rust
// crates/nexum-extensions/src/registry.rs (AcmeForge 登録例)
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nexum_contracts::{CloudPresetDescriptor, ImportSourceKind};
use nexum_core::driver::{
    AgentDriver, AuthLayer, BoxFuture, DriverAvailability, DriverCapabilities, DriverError,
    DriverEventSender, DriverTurnInput, LiveSession, SessionStartSpec,
};
use nexum_core::importer::{
    DiscoveredSourceFile, ImportError, ImportedConversation, SessionImporter,
};

struct AcmeLiveSession;

impl LiveSession for AcmeLiveSession {
    fn external_session_id(&self) -> Option<String> {
        None
    }

    fn send_turn<'a>(
        &'a self,
        _input: DriverTurnInput,
    ) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }

    fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }
}

struct AcmeDriver;

impl AgentDriver for AcmeDriver {
    fn driver_id(&self) -> &str {
        "acmeforge-agent"
    }

    fn display_name(&self) -> &str {
        "AcmeForge Agent"
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            supports_streaming: true,
            supports_native_resume: false,
            supports_fork_session: false,
            supports_cancel: true,
            supports_remote_target: false,
            auth_layer: AuthLayer::ApiKeyOrIam,
        }
    }

    fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
        Box::pin(async {
            DriverAvailability {
                available: true,
                resolved_command: None,
                reason: None,
            }
        })
    }

    fn start_session<'a>(
        &'a self,
        _spec: SessionStartSpec,
        _event_tx: DriverEventSender,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        Box::pin(async { Ok(Arc::new(AcmeLiveSession) as Arc<dyn LiveSession>) })
    }
}

struct AcmeImporter;

impl SessionImporter for AcmeImporter {
    fn source_kind(&self) -> ImportSourceKind {
        ImportSourceKind::Codex
    }

    fn display_name(&self) -> &'static str {
        "AcmeForge Importer"
    }

    fn default_native_driver_id(&self) -> Option<&'static str> {
        None
    }

    fn discover(&self, _search_roots: &[PathBuf]) -> Vec<DiscoveredSourceFile> {
        Vec::new()
    }

    fn parse_file(&self, _path: &Path) -> Result<ImportedConversation, ImportError> {
        Err(ImportError::UnsupportedFormat("acmeforge".to_owned()))
    }
}

pub fn extra_drivers() -> Vec<Arc<dyn AgentDriver>> {
    vec![Arc::new(AcmeDriver)]
}

pub fn extra_cloud_connectors() -> Vec<CloudPresetDescriptor> {
    vec![CloudPresetDescriptor {
        preset_id: "acmeforge-cloud".to_owned(),
        display_name: "AcmeForge Cloud".to_owned(),
        description: "Custom cloud connector registered from fork boundary #3".to_owned(),
        auth_layer: AuthLayer::ApiKeyOrIam,
        required_binaries: Vec::new(),
        available: true,
        missing_binaries: Vec::new(),
        profiles: Vec::new(),
        unsupported_notice_i18n_key: None,
    }]
}

pub fn extra_importers() -> Vec<Arc<dyn SessionImporter>> {
    vec![Arc::new(AcmeImporter)]
}
```

※ 上流既定ブランド（`bundle_identifier == "dev.nexum.desktop"`）でのテストではこれら 3 関数が空を返すことを検証しています。独自ブランドへ変更したフォークでは自由に追加できます。

---

## 4. フォーク境界 #4: `apps/web/src/extensions/`

`apps/web/src/extensions/index.ts` は Dock および Canvas の遅延チャンクから読み込まれるため、初期バンドルサイズに影響を与えずにカスタム UI を登録できます。

実ファイル `apps/web/src/extensions/index.ts` は `.ts` 拡張子のエントリポイントであるため、React コンポーネント（JSX）は `.tsx` ファイルへ分離し、`index.ts` から `import` して登録します。

```tsx
// apps/web/src/extensions/acmePanels.tsx (AcmeForge コンポーネント例)
import type {
  CanvasNodeExtensionProps,
  DockPanelExtensionProps,
} from "./registry";

export function AcmeStatusPanel({
  workspaceId,
  instanceId,
}: DockPanelExtensionProps) {
  return (
    <div>
      AcmeForge Status ({workspaceId} / {instanceId})
    </div>
  );
}

export function AcmeCanvasNode({
  node,
  tone,
  selected,
}: CanvasNodeExtensionProps) {
  return (
    <div data-tone={tone} data-selected={selected}>
      {node.title}
    </div>
  );
}
```

```ts
// apps/web/src/extensions/index.ts (AcmeForge 登録例)
import { AcmeCanvasNode, AcmeStatusPanel } from "./acmePanels";
import {
  registerCanvasNodeExtension,
  registerDockPanelExtension,
} from "./registry";

export * from "./registry";

registerDockPanelExtension({
  panelTypeId: "acmeforge.status",
  title: "AcmeForge Status",
  component: AcmeStatusPanel,
});

registerCanvasNodeExtension({
  nodeType: "acmeforge.stage",
  component: AcmeCanvasNode,
});
```

---

## 5. 上流追従（コンフリクト最小化）ワークフロー

変更を上記 4 境界のみに限定しておくことで、上流 `develop` / `main` の更新をコア層コンフリクトなしで取り込めます。

```bash
# 初回のみ上流リモートを登録
git remote add upstream https://github.com/rs0325/nexum.git

# 定期的な追従
git fetch upstream develop
git rebase upstream/develop
```

---

## 6. フォーク後のセルフ検証手順

カスタマイズ完了後および上流追従後は、以下を実行してブランド解決・ライセンス通知・境界非結合を検証してください。

```bash
# 1. SimVer・Tauri ブランド設定解決
node scripts/check-simver.mjs
node scripts/resolve-tauri-brand-config.mjs

# 2. サードパーティライセンス通知の再生成と検証
node scripts/generate-third-party-notices.mjs
node scripts/generate-third-party-notices.mjs --check

# 3. フォーク境界スモークテスト（4 境界の統合検証）
node scripts/test-fork-smoke.mjs

# 4. 拡張クレート & Web ビルド検証
cargo test -p nexum-extensions
pnpm --dir apps/web typecheck
pnpm --dir apps/web test
pnpm --dir apps/web build
node apps/web/scripts/check-bundle-size.mjs
```
