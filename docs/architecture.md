# Nexum アーキテクチャ設計

本書は公開リポジトリ `rs0325/nexum` のアーキテクチャ設計正本です（**`v1.6` 同期済み**）。製品紹介と導入方法は [README.md](../README.md)、開発参加・ソースビルド・検証手順は [CONTRIBUTING.md](../CONTRIBUTING.md)、フォーク手順は [forking-guide.md](forking-guide.md) を参照してください。

---

## 1. 設計方針

### 1.1 ベース方針：クリーン新規作成（純 MIT + 既存 OSS 徹底再利用）

既存アプリのフォークではなく、**純 MIT ライセンスのクリーン新規リポジトリ**として構築されています。標準プロトコル（ACP / MCP）と実績ある OSS クレート・UI 部品を再利用し、軽量・高速起動とフォーク拡張性を両立させています。

- **Rust 常駐デーモン（`nexumd`）+ Tauri v2 薄型シェル**: 軽量・高速起動・バックグラウンド常駐・ヘッドレス Linux 稼働を同時に満たします。
- **純 MIT の維持**: `LICENSE` は MIT 単一とし、Apache-2.0 / MPL-2.0 / GPL 系プロジェクトからのソースコード転載・ベンダリングは行いません。
- **フォーク拡張性の初期設計**: 変更頻度の高い拡張点を 4 つの末端境界に隔離し、上流追従時のコンフリクトを最小化します。

### 1.2 領域別「再利用 / 薄いアダプター / 自作（最適化・差別化）」マップ

「無駄な再開発はしない（最適化・差別化に不可欠な中核のみ自作）」に基づき、責務を 3 層に分離します。

| 領域 | 区分 | 採用技術・OSS（ライセンス） | 方針・境界 |
| :--- | :---: | :--- | :--- |
| **デスクトップシェル / トレイ** | 再利用 | **Tauri v2** (`MIT OR Apache-2.0`) | OS 標準 WebView（WebView2 / WebKit / WebKitGTK）、システムトレイ、単一インスタンス制御を利用。起動性能は `docs/benchmarks/m0-startup.md` にて実測済み。 |
| **常駐サーバー / 非同期基盤** | 再利用 | **`tokio` + `axum` + `tower-http`** (`MIT`) | ローカル接続および Tailscale HTTPS 経由 PWA 配信・WebSocket / JSON-RPC を単一実装で提供。 |
| **外部エージェント会話プロトコル** | 再利用 + 薄アダプター | **`agent-client-protocol`** (`Apache-2.0`) | `codex-acp`、`gemini --acp`、`opencode acp`、`agy acp` は単一の `AcpDriver` で接続。Claude Code CLI のみ `ClaudeCliDriver`（`stream-json` ブリッジ）を提供。 |
| **ツール接続（MCP）** | 再利用 | **`rmcp`** (`Apache-2.0`) | 内蔵ハーネスの MCP クライアントおよび Nexum 内蔵 DB MCP ツール（承認ゲート付き）に利用。 |
| **内蔵カスタムハーネス** | **自作（中核差別化）** + 通信層再利用 | **`genai`** (`MIT OR Apache-2.0`) + **`rmcp`** / 実行制御: **`nexum-harness`**（自作） | 多プロバイダの SSE・Tool Call 正規化は `genai` を再利用し、プロンプト合成・コンテキスト圧縮・承認一時停止・6 フック実行・ステージ DAG 制御を Rust で実装。 |
| **ローカル端末（PTY）** | 再利用 | **`portable-pty`** (`MIT`) + **`@xterm/xterm`** (`MIT`) | OS 別 PTY（ConPTY / unix pty）や端末エミュレーションは再開発しない。 |
| **SSH / SFTP 通信** | 再利用 | **`russh` + `russh-sftp`** (`Apache-2.0`) | 非同期 SSH チャネル多重化と SFTP 転送に利用。OpenSSH `ProxyCommand` は OS 標準 `ssh` 標準入出力ストリームを `russh::client::connect_stream` へ接続。 |
| **クラウド接続（GCP / AWS / Colab）** | 薄アダプター | 公式 CLI: **`gcloud`** (IAP) / **`aws` + `session-manager-plugin`** (SSM) | IAP や SSM のプロトコル・IAM 認証は再実装せず、公式 CLI の標準入出力トンネル上に `russh` を通す薄いコネクタのみ実装。 |
| **OS ユーザー排他貸出（Lease）** | **自作（中核差別化）** | **`nexum-lease`**（自作）+ `sqlx` | `host + os_user + scope` の排他ロック、フェンシングトークン（`lease_epoch`）、待機キュー、TTL / 切断自動解放、強制回収、監査ログを実装。 |
| **DB 永続化 & 対象 DB 管理** | 再利用 + 薄アダプター | **`sqlx`** (`MIT OR Apache-2.0`), **`sqlparser`** (`Apache-2.0`) | Nexum 状態 DB（SQLite 既定 / PostgreSQL 共有）は `sqlx`。対象 DB 閲覧・承認付き MCP は `sqlparser` で Fail-Closed 読取/更新判定。 |
| **画面分割 / 視覚 Canvas / 多言語** | 自作 + 再利用 | フラット座標投影型最大 4 ペイン分割（自作）、**`@xyflow/react`** (`MIT` core)、**`i18next`** (`MIT`) | 有償版パッケージは使用禁止。上部タブレスのフラット座標投影型分割および 3 ビューを同一正規化ストアから投影する統合層を自作。 |
| **スマホ遠隔 / 認証 / Web Push** | 再利用 + 薄アダプター | **Tailscale** + **`p256` / `aes-gcm` / `ciborium` / `hkdf` / `hmac` / `qrcode`** (`MIT OR Apache-2.0`) | 到達と TLS 証明書は `tailscale serve` / HTTPS リバースプロキシに委譲。純 Rust WebAuthn Passkey、`__Host-` Cookie、自己完結 ECDSA P-256 VAPID Web Push（RFC 8291/8292）を統合。 |
| **PC グループ接続（`v1.6`）** | **自作（中核差別化）** + 通信層再利用 | **`axum` WebSocket** / **`tokio-tungstenite`** / **`reqwest`** | 1-Hop Hub 型のピアトンネル、招待・失効、透過 RPC ルーター、SSRF 防御は自作。WS・HTTP 通信層は既存クレートを再利用。 |
| **プロバイダーアイコン（`v1.6`）** | 再利用 | **`@lobehub/icons-static-svg`** (`MIT`) | モデル・プロバイダーのブランドアイコンを MIT の静的 SVG 集へ統一し、遅延アセットとして読み込む。 |

### 1.3 ライセンス方針（純 MIT 維持とサードパーティ通知）

1. **ソースリポジトリの純 MIT 維持**: `LICENSE` は MIT 単一とし、Apache-2.0 / MPL-2.0 / GPL 系プロジェクトからのソースコード転載・ベンダリングを禁止します。
2. **依存パッケージ検査の CI 自動化**: `deny.toml`（`cargo-deny`）およびフロントエンドライセンス検査で、許可リスト以外のライセンス（`GPL-*`, `LGPL-*`, `AGPL-*`, `SSPL-*`, `MPL-2.0`、商用パッケージ等）を自動拒否します。
   - `MPL-2.0` は原則拒否としつつ、Tauri v2 の必須推移依存 5 クレート（`option-ext`, `cssparser`, `cssparser-macros`, `dtoa-short`, `selectors`、いずれも未改変の crates.io 依存）に限定したクレート単位例外（`[[licenses.exceptions]]`）のみを許可し、配布時に `THIRD_PARTY_NOTICES.html` へ明記します。
3. **配布バイナリでの通知同梱と閲覧経路**: 純 Node.js スクリプト **`scripts/generate-third-party-notices.mjs`**（CI では `--check` モードで差分ゼロを検証）から **`THIRD_PARTY_NOTICES.html`**（各依存ライセンス全文・`NOTICE` を統合）を自動生成します。
   - Tauri `bundle.resources` 経由でデスクトップ配布物へ同梱
   - `nexumd` の `GET /notices` および `GET /third-party-notices.html` で配信
   - Web UI の設定モーダル内 **アプリ情報 / サードパーティライセンス** から閲覧可能

---

## 2. プロセス分離構成と起動・メモリ最適化

エージェント実行・SSH・Lease・DB を GUI プロセスに持たせず、**常駐デーモン `nexumd` と表示クライアント（Tauri v2 / スマホ PWA）を完全分離**しています。

```mermaid
flowchart LR
  subgraph Clients["単一フロントエンド資産 (apps/web: Vite + React)"]
    Desktop["Tauri v2 Shell (nexum-desktop)\nOS WebView + System Tray"]
    Mobile["スマホ / 別 PC (Installable PWA)\nTailscale HTTPS / Reverse Tunnel"]
  end

  subgraph Daemon["nexumd (Rust 単一バイナリ常駐デーモン)"]
    RPC["RPC & Event Bus\n(axum JSON-RPC + WS seq_id 配信 / Binary PTY Stream)"]
    Auth["Auth & Pairing\n(Loopback Token / QR + Passkey / __Host- Cookie / VAPID Push)"]
    SessionMgr["Session & Workflow Orchestrator"]
    Inbox["Attention Inbox\n(承認・質問・競合ストック)"]
    Lease["Lease Engine\n(host + os_user + scope 排他制御)"]
    Drivers["AgentDriver 統合層"]
    DB["Storage\n(sqlx: SQLite WAL 既定 / PostgreSQL 共有)"]
  end

  Desktop <-->|"127.0.0.1 Token + WS (Warm 即時接続)"| RPC
  Mobile <-->|"Tailscale TLS + __Host- Cookie + WS"| RPC

  RPC --> Auth --> SessionMgr
  SessionMgr <--> Inbox
  SessionMgr <--> Lease
  SessionMgr <--> Drivers
  SessionMgr <--> DB
  Lease <--> DB

  Drivers --> Harness["内蔵 nexum-harness\n(genai SSE + rmcp + stdio hooks)"]
  Drivers --> ACP["AcpDriver\n(codex-acp / gemini / opencode / agy)"]
  Drivers --> Claude["ClaudeCliDriver\n(stream-json + permission bridge)"]
  Lease --> Remote["russh / russh-sftp\nDirect / ProxyCommand / GCP IAP / AWS SSM"]

  RPC <--> Peer["Peer Group Engine (v1.6)\n/ws/peer トンネル + 透過 RPC ルーター"]
  Peer <-->|"招待参加 + ピアトークン (OS キーリング)"| OtherPC["別 PC の nexumd"]
  RPC --> Providers["Provider Connections (v1.6)\nCLI / 認証ライブ検出 + モデルカタログ"]
```

### HTTP エンドポイントと CLI オプション（`nexumd`）

ヘッドレス起動例:

```bash
nexumd \
  --host 127.0.0.1 \
  --port 47820 \
  --data-dir /path/to/nexum-data \
  --web-dist-dir apps/web/dist
```

| CLI オプション | 説明 |
| :--- | :--- |
| `--host <addr>` | リッスンアドレス（既定: `127.0.0.1`） |
| `--port <u16>` | リッスンポート（既定: `47820`、`branding/brand.toml` の `default_daemon_port`） |
| `--data-dir <path>` | SQLite DB・認証トークン・設定の保存先ディレクトリ |
| `--web-dist-dir <path>` | PWA / Web UI 静的配信ディレクトリ（`apps/web/dist` 等） |
| `--remote-origin <url>` | リモートアクセスで許可する HTTPS オリジン（カンマ区切りで複数指定可） |
| `-h`, `--help` | ヘルプ表示 |

`v1.6` 時点のヘッドレス・CLI 制御は `nexumd` バイナリを直接使用します（`nexum` CLI 名は `branding/brand.toml` の `cli_name` に定義）。

- **主要ルート**:
  - `GET /health`: ヘルスチェック
  - `POST /api/rpc`: JSON-RPC 2.0
  - `GET /ws`, `GET /ws/pty/{pty_id}`: イベントストリーム / バイナリ PTY ストリーム
  - `GET /api/auth/status`, `POST /api/auth/pairing/redeem`, `POST /api/auth/logout` 等: 遠隔認証 / WebAuthn Passkey
  - `GET /manifest.webmanifest`, `GET /sw.js`: PWA 配信
  - `GET /notices`, `GET /third-party-notices.html`: サードパーティライセンス通知配信（Web UI の設定モーダル内「アプリ情報」からも閲覧可能）
  - `GET /api/peer/health`, `POST /api/peer/join`, `GET /ws/peer`（`v1.6`）: PC グループのヘルスチェック・招待参加・双方向ピアトンネル。メインルーターと任意の LAN 専用リスナー（`0.0.0.0:<lan_port>`）の両方へマウント

### デスクトップシェルの起動・終了動作（`nexum-desktop`）

- `nexum-desktop` は同一ディレクトリ内の `nexumd` をバックグラウンドで自動起動し、カスタム統合タイトルバー付きで表示します。
- ウィンドウ `×` 閉鎖時は初回確認ダイアログから動作（トレイ格納 / アプリのみ終了 / `nexumd` 含め完全終了）を選択・永続化できます。トレイ格納後は Stage 1（非表示・即座復帰）となり、アイドル時間経過後またはトレイメニューから Stage 2（WebView 解放・`nexumd` のみ常駐）へ移行します。
- `--data-dir <path>`（または `NEXUM_DATA_DIR`）を指定すると、DB・設定・WebView プロファイルを隔離した別インスタンスとして起動できます。

### 高速起動・省メモリの設計原則

1. **2 段階トレイ常駐**: ウィンドウ閉鎖直後は Stage 1 として非表示化（`hide`）し、短時間内の再表示を即座に復帰（実測中央値 `7 ms`）。アイドルタイムアウト到達時またはトレイメニュー操作時に Stage 2 として WebView を破棄して OS へメモリを返却し、`nexumd`（実測アイドル RSS 中央値 `10.89 MB`）とトレイのみ常駐。
2. **コールドスタート並列化**: `nexum-desktop` が `nexumd` を非表示（Windows は `CREATE_NO_WINDOW`、Unix 系は独立セッション）で並列起動しつつ WebView を初期化（実測中央値 `788 ms`、基準 `< 800 ms`）。
3. **遅延ロード徹底**: `@xyflow/react`、`@xterm/xterm`、`mermaid`、差分ビューア、SFTP / DB Inspector、7 軸ハーネスエディタ、右インスペクタペイン、左サイドバー、インアプリファイルビューア、統合ブラウザー、各種独立モーダル（使用量・GitHub・リモートツール・設定・キーバインド・終了確認・プロジェクト管理・セッション作成・辞書・更新・リソースモニター・遠隔設定・インポート・プロバイダー設定・PC グループ設定等）および Prism シンタックスハイライトエンジンの **34 遅延チャンク**（`v1.6` 時点）を初期バンドルから分離し、`apps/web/scripts/check-bundle-size.mjs` で初期バンドル `< 150 KB gzip` および各遅延チャンクの非混入・存在を CI で継続監視。

---

## 3. ディレクトリ構成とフォーク境界 4 箇所

過剰な動的プラグイン VM（Wasm 等）は作らず、**変更頻度の高い拡張点を 4 つの末端境界に隔離**して `git rebase` 競合を最小化しています。

```text
nexum/
├── VERSION                      # SimVer 正本 ("1.6")
├── LICENSE                      # MIT (リポジトリ自身のソースコード)
├── THIRD_PARTY_NOTICES.html     # 自動生成サードパーティライセンス通知
├── deny.toml                    # cargo-deny ライセンス・脆弱性・ソース制限
├── branding/                    # [フォーク境界1] アプリ名・識別子・CSS テーマ変数
│   ├── brand.toml
│   └── theme.css
├── presets/                     # [フォーク境界2] コード変更不要の宣言的プリセット群
│   ├── clouds/                  #   gcp-iap.toml, aws-ssm.toml, colab-enterprise.toml
│   ├── drivers/                 #   external-agents.toml
│   ├── harnesses/               #   default.toml + prompts/{base,compaction}.md
│   └── providers/               #   default.toml
├── scripts/
│   ├── check-simver.mjs         # SimVer 一致・--expect-tag 検証
│   ├── resolve-tauri-brand-config.mjs # brand.toml + VERSION -> Tauri --config JSON
│   ├── bench-startup.mjs        # 起動時間・RSS 実測ベンチマーク
│   ├── generate-third-party-notices.mjs # THIRD_PARTY_NOTICES.html 生成 / --check
│   ├── test-fork-smoke.mjs      # フォーク境界 4 箇所スモークテスト
│   └── package-release.mjs      # 配布アーカイブ生成スクリプト
├── crates/
│   ├── nexum-contracts/         # 共有 RPC 型・AgentEvent・Lease・Harness・PWA 型 (TS 生成正本)
│   ├── nexum-core/              # セッション・Attention Inbox・Brand/Presets・SecretStore・トレイト
│   ├── nexum-storage/           # sqlx 永続化 (SQLite 0001-0012 / PostgreSQL migrations_pg/0001)
│   ├── nexum-harness/           # 内蔵 7 軸カスタム可能ハーネス (genai + rmcp + 6 hooks + DAG)
│   ├── nexum-drivers/           # 外部エージェント接続 (AcpDriver / ClaudeCliDriver / Mock / PTY / worktree)
│   ├── nexum-lease/             # 排他貸出ステートマシン・フェンシング・待機キュー・秘密マスク監査ログ
│   ├── nexum-remote/            # russh + russh-sftp + ProxyCommand/IAP/SSM ストリーム接続
│   ├── nexum-db-inspector/      # 対象ワークスペース DB 接続・sqlparser Fail-Closed 分類・承認 MCP
│   ├── nexum-importer/          # 他アプリ読み取り専用インポータ (12 ツール対応・大容量 SQLite WAL MVCC 読取)
│   ├── nexum-extensions/        # [フォーク境界3] 追加 Driver/Cloud/Importer 登録点 (registry.rs)
│   ├── nexum-worker/            # デタッチワーカー (シャドウランタイム・HMAC 認証 IPC・Session/PTY ホスト)
│   ├── nexumd/                  # 常駐デーモン + HTTP/WS/PWA 配信 + QR/Passkey + VAPID Web Push + PC グループ + プロバイダー接続検出
│   └── nexum-desktop/           # Tauri v2 デスクトップシェル・2 段階トレイ常駐
├── packages/
│   └── rpc-types/               # nexum-contracts からの自動生成 TS 型（手編集禁止）
└── apps/
    └── web/                     # 単一 React フロントエンド (Desktop WebView / Mobile PWA 共通)
        ├── scripts/
        │   └── check-bundle-size.mjs # 初期バンドル gzip 上限検証
        └── src/
            ├── core-store/      # WebSocket seq_id 同期・正規化状態ストア
            ├── views/           # WorkspaceDockView / WorkflowCanvasView / TriageInboxView
            ├── locales/         # ja/, en/ 翻訳 JSON
            └── extensions/      # [フォーク境界4] 追加 Dock パネル・カスタム Canvas ノード登録点
```

### 3.1 ワークスペース構成（13 クレート + 共有型 + 単一 Web UI）

| パス | 役割 |
| :--- | :--- |
| `crates/nexum-contracts` | 共有 RPC / イベント / Lease / Harness / PWA / PC グループ / プロバイダー接続の契約型（TS 型自動生成の単一正本） |
| `crates/nexum-core` | セッション管理、Attention Inbox、設定・ブランドローダ、`SecretStore`、`AgentDriver` / `SessionImporter` トレイト |
| `crates/nexum-storage` | `sqlx` 永続化層（SQLite WAL + FTS5 既定 / PostgreSQL 共有台帳モード）、マイグレーション `0001`〜`0012`・PG `0001` |
| `crates/nexum-drivers` | 外部エージェント接続（ACP 4 種 + Claude Code CLI + Mock）、`portable-pty` 端末管理、Git worktree 管理 |
| `crates/nexum-harness` | 7 軸カスタマイズ対応の内蔵ハーネス（`genai` SSE、`rmcp` MCP、6 フック、ステージ DAG 実行） |
| `crates/nexum-lease` | `host + os_user + scope` 排他 Lease エンジン、`lease_epoch` フェンシング、待機キュー、秘密マスク監査ログ |
| `crates/nexum-remote` | `russh` / `russh-sftp` 通信、ポートフォワード、`ProxyJump` / `ProxyCommand` / GCP IAP / AWS SSM 接続 |
| `crates/nexum-db-inspector` | 対象ワークスペース DB 接続（SQLite / PostgreSQL / MySQL）、`sqlparser` Fail-Closed 分類・承認ゲート付き内蔵 DB MCP |
| `crates/nexum-importer` | 12 ツールのローカル会話検出・読み取り専用インポート（大容量 SQLite のゼロコピー WAL MVCC 読取およびスナップショット対応） |
| `crates/nexum-extensions` | **フォーク境界 #3**: 追加 `AgentDriver` / `CloudConnector` / `SessionImporter` の登録点（`registry.rs`） |
| `crates/nexum-worker` | デタッチワーカー基盤（シャドウランタイム複製・3OS デタッチ起動・HMAC-SHA256 相互認証 IPC・`worker_seq` 無欠損リングバッファ・Session / PTY ワーカーホスト・`nexumd` 側 `WorkerClient`）。`nexumd` の切替中もセッションと端末を継続 |
| `crates/nexumd` | 常駐デーモン（HTTP / JSON-RPC / WS / PWA 配信 / QR + Passkey 認証 / 自己完結 VAPID Web Push / PC グループエンジン `peer_group.rs` / プロバイダー接続検出 `provider_connections.rs`） |
| `crates/nexum-desktop` | Tauri v2 薄型デスクトップシェル（カスタム統合タイトルバー・終了選択・2 段階トレイ常駐・`--data-dir` 隔離起動・デーモン自動起動） |
| `packages/rpc-types` | `nexum-contracts` から自動生成された TypeScript 型パッケージ（手編集禁止） |
| `apps/web` | デスクトップ / モバイル PWA 共通の単一 React + Vite UI（**フォーク境界 #4**: `src/extensions/`） |

フォーク境界 4 箇所の具体的なカスタマイズ手順と上流追従フローは [forking-guide.md](forking-guide.md) に集約しています。

---

## 4. 4 つの共有契約

1. **RPC & イベント型単一正本**: `crates/nexum-contracts` → `packages/rpc-types`（`export-types` により自動生成、CI で差分ゼロを検証）
2. **`AgentDriver` トレイト契約**: 外部ドライバー・内蔵ハーネス・UI の独立並列実装を可能にする統合契約
3. **`ExecutionTarget` & `LeaseToken` 契約**: ローカル／SSH リース先実行の最小抽象（`lease_id`, `lease_epoch` 必須）
4. **DB マイグレーション採番契約**:
   - SQLite（`crates/nexum-storage/migrations/`）:
     - `0001_init.sql`（M1: セッション・イベント `seq_id`・FTS5）
     - `0002_attention_and_canvas.sql`（M2: Attention Inbox・Canvas レイアウト）
     - `0003_harness_and_workflows.sql`（M3: ハーネス・ワークフロー・コンパクション）
     - `0004_leases_and_remotes.sql`（M4: 排他 Lease・リモート・監査ログ）
     - `0005_remote_pwa_and_imports.sql`（M5: QR ペアリング・Passkey・Web Push・インポート）
     - `0006_worker_detach_recovery.sql`（`v1.2`: デタッチワーカー復旧・PTY 再接続）
     - `0007_glossary_assistant.sql`（`v1.2`: 略語・専門用語アシスト辞書）
     - `0008_direct_session_handover.sql`（`v1.3`: ダイレクトセッション引継ぎ）
     - `0009_v1_5_projects_sidebar_glossary_and_usage.sql`（`v1.5`: `projects` テーブル、ワークスペース / セッション表示順・折り畳み・手動完了・思考レベル・稼働時刻、`glossary_entries` 4 スコープ拡張、使用量・ターン集計部分インデックス）
     - `0010_v1_5_rc4_permissions_and_scratch_workspace.sql`（`v1.5`: セッション権限モード `permission_mode`、隔離スクラッチワークスペース `is_scratch`）
     - `0011_v1_6_peer_groups.sql`（`v1.6`: PC グループ。`peer_local_identity`・`peer_groups`・`peer_group_members`）
     - `0012_v1_6_provider_connections.sql`（`v1.6`: プロバイダー接続設定 `provider_connections`）
   - PostgreSQL 共有台帳（`crates/nexum-storage/migrations_pg/`）:
     - `0001_shared_leases_and_remotes.sql`（M4: 複数 PC 共有 Lease 台帳）

---

## 5. 中核機能設計

### 5.1 内蔵カスタム可能ハーネス（`nexum-harness`）

- 外部エージェント（`AcpDriver` / `ClaudeCliDriver`）と `nexum-harness` を同一の `AgentDriver` トレイトと正規化イベントストリームで統合。
- 通信正規化に `genai`（SSE / Tool Call）および `rmcp`（MCP クライアント）を再利用し、7 軸の制御ループを Rust プロセス内で完結:
  1. `[prompt]` プロンプト合成 & Prompt Inspector
  2. `[context]` 圧縮（`sliding_window` / `structured_summary`）& スクラッチ退避 & `pinned_files`
  3. `[tools]` ネイティブツール & MCP 許可/拒否リスト
  4. `[policy]` 承認ルール & 予算サーキットブレーカー（`max_turns` / `max_input_tokens` / `max_cost_usd`）
  5. `[hooks]` 6 箇所の `stdio JSON` ライフサイクルフック
  6. `[models]` 役割別ルーティング & 認証二層分離（OS キーリング / IAM 直結、定額プラン CLI 認証失敗時の無断従量課金フォールバック禁止）
  7. `[workflow]` 異種ドライバー混在可能なステージ DAG ワークフロー

### 5.2 SSH/SFTP + 実行 OS ユーザー単位の排他貸出（`nexum-lease` / `nexum-remote`）

- `LeaseKey = (target_id, os_user, scope)` 単位の排他ロックと `lease_epoch: u64` フェンシングトークンにより、失効・強制回収時の旧チャネルを即時切断してゾンビ実行を遮断。
- `Queued` → `Active` ⇄ `GracePeriod` → `Expired` / `Released` / `Revoked` の状態遷移、待機キュー、秘密マスク付き監査ログを提供。
- `russh::client::connect_stream` により標準 SSH / Tailscale / `ProxyJump` / `ProxyCommand` / GCP IAP（`gcloud`）/ AWS SSM（`aws` + `session-manager-plugin`）を単一パイプラインで統合。

### 5.3 DB 対応（2 層の責務分離）

1. **Nexum 永続化・共有 DB (`crates/nexum-storage`)**: 既定 SQLite（WAL + FTS5）。複数 PC 共有時は PostgreSQL 共有台帳モードへ切替可能。
2. **ワークスペース対象 DB 管理 (`crates/nexum-db-inspector`)**: PostgreSQL / MySQL / SQLite の閲覧パネルおよび内蔵 MCP ツール（`nexum_db_schema`, `nexum_db_query`）。`sqlparser` Fail-Closed 静的分類により読取以外の更新・DDL・複文クエリは SHA-256 承認ゲート経由で Attention Inbox へ送信。

### 5.4 Attention Inbox & 3 ビュー即時切替

- WebSocket（`seq_id` 連番保証）同期の単一正規化ストアから **Workspace Dock**（上部タブレス・最大 4 ペインのフラット座標投影型リサイズ分割、分割/閉鎖時アンマウントゼロ）、**Workflow Canvas**（`@xyflow/react` 4 スコープ表示・ノード「開く」・モデル/稼働時間表示）、**Triage Inbox**（ワンキー回答）を即時切替。
- 5 状態カラー（実行中 = 青、回答待ち = 琥珀色、リース待機 = 紫、完了 = 緑、異常 = 赤）を `branding/theme.css` で統一管理。

### 5.5 スマホ遠隔操作（App Store 不要）

- **Tailscale HTTPS（`tailscale serve`）推奨**のレスポンシブ PWA。
- 60 秒単回 QR ペアリング、純 Rust WebAuthn Passkey 認証、`__Host-` HttpOnly Cookie セッション、端末失効時の即時 WS `4401` 切断。
- 自己完結 ECDSA P-256 **VAPID Web Push**（RFC 8291/8292、`410 Gone` 自動削除）＋ 補助 Webhook（Discord / Slack / ntfy）。
- **接続手順**:
  1. ホスト PC で `tailscale serve` を用い、ローカル `nexumd` へ HTTPS オリジンを公開します。
  2. `nexumd` に `--remote-origin https://<your-host>.<tailnet>.ts.net` と `--web-dist-dir apps/web/dist` を指定して起動します。
  3. デスクトップ UI の遠隔設定画面から 60 秒単回 QR コードを表示し、スマートフォンのカメラで開いて WebAuthn Passkey を登録します。
  4. iOS Safari / Android Chrome で「ホーム画面に追加」を実行すると、PWA として VAPID Web Push 通知を受信できます。

### 5.6 セッション移植・多言語（i18n）・SimVer・Post-v1.0 境界

- **セッション移植 (`crates/nexum-importer`)**: 12 ツールの会話ログを読み取り専用インポート（大容量 SQLite のゼロコピー WAL MVCC 読取対応、非公開内部 DB 書き換えなし）。
- **多言語（i18n）**: `ja`（第一基準）と `en` を同梱。
- **SimVer (`MAJOR.MINOR`)**: `VERSION` = `1.6`、3 桁マニフェスト = `1.6.0`。`scripts/check-simver.mjs` で一致検証。
- **汎用仮想画面確認システム（Post-v1.0 / `1.1+` 境界）**: `v1.0` 時点では VNC / WebRTC クレートや未使用の空抽象を導入していません。既存機構（Dock パネル URI、WS バイナリストリーム路、Lease サブスコープ）の延長上で、`1.1+` にて `crates/nexum-display` として非破壊追加できる境界のみ維持します。

### 5.7 `v1.5` 拡張契約・Desktop 統合・セキュリティ設計

- **新規 RPC（21 メソッド）**:
  - 論理プロジェクト: `project.list`, `project.create`, `project.update`, `project.delete`, `project.reorder`
  - ワークスペース拡張: `workspace.update`, `workspace.reorder`, `workspace.search_files`, `workspace.list_skills`
  - セッション / PTY 拡張: `session.update`, `session.delete`, `session.set_completed`, `session.reorder`, `session.stage_attachment`, `pty.delete`
  - 4 スコープ辞書 & ファイル閲覧 / 画像プレビュー: `glossary.import_scope`, `fs.preview_image`, `fs.read_file`, `fs.list_dir`
  - 右インスペクタ集計: `github.summary`, `usage.summary`
- **新規 `DaemonEvent`（8 種）**:
  - `ProjectUpdated`, `ProjectDeleted`, `ProjectsReordered`, `WorkspacesReordered`, `SessionsReordered`, `SessionDeleted`, `PtyDeleted`, `GlossaryUpdated`
- **初期バンドル予算 & 遅延チャンク監視**:
  - `apps/web/scripts/check-bundle-size.mjs` により初期ロード JS/CSS 合計を **`< 150 KB gzip`** に制限し、`LAZY_LIBRARIES` に登録した **34 遅延チャンク**（`v1.6` 時点。`WorkspaceDockView`・`Sidebar`・`mermaid`・`RightInspectorPane`・`SettingsModal`・`KeybindingsSettingsPanel`・`ProviderSettingsPanel`・`PeerGroupSettingsPanel`・`UsageModal`・`GithubModal`・`RemoteToolsModal`・`FileViewerModal`・`IntegratedBrowserModal`・`CloseConfirmModal`・`ProjectManageModal`・`SessionCreateModal`・`prismEngine` 等を含む）の初期混入およびチャンク欠落を自動検証。
- **UI アーキテクチャ刷新（`apps/web`）**:
  - **40px 単一行カスタムタイトルバー**: 非最大化時の折返し・縦伸びを解消し、空白領域の標準右クリックメニューを抑止。
  - **タブレス最大 4 分割 Workspace Dock**: フラット座標投影型のリサイズ分割で、分割・閉鎖時に既存ペインをアンマウントせずに状態を保持。
  - **標準権限モード & スクラッチワークスペース**: 5 種類の標準権限モード（`approval_required` / `auto_edit` / `auto` / `full_access` / `plan`）を UI・RPC・Claude CLI・ACP ドライバー・内蔵ハーネスで一貫処理。「ワークスペースなし（Scratch）」セッションは隔離スクラッチワークスペースへ自動格納し、ワークスペース 0 件時や Scratch 表示時でも `session.new` / サイドバー / 空状態ボタンから開始可能。
  - **独立モーダル群 & 左縦タブ 10 カテゴリ統合設定モーダル**: 消費率 `%` ドーナツゲージ（公式 CLI ローカルテレメトリ優先＋編集可能 5 時間 / 週間参考上限フォールバック、コンテキスト枠非混在）を備えた「使用量・上限」、GitHub、グループ見出しと選択中タブを明確化した縦ナビ「ハーネス設定」、縦タブ「リモートツール」を独立モーダル化。一般・外観（背景画像・Canvas ドット・文字視認性を保つカード不透明度 `0%`〜`100%`）・プロンプト・送信キー `composer.submit` や Canvas 連結ドラッグ `canvas.dragConnected` を含む全 24 操作キーボード録音キーバインド・通知音・辞書（700 語内蔵・ドラッグ選択登録）・遠隔アクセス・会話の引き継ぎ・閉じ方・アプリ情報を左縦タブ 10 カテゴリ統合設定モーダルへ集約（`v1.6` で「プロバイダー」「PC グループ」を加え全 12 カテゴリ）。
  - **右ペイン 2 ゾーン分離・Diff 視認性・開閉アニメーション・Canvas / Inbox 強化**: 右インスペクタペインを「共通（開いているビュー）」と「このセッション（Worktree・セッション単位のターミナル・サブエージェント / タスク）」へ分離。Diff ビューアの `+/-` マーカー・アクセントバー・変更バッジを高コントラスト化し、サイドバー・右ペイン・チャットカード・Inbox 一覧へ滑らかな開閉アニメーションを適用。Workflow Canvas の連結コンポーネント一括ドラッグと、Triage Inbox の折り畳み一覧ペイン（未処理件数付き復帰ボタン）を追加。
  - **共通エラーサニタイザ**: UI へ渡るエラー文字列を `apps/web/src/errors/formatUserError.ts` 経由に統一し、RPC エラーは `ErrorCode` 対応の翻訳文言のみ、内部パス・serde / SQLite 診断・JSON 断片は汎用文言へ置換。端末失効（WS Close 4401）は `ConnectionSnapshot.deviceRevoked` で判定し、`lastError` には翻訳済み文言のみを格納。
  - **Open Views**: `apps/web/src/open-views/openViewsStore.ts`（`useSyncExternalStore` 対応・最大 24 ビュー）がファイルビューアと統合ブラウザーを一元管理。シェルは前面表示中のビューだけをモーダルとしてマウントし、最小化中・非表示時はアンマウントしてネイティブ子 WebView を隠す。最小化時は右ペインを開き、トップバーの右ペインボタンへ最小化件数バッジを表示。再認証画面へ遷移すると全ビューを閉じる。
  - **Dock ⇔ サイドバー同期**: `WorkspaceDockView` の `onLayoutSessionsChange` でアクティブペインのセッションと全ペインの表示中セッションをシェルへ通知し、左サイドバーの選択中 / 分割表示中の強調へ反映。
  - **送信キーバインド**: 送信判定は `matchesKeybind(event, "composer.submit")` に一本化し、送信コンボ以外の `Enter` 系は改行（ライブ Markdown のリスト自動継続を含む）、IME 変換中・補完ポップオーバー表示中は送信しない。
- **Desktop カスタム統合タイトルバー・ネイティブ DragDrop・終了選択・隔離 `--data-dir` 起動（`crates/nexum-desktop`）**:
  - **カスタム統合タイトルバー & 外部起動 IPC**: 許可オリジンのメインウィンドウ（`ensure_authorized_main_window`）からのみ最小化・最大化トグル・閉鎖・ドラッグ開始・外部エディタ / URL 起動 IPC を受理し、ウィンドウ状態変化を `maximize_changed` イベントで同期。
  - **ネイティブ `DragDrop` 連携**: OS エクスプローラーからのファイル / フォルダドロップを WebView へ橋渡しし、ワークスペース境界外ファイルも一時許可証付きで安全に添付ステージング。
  - **終了選択永続化（`close_behavior.rs`）**: `<data_dir>/desktop-settings.json`（最大 16 KiB、スキーマ版管理）に `ask`（既定）/ `tray` / `quit_app` / `quit_all` を原子的書込で保存。`ask` 時は WebView 側の確認モーダルへ委譲し、UI 未準備時でも安全なフォールバック動作を維持。
  - **隔離 `--data-dir` / `NEXUM_DATA_DIR` 起動**: 既定データディレクトリ以外が指定された場合は単一インスタンスロックを通常起動と分離し、子 `nexumd` のデータ保存先および OS WebView のユーザーデータプロファイルを当該 `--data-dir` 配下へ隔離して、本番環境へ影響せず検証・複数環境並走が可能。
  - **ネイティブ子 WebView 統合ブラウザー**: デスクトップ版の統合ブラウザーは Tauri v2 の子 WebView をモーダルの描画領域へ矩形追従させて表示し、`iframe` 埋め込みを拒否するサイトも表示可能。Windows では OS ネイティブ音声認識を音声入力へ連携。
- **多層防御セキュリティ**:
  - `fs.preview_image`・`fs.read_file`・`fs.list_dir` およびデスクトップ外部起動コマンドは、入力パス正規化・UNC / デバイス名前空間 / 予約デバイス名 / NTFS ADS / リモート `file://` 遮断・`fs::canonicalize` 後の解決先再検証・MIME / サイズ / バイナリ制御を適用しつつ、ワークスペース外のローカル成果物（外部 CLI アーティファクトや未登録 Worktree 等）も閲覧・外部起動可能とする。Web UI の HTML+CSS プレビューはサンドボックス化 `iframe` で隔離描画。

### 5.8 `v1.6` PC グループ接続（`peer_group`）& 透過 RPC ルーター

- **トポロジー**: 1-Hop Hub 型。グループ作成 PC（`owner`）がハブとなり、参加 PC（`member`）はハブへアウトバウンド WebSocket（`GET /ws/peer`）で接続します。ピアトンネルは `Snapshot` / `MembersSync` / `LocalEvent` を双方向に流し、別 PC のワークスペース・セッション・要対応・ローカルパスや `endpoint_override` を秘匿済みのプロバイダー接続・利用可能モデル（`provider_connections`）を同期します。
- **契約**: RPC `peer_group.status` / `peer_group.create` / `peer_group.update_settings` / `peer_group.create_invite` / `peer_group.join` / `peer_group.leave` / `peer_group.revoke_member` / `peer_group.reconnect`、`DaemonEvent` `PeerGroupChanged` / `PeerSnapshotSynced` / `PeerSessionUpdated` / `PeerSessionDeleted` / `PeerAgentEvent` / `PeerAttentionUpdated`（プロバイダー接続の `ProviderConnectionsChanged` と合わせ `v1.6` 追加は計 7 バリアント、5.9 節参照）。`peer_group.status` 以外の管理系 RPC はループバック接続からのみ受理し、遠隔 PWA からは操作できません。
- **招待・認証**: 招待コードは 60 秒有効・単回使用で、SHA-256 定数時間比較により検証します。招待 URI（`nexum-peer://...`）と QR コードで配布でき、参加後のピアトークンは OS キーリング（`SecretStore`）にのみ保存します。メンバー失効（`revoke_member`）で即座に接続を遮断します。
- **接続経路**: 同一 LAN 向けの任意の LAN 専用リスナー（IPv4 `0.0.0.0:<lan_port>` に加え `socket2` の `only_v6(true)` で IPv6 `[::]:<lan_port>` もベストエフォートでデュアルスタック待受し、OS 自動割当ポートも SQLite へ永続化）と、Tailscale / WireGuard / NetBird / ZeroTier / HTTPS リバースプロキシ等の公開 URL を併用できます。`sysinfo::Networks`・ホスト名解決・拡張 UDP ルートプローブ（CGNAT `100.64.0.0/10`・RFC1918・IPv6 ULA `fc00::/7`）・RFC 1123 ホスト名から到達可能エンドポイントを優先度順に自動検出し、招待 URI・`PeerJoinResponse`・`MembersSync` で候補 URL 一覧を配信します。参加時は `GET /api/peer/health` のチャレンジ・レスポンス（`x-nexum-peer-challenge` / `invite_proof`）で検証済み `SocketAddr` ごとに正規 Owner の本人性を確認してから `invite_code` を送信し、WS 再接続時も `owner_proof` 一致アドレスにのみ `Bearer` トークンを送信して全候補 URL を短タイムアウトで巡回フォールバック・昇格永続化します。平文 `http://` / `ws://` はプライベート IPv4・CGNAT・IPv6 ULA・ループバックおよびシングルラベル／ローカル・VPN ドメインに限定し、DNS 解決先 IP 検証済み `SocketAddr` への固定接続とローカル向け `.no_proxy()` により SSRF・TOCTOU・プロキシ干渉を防止します。また認証失敗 401 応答は有効チャレンジに対するハッシュ証明（`x-nexum-peer-proof`）が一致した場合のみ `Revoked` とみなすことで反射攻撃・無関係サーバーによる誤失効と未認証 `group_id` 漏洩を防ぎ、45 秒受信ウォッチドッグでネットワーク切替時の半開 TCP を速やかに復旧します。
- **ピアスコープ ID**: 別 PC の記録は `peer::<peer_id>::<raw_id>` 形式で表し、Rust と Web UI（`parsePeerScopedId`）で同じ厳格規則（`peer_id` 文字種・二重接頭辞拒否・制御文字拒否）を適用します。
- **透過 RPC ルーター**: ローカル `nexumd` はパラメータ中のピアスコープ ID（`workspace_id` / `session_id` / `attention_id` 等）を検出して接頭辞を外し、厳格アローリストに含まれるメソッドだけを対象 PC へ転送します。対象は閲覧系（`workspace.list`・`session.list`・`session.events`・`worktree.list`・`worktree.diff`・`driver.list`・`attention.list`・`fs.read_file`・`fs.list_dir`・`fs.preview_image`・`workspace.search_files`・`workspace.list_skills`）と操作系（`session.create`・`session.send_turn`・`session.cancel_turn`・`session.stop`・`session.update`・`session.delete`・`session.set_completed`・`session.stage_attachment`・`attention.resolve`・`attention.dismiss`・`worktree.create`・`worktree.remove`）です。複数フィールド間で `peer_id` が食い違う要求は拒否し、同時転送数・受信実行数・メッセージサイズ（4 MiB）・タイムアウトを制限します。`pty.*` とワークフロー系は転送対象外です。
- **Web UI**: `CoreStore` が `peerGroup` / `peerWorkspaces` / `peerSessions` / `peerDriversByPeer` / `peerProvidersByPeer` / `peerAttentions` を保持し、左サイドバーの PC グループ見出し（グループ名。未設定時は「接続済み PC」）、Triage Inbox、セッション作成モーダル（実行先 PC 指定・接続先プロバイダー状態表示）へ反映します。別 PC のセッションは表示中の Dock にそのまま開き（自端末のワークスペースが無い場合はピアのワークスペースで Dock を載せる）、モデルピッカーや既定モデル解決にも接続先 PC の同期済みプロバイダー情報を反映します。右インスペクタではワークツリー・差分を透過 RPC で扱い、ローカル専用のターミナル操作は表示しません。別 PC のファイル閲覧・HTML プレビューは透過 `fs.read_file` で行い、自端末の外部エディタ・エクスプローラー・既定ブラウザー起動は無効化し、ピアスコープ ID は自端末の辞書スコープへ渡しません。

### 5.9 `v1.6` プロバイダー接続（`provider_connections`）& 利用可能モデルカタログ

- **契約**: RPC `provider.connections.list` / `provider.connections.refresh` / `provider.connections.update` / `provider.connections.test`（`list` 以外はループバック限定）、`DaemonEvent` `ProviderConnectionsChanged`、SQLite `0012` の `provider_connections`（有効化・表示名・実行ファイルパス・ホームディレクトリ・使用量参照可否・エンドポイント上書き）。
- **ライブ検出**: 外部 CLI（ACP 4 種・Claude Code CLI）と内蔵ハーネスのプロバイダーを並列・非ブロッキングで検査し、導入有無・バージョン・認証状態（`authenticated` / `unauthenticated` / `not_installed` / `disabled` / `error`）を返します。プローブは読み取り専用・無課金に限定し、平文トークン・API キー・メールアドレス等の個人情報をログ・RPC 応答・キャッシュに含めません。
- **モデルカタログ**: ライブプローブ・ドライバーカタログ・プリセットを由来（`source`）付きで統合し、Web UI のモデルピッカーは有効かつ利用可能（`enabled` + `usable`）な接続のモデルだけを表示し（候補が無い場合は「設定 → プロバイダー」への導線を表示）、セッション作成モーダルは無効化したプロバイダーのドライバーを選択肢から外します。接続先 PC のセッションでは自端末の導入・認証状態を当てはめず、同じドライバーのモデルに絞り込みます。

---

## 6. 認証の二層分離ポリシー（内部設計）

定額プランの公式 CLI 認証と、従量課金の API キー / クラウド IAM 認証を厳格に分離し、**定額プラン認証が失敗しても従量課金 API へ無断でフォールバックしない**ことを全層で保証します。

- **ドライバー層（`AuthLayer`、`crates/nexum-contracts`）**:
  - `PlanCli`: 公式 CLI の定額プラン / ローカルログイン認証。外部エージェント（ACP 4 種・Claude Code CLI）が使用し、子プロセス環境から従量 API キー環境変数を除去（`sanitize_plan_cli_env`）して注入・フォールバックを禁止します。
  - `ApiKeyOrIam`: OS キーリング（`SecretStore`）の API キー、またはクラウド IAM に直結します。内蔵ハーネス（`nexum-harness`）が使用します。
  - `Mock`: テスト専用（外部通信・課金なし）。
- **プロバイダー定義層（`ProviderAuthScheme`、`presets/providers/default.toml`）**: 内蔵ハーネス向けプロバイダーの認証方式は `keyring_api_key` / `cloud_iam` / `none_local_only` の 3 種のみを許可し、定額プラン CLI の資格情報を内蔵ハーネスへ流用できない構成にしています。
- **UI 表示層（`ProviderConnectionKind`）**: 設定 → プロバイダーでは `plan_cli` / `api_key` / `cloud_iam` / `local` の種別ごとに認証状態を表示し、認証層を利用者が取り違えないようにします。
- **秘密情報の隔離**: API キー・ピアトークン等の秘密情報は OS キーリングにのみ保存し、DB・ログ・RPC 応答・設定ファイルへ平文で出力しません。
- **SSRF / ループバック境界**:
  - ローカル推論サーバー（Ollama 等）のエンドポイントは解決先 IP を固定したうえで厳格なループバックのみ許可し、DNS リバインディングやメタデータエンドポイントへの到達を遮断します。
  - PC グループのコーディネーター URL は前述の SSRF ガード（平文 HTTP はプライベート LAN / Tailscale CGNAT / ループバック限定）を通します。
  - PC グループ管理・プロバイダー接続の更新 / 再検査 / 接続テスト・`system.shutdown` などの管理系 RPC は `AuthContext::Loopback`（ローカル接続）からのみ受理します。

---

## 7. 機能詳細リファレンス（`v1.5` までの累積機能）

`v1.5` までに実装した機能の技術的な詳細です。`v1.6` の追加機能は 5.8・5.9 節を参照してください。

1. **外部エージェント統合 & PTY / Worktree 管理**
   - 統一 `AgentDriver` 契約で外部エージェント（`codex-acp`, `gemini --acp`, `opencode acp`, `agy acp`, Claude Code CLI `stream-json`）を接続（[presets/drivers/external-agents.toml](../presets/drivers/external-agents.toml)）。
   - 5 種類の標準セッション権限モード（`approval_required` / `auto_edit` / `auto` / `full_access` / `plan`）を UI・RPC・Claude CLI・ACP ドライバー・内蔵ハーネスで一貫制御。
   - `portable-pty` + `@xterm/xterm` によるセッション紐付けローカル端末、Git worktree による並列作業ブランチ分離、および高コントラスト `+/-` マーカー・アクセントバー・変更バッジを備えた Diff ビューアに対応。
2. **7 軸カスタマイズ内蔵ハーネス（`nexum-harness`）**
   - Rust プロセス内完結の内蔵ハーネス（`genai` SSE + `rmcp` MCP クライアント）。
   - 7 軸: `[prompt]` プロンプト合成 & Prompt Inspector / `[context]` 圧縮 & 退避 / `[tools]` ネイティブツール & MCP 選択 / `[policy]` 承認ルール & 予算サーキットブレーカー / `[hooks]` 6 箇所の `stdio JSON` フック / `[models]` 役割別ルーティング / `[workflow]` ステージ DAG 実行。
3. **リモート SSH/SFTP・クラウド接続 & 排他 Lease エンジン**
   - `russh` / `russh-sftp` による非同期 SSH/SFTP、標準 SSH・Tailscale・`ProxyJump` / `ProxyCommand`、GCP IAP（`gcloud`）、AWS SSM（`aws` + `session-manager-plugin`）、Colab Enterprise プリセットに対応。
   - `host + os_user + scope` 単位の排他 Lease 制御（`lease_epoch` フェンシング、待機キュー、切断猶予、強制回収、監査ログ）。SQLite 単体利用に加え、複数 PC 共有時は PostgreSQL 共有台帳モードへ切替可能。
4. **ワークスペース DB Inspector & 承認ゲート付き内蔵 DB MCP**
   - ワークスペース対象 DB（PostgreSQL / MySQL / SQLite）の閲覧パネルと、`nexum_db_schema` / `nexum_db_query` MCP ツールを提供。
   - `sqlparser` による Fail-Closed 静的分類で更新・DDL・複文クエリを検出し、SHA-256 承認ゲート経由で Attention Inbox へ起票。
5. **Attention Inbox & 3 ビュー即時切替**
   - 承認要求・質問・リース競合・秘密情報入力・ステージ/予算ゲートを **Attention Inbox** で一元管理し、後続ブロック数と経過時間で優先度ソート。
   - **Workspace Dock**（上部タブレス・最大 4 ペインのフラット座標投影型リサイズ分割、分割/閉鎖時アンマウントゼロ）、**Workflow Canvas**（`@xyflow/react` 4 スコープ表示・ノード「開く」・連結コンポーネント一括ドラッグ `Ctrl`+ドラッグ・モデル/稼働時間・リース状態可視化）、**Triage Inbox**（折り畳み可能な一覧ペイン＋未処理件数復帰ボタン・ワンキー回答）を単一正規化ストアから即時切替。
6. **スマホ遠隔 PWA & 自己完結 Web Push**
   - **Tailscale HTTPS（`tailscale serve`）推奨**のレスポンシブ PWA（`/manifest.webmanifest`, `/sw.js`）。
   - 60 秒単回 QR ペアリング、純 Rust WebAuthn Passkey、`__Host-` HttpOnly Cookie セッション、端末即時失効（WS `4401` 切断）。
   - 自己完結 ECDSA P-256 **VAPID Web Push**（RFC 8291/8292、`410 Gone` 自動掃除）および補助 Webhook（Discord / Slack / ntfy）を搭載。
7. **他ツールからのゼロ摩擦ダイレクトセッション引継ぎ**
   - T3 Code / Antigravity / Claude Code / Codex / Gemini CLI / OpenCode / Cursor / GitHub Copilot Chat / Cline / Roo Code / Continue / Aider の 12 ツールの会話を自動検出し、使用中の大容量 SQLite（最大 16 GiB）もゼロコピー読み取り専用 WAL MVCC およびスナップショットでロックや書き込みなしに非破壊読み取り。
   - ツール別最低保証枠とチップ選択時のオンデマンド再探索により、他ツールの大量ログに埋もれず過去会話を探索可能。
   - 会話の作業フォルダからワークスペースを自動割当（未登録なら自動作成）し、1 クリックまたは複数選択の一括引継ぎ後、そのまま続きを送信可能。ワークスペース 0 件からでも開始可能。
   - 会話ログのフォルダ / ファイルや割当先フォルダは、OS ネイティブのダイアログ（ブラウザ・リモート PWA では Web フォルダブラウザ）で参照可能。
8. **自動アップデート確認 & ワンクリック署名付きアップデート**
   - デスクトップアプリ起動 5 秒後・4 時間定期・フォアグラウンド復帰時にバックグラウンドでサイレント更新確認を行い、更新検出時はトップバーの「vX.Y に更新」ボタンおよびモバイルナビから即座に適用可能。
   - デスクトップ UI から 1 クリックで更新確認・ダウンロード・Ed25519（Minisign）署名検証・稼働中 `nexumd` のグレースフル停止・適用・再起動までを完結。
   - 更新確認先と公開鍵はフォーク境界 #1（`branding/brand.toml`）に隔離し、`latest.json` と `.sig` を決定論的に配布。起動時の旧版 `nexumd` 自動入替にも対応。
9. **エージェント別リソースモニター（タスクマネージャー）**
   - セッション・エージェント単位の CPU / メモリ消費と子孫プロセスツリーを可視化。コマンドライン引数内の秘密情報を自動マスクした上で安全に停止可能。
10. **デタッチワーカーによる無停止アップデート**
    - エージェントセッションとローカル端末をワーカー `nexum-worker` で実行し、アップデートに伴う `nexumd` 切替中も作業を中断せず継続。
    - 更新画面に継続実行中のエージェント・ターミナル件数を表示し、再接続後は端末画面を自動で復元。
11. **略語・専門用語アシスト（700 語内蔵辞書・4 スコープ階層・0 トークン解決）**
    - エージェント出力中の略語を 700 語の内蔵辞書（日英）・4 スコープ（`global` / `project` / `workspace` / `session`）のカスタム辞書・会話内の定義表現から 0 トークンで解決し、画面端でも見切れない自動配置ポップオーバーで解説を表示（ドラッグ選択範囲からの辞書登録・スコープ間インポート対応）。
    - 辞書に無い意味は明示クリック時だけ専用エージェントへ最小抜粋を送って調査し、結果をキャッシュ（選択した認証層のみを使用し、従量課金 API への自動フォールバックなし）。
12. **T3 風左サイドバー・論理プロジェクト・Scratch セッション・右インスペクタ & インアプリファイルビューア / 統合ブラウザー**
    - 40px 単一行カスタム統合タイトルバー、最上部セッション検索・ワークスペース横断の論理プロジェクト管理・隔離されたスクラッチワークスペースへ保存する「ワークスペースなし」セッション作成・アクティブ / 完了タブを備えた左サイドバーを搭載。
    - 右インスペクタペインを「共通（開いているビュー）」と「このセッション（Worktree・セッション単位のターミナル・サブエージェント / タスク）」へ明確に分離し、サイドバー・右ペイン・チャットカード・Inbox 一覧に滑らかな開閉アニメーションを適用。
    - インアプリファイルビューア（パンくず・外部エディタ分割ドロップダウン `Ctrl+O`・行番号 / プレビュー・Prism 遅延シンタックスハイライト・右ファイルツリー）、統合ブラウザー（デスクトップ版はネイティブ子 WebView で表示）、URL / ファイル右クリックメニュー、およびデスクトップネイティブ `DragDrop` 添付連携に対応。
    - ファイルビューアと統合ブラウザーは「開いているビュー」として複数保持でき、最小化・右ペインからの 1 クリック復帰・ビュー内左サイドバーでの横断切替に対応。左サイドバーの選択中 / 分割表示中セッションは Dock のペイン配置と同期。
13. **GitHub 風リッチプレビュー・プロンプト入力刷新 & 統合設定モーダル**
    - 画面上のエラーは共通サニタイザで翻訳済み文言のみに統一し、内部コード・パス・診断文言を表示しない。
    - GFM Markdown / 遅延ロード Mermaid 図 / CSV テーブル / サンドボックス化 HTML+CSS プレビューに加え、作業経過の既定折りたたみ表示・コンテキスト使用率 `%`＋SVG ミニゲージ・全 5 箇所のモデル＋推論レベル表示を搭載。
    - プロンプト Markdown ライブ自動整形 ⇔ Raw 切替入力・添付ステージング・`@` ファイル検索・`$` スキル補完・`/` コマンド補完に加え、独立モーダル群（消費率 `%` ドーナツゲージで公式 CLI ローカルテレメトリ優先＋編集可能 5 時間 / 週間参考上限フォールバックを備えた「使用量・上限」、GitHub、グループ見出しと選択中タブを整理した縦ナビ「ハーネス設定」、縦タブ「リモートツール」）と左縦タブ 10 カテゴリ統合設定モーダル（`v1.6` で「プロバイダー」「PC グループ」を加え全 12 カテゴリ。送信キー `composer.submit` や Canvas 連結ドラッグ `canvas.dragConnected` を含む全 24 操作キーボード録音キーバインド・背景画像 / Canvas ドット / プロンプト＆出力カード不透明度 `0%`〜`100%`・Web Audio 通知音・終了選択・アプリ情報等）を提供。

---

## 8. マイルストーン達成状況（M0〜M6 + Post-v1.0）

| MS (SimVer) | 状態 | スコープ・主な成果 |
| :--- | :---: | :--- |
| **M0 (`0.1`)** | 完了 | リポジトリ骨格、最小 `nexumd` + Tauri v2 + React、起動性能・RSS 実測（[docs/benchmarks/m0-startup.md](benchmarks/m0-startup.md)） |
| **M1 (`0.2`)** | 完了 | SQLite `0001` (WAL + FTS5 + `seq_id`)、`AcpDriver` / `ClaudeCliDriver` / `MockDriver`、PTY & worktree、Dock UI & i18n |
| **M2 (`0.3`)** | 完了 | SQLite `0002`、Attention Inbox、Workflow Canvas、Triage Inbox、3 ビュー即時切替、フォーク境界 #4 |
| **M3 (`0.4`)** | 完了 | SQLite `0003`、`nexum-harness`（7 軸・`genai` SSE・`rmcp`・6 フック・DAG）、GUI エディタ & Prompt Inspector |
| **M4 (`0.5`)** | 完了 | SQLite `0004` + PG `0001`、`nexum-lease`、`nexum-remote`、`nexum-db-inspector`（`sqlparser` Fail-Closed MCP） |
| **M5 (`0.6`)** | 完了 | SQLite `0005`、スマホ遠隔 PWA、QR + Passkey + `__Host-` Cookie、VAPID Web Push、`nexum-importer` |
| **M6 (`1.0`)** | 完了 | 3OS CI/リリース基盤、`THIRD_PARTY_NOTICES.html` 生成/同梱/閲覧、フォーク境界スモークテスト、日英ドキュメント 6 点完備 |
| **`1.1`〜`1.6`** | 実装済み | デタッチワーカー・略語アシスト・セッション引継ぎ・自動アップデート・UI 刷新・PC グループ接続・プロバイダー接続設定（各版の詳細は [CHANGELOG.md](../CHANGELOG.md)） |
| **Post-v1.0 (`1.1+`)** | 予定 | `crates/nexum-display` 追加（仮想画面確認パネル + `resource:display:*` リース連動）を非破壊で追加予定 |
