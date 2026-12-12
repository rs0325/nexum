# Nexum アーキテクチャ設計

本書は公開リポジトリ `rs0325/nexum` のアーキテクチャ設計正本です。

---

## 1. 設計方針

### 1.1 ベース方針：クリーン新規作成（純 MIT + 既存 OSS 徹底再利用）

既存アプリのフォークではなく、**純 MIT ライセンスのクリーン新規リポジトリ**として構築します。標準プロトコル（ACP / MCP）と実績ある OSS クレート・UI 部品を再利用し、軽量・高速起動とフォーク拡張性を両立させます。

- **Rust 常駐デーモン（`nexumd`）+ Tauri v2 薄型シェル**: 軽量・高速起動・バックグラウンド常駐・ヘッドレス Linux 稼働を同時に満たします。
- **純 MIT の維持**: `LICENSE` は MIT 単一とし、Apache-2.0 / MPL-2.0 / GPL 系プロジェクトからのソースコード転載・ベンダリングは行いません。
- **フォーク拡張性の初期設計**: 変更頻度の高い拡張点を 4 つの末端境界に隔離し、上流追従時のコンフリクトを最小化します。

### 1.2 領域別「再利用 / 薄いアダプター / 自作（最適化・差別化）」マップ

「無駄な再開発はしない（最適化・差別化に不可欠な中核のみ自作）」に基づき、責務を 3 層に分離します。

| 領域 | 区分 | 採用技術・OSS（ライセンス） | 方針・境界 |
| :--- | :---: | :--- | :--- |
| **デスクトップシェル / トレイ** | 再利用 | **Tauri v2** (`MIT OR Apache-2.0`) | OS 標準 WebView（WebView2 / WebKit / WebKitGTK）、システムトレイ、単一インスタンス制御を利用。起動速度は M0 最小試作で実測検証する。 |
| **常駐サーバー / 非同期基盤** | 再利用 | **`tokio` + `axum` + `tower`** (`MIT`) | ローカル接続および Tailscale 経由 PWA 配信・WebSocket / JSON-RPC を単一実装で提供。 |
| **外部エージェント会話プロトコル** | 再利用 + 薄アダプター | **`agent-client-protocol`** 公式 Rust SDK (`Apache-2.0`) | `codex-acp`、`gemini --acp`、`opencode acp`、`agy` 等は単一の `AcpDriver`（v1 安定版基準 + capability negotiation）で接続。公式 ACP サーバー未確認の Claude Code 等のみ薄い `ClaudeCliDriver`（stream-json / SDK ブリッジ）を用意。 |
| **ツール接続（MCP）** | 再利用 | **`rmcp`** 公式 Rust SDK (`Apache-2.0`) | MCP クライアント（内蔵ハーネス用）および Nexum 内蔵 MCP サーバー（承認ゲート付き DB / リモート操作公開用）に利用。 |
| **内蔵カスタムハーネス** | **自作（中核差別化）** + 通信層再利用 | LLM 通信正規化候補: **`genai`**（M3 着手前にライセンス・保守・対応プロバイダを一次確認）+ **`rmcp`** / 実行制御: **`nexum-harness`**（自作） | 多プロバイダの SSE・Tool Call 正規化は既存クレートを再利用し、プロンプト合成・コンテキスト圧縮・承認一時停止・6 フック実行・ステージワークフロー制御のみを Rust で軽量自作する。 |
| **ローカル端末（PTY）** | 再利用 | **`portable-pty`** (`MIT`) + **`@xterm/xterm`** (`MIT`) | OS 別 PTY（ConPTY / unix pty）や端末エミュレーションは再開発しない。 |
| **SSH / SFTP 通信** | 再利用 | **`russh` + `russh-sftp`** (`Apache-2.0`) | 非同期 SSH チャネル多重化と SFTP 転送に利用。OpenSSH `ProxyCommand` は OS 標準 `ssh` 標準入出力ストリームを `russh::client::connect_stream` へ接続して補完。 |
| **クラウド接続（GCP / AWS / Colab）** | 薄アダプター | 公式 CLI: **`gcloud`** (IAP) / **`aws` + `session-manager-plugin`** (SSM) | IAP や SSM のプロトコル・IAM 認証は再実装しない。公式 CLI が確立する標準入出力トンネル上に `russh` を通す薄いコネクタのみ実装。 |
| **OS ユーザー排他貸出（Lease）** | **自作（中核差別化）** | **`nexum-lease`**（自作）+ `sqlx` | `host + os_user [+ scope]` の排他ロック、フェンシングトークン、待機キュー、TTL / 切断自動解放、強制回収、監査ログを専用設計する。 |
| **DB 永続化 & 対象 DB 管理** | 再利用 + 薄アダプター | **`sqlx`** (`MIT OR Apache-2.0`), **`sqlparser`** (`Apache-2.0`) | Nexum 状態 DB（SQLite 既定 / PostgreSQL 共有）は `sqlx`。対象 DB 閲覧・承認付き MCP は `sqlparser` で読取/更新 SQL を判定し、本格 DB IDE の再開発はしない。 |
| **画面分割 / 視覚 Canvas / 多言語** | 再利用 | **`dockview-react`** (`MIT` core), **`@xyflow/react`** (`MIT` core), **`i18next`** (`MIT`) | 有償版パッケージは使用禁止。3 ビューを同一状態ストアから投影する統合層のみ自作。 |
| **スマホ遠隔 / 認証 / Web Push** | 再利用 + 薄アダプター | **Tailscale** + Passkey/WebAuthn 系クレート + VAPID Web Push 系クレート（M5 着手前に `MIT OR Apache-2.0` 適合・`cargo-deny` 通過品を確認） | 到達と TLS 証明書は `tailscale serve` / HTTPS トンネルに委譲。ペアリング・Passkey 検証・VAPID 直接送信を薄く統合。 |

### 1.3 ライセンス方針（純 MIT 維持とサードパーティ通知）

1. **ソースリポジトリの純 MIT 維持**: `LICENSE` は MIT 単一とし、Apache-2.0 / MPL-2.0 / GPL 系プロジェクトからのソースコード転載・ベンダリングを禁止する。
2. **依存パッケージ検査の CI 自動化**: `deny.toml`（`cargo-deny`）およびフロントエンドライセンス検査で、許可リスト以外のライセンス（`GPL-*`, `LGPL-*`, `AGPL-*`, `SSPL-*`, `MPL-2.0`、商用パッケージ等）を自動拒否する。なお、`MPL-2.0` は原則拒否としつつ、Tauri v2 の必須推移依存 5 クレート（`option-ext`, `cssparser`, `cssparser-macros`, `dtoa-short`, `selectors`、いずれも未改変の crates.io 依存）に限定したクレート単位例外（`[[licenses.exceptions]]`）のみを許可し、本リポジトリ自身の純 MIT を維持したうえで配布時に `THIRD_PARTY_NOTICES.html` へ明記する。
3. **配布バイナリでの通知同梱**: リリースビルド時に `cargo-about` / `pnpm licenses` から **`THIRD_PARTY_NOTICES.html`**（各ライセンス全文・`NOTICE` を統合）を自動生成し、配布物同梱かつアプリ内画面から閲覧可能にする。

---

## 2. プロセス分離構成と起動・メモリ最適化

エージェント実行・SSH・Lease・DB を GUI プロセスに持たせず、**常駐デーモン `nexumd` と表示クライアント（Tauri v2 / スマホ PWA / CLI）を完全分離**します。

```mermaid
flowchart LR
  subgraph Clients["単一フロントエンド資産 (apps/web: Vite + React)"]
    Desktop["Tauri v2 Shell (nexum-desktop)\nOS WebView + System Tray"]
    Mobile["スマホ / 別 PC (Installable PWA)\nTailscale HTTPS / Reverse Tunnel"]
    CLI["nexum CLI\n(ステータス / ペアリング / ヘッドレス制御)"]
  end

  subgraph Daemon["nexumd (Rust 単一バイナリ常駐デーモン)"]
    RPC["RPC & Event Bus\n(axum JSON-RPC + WS seq_id 配信 / Binary Stream)"]
    Auth["Auth & Pairing\n(Loopback Token / Passkey / VAPID Push)"]
    SessionMgr["Session & Workflow Orchestrator"]
    Inbox["Attention Inbox\n(承認・質問・競合ストック)"]
    Lease["Lease Engine\n(host + os_user + scope 排他制御)"]
    Drivers["AgentDriver 統合層"]
    DB["Storage\n(sqlx: SQLite WAL 既定 / PostgreSQL 共有)"]
  end

  Desktop <-->|"127.0.0.1 WS/IPC (Warm 即時接続)"| RPC
  Mobile <-->|"Tailscale TLS + Passkey Session"| RPC
  CLI <-->|"Local Socket / Named Pipe"| RPC

  RPC --> Auth --> SessionMgr
  SessionMgr <--> Inbox
  SessionMgr <--> Lease
  SessionMgr <--> Drivers
  SessionMgr <--> DB
  Lease <--> DB

  Drivers --> Harness["内蔵 nexum-harness\n(LLM 通信層 + rmcp + stdio hooks)"]
  Drivers --> ACP["AcpDriver\n(codex-acp / gemini / opencode / agy)"]
  Drivers --> Claude["ClaudeCliDriver\n(stream-json + permission bridge)"]
  Lease --> Remote["russh / russh-sftp\nDirect / ProxyCommand / GCP IAP / AWS SSM"]
```

### 高速起動・省メモリの設計原則

1. **2 段階トレイ常駐（Warm 即時復帰とアイドル時 WebView 解放の両立）**: ウィンドウ閉鎖直後は Stage 1 として即座に非表示化（`hide`）し、短時間内の再表示を `< 200ms` で復帰できるようにする。アイドルタイムアウト（既定 `300` 秒、`--idle-release-secs 0` で即時解放）到達時、またはトレイメニューの「WebView メモリを今すぐ解放」選択時に Stage 2 として WebView を完全破棄して OS へメモリを返却し、`nexumd`（アイドル時 RSS 目標 `< 30MB`）とトレイのみ常駐を維持する。
2. **トレイからの即時復帰（Warm Start `< 200ms` 目標）**: `nexumd` が稼働済みかつ Stage 1 非表示時は WebView を再生成せず即座に再表示して最新トークン再同期・`seq_id` 差分購読で復帰する。Stage 2 解放後の再表示時も軽量初期シェル（`< 150KB` gzip 目標）から動的に再生成する。
3. **遅延ロード徹底**: `@xyflow/react`、`@xterm/xterm`、差分ビューア、SFTP / DB パネルは初期バンドルから分離し、利用時に動的読込する。
4. **コールドスタート並列化**: `nexum-desktop` が `nexumd` を非表示（Windows は `CREATE_NO_WINDOW`、Unix 系は独立セッション）で非同期並列起動しつつ、並行して WebView を初期化し非同期ブートストラップ解決で接続を確立する。Linux サーバーでは GUI なしの `nexumd` 単体バイナリで稼働可能。

---

## 3. ディレクトリ構成とフォーク境界 4 箇所

過剰な動的プラグイン VM（Wasm 等）は作らず、**変更頻度の高い拡張点を 4 つの末端境界に隔離**して `git rebase` 競合を最小化します。

```text
nexum/
├── VERSION                      # SimVer 正本 (例: "0.1", "1.0")
├── LICENSE                      # MIT (リポジトリ自身のソースコード)
├── deny.toml                    # cargo-deny ライセンス・脆弱性検査定義
├── branding/                    # [フォーク境界1] アプリ名・識別子・アイコン・CSS テーマ変数・既定 URL
│   ├── brand.toml
│   └── theme.css
├── presets/                     # [フォーク境界2] コード変更不要の宣言的プリセット群
│   ├── harnesses/               #   標準ハーネス定義 (*.toml + prompts/*.md)
│   ├── providers/               #   LLM プロバイダ・エンドポイント定義 (*.toml)
│   └── clouds/                  #   クラウド接続テンプレート (gcp-iap.toml, aws-ssm.toml 等)
├── crates/
│   ├── nexum-contracts/         # 共有 RPC 型・AgentEvent・Lease 型 (TS 型自動生成正本)
│   ├── nexum-core/              # セッション管理・Attention Inbox・設定ローダ・エラーコード
│   ├── nexum-storage/           # sqlx 永続化 (SQLite / PostgreSQL)・マイグレーション
│   ├── nexum-harness/           # 内蔵カスタム可能ハーネス
│   ├── nexum-drivers/           # 外部エージェント接続 (AcpDriver / ClaudeCliDriver / GenericPty)
│   ├── nexum-lease/             # 排他貸出ステートマシン・フェンシング・待機キュー・監査ログ
│   ├── nexum-remote/            # russh + russh-sftp + ProxyCommand/IAP/SSM ストリーム接続
│   ├── nexum-db-inspector/      # 対象ワークスペース DB 接続・スキーマ閲覧・sqlparser 承認 MCP
│   ├── nexum-importer/          # 他アプリセッションインポータ (Codex / Gemini / OpenCode 等)
│   ├── nexum-extensions/        # [フォーク境界3] フォーク専用の追加 Driver/Cloud/Importer 登録点 (registry.rs 1 箇所)
│   ├── nexumd/                  # 常駐デーモン + HTTP/WS/PWA 配信 + VAPID Web Push + CLI
│   └── nexum-desktop/           # Tauri v2 デスクトップシェル・システムトレイ・自動起動
├── packages/
│   └── rpc-types/               # nexum-contracts からの自動生成 TS 型（手編集禁止）
└── apps/
    └── web/                     # 単一 React フロントエンド (Desktop WebView / Mobile PWA 共通)
        └── src/
            ├── core-store/      # WebSocket seq_id 同期・正規化状態ストア
            ├── views/           # DockView / WorkflowCanvasView / TriageInboxView
            ├── locales/         # ja/, en/ 等の名前空間別翻訳 JSON
            └── extensions/      # [フォーク境界4] 追加 UI パネル・カスタム Canvas ノード登録点
```

---

## 4. 4 つの共有契約

並列開発前に以下の 4 契約を凍結し、破壊的変更を防止します。

1. **RPC & イベント型単一正本**: `crates/nexum-contracts` → `packages/rpc-types`（Rust 型から TS 型を自動生成し、CI で差分ゼロを強制）
2. **`AgentDriver` トレイト契約**: 外部ドライバー・内蔵ハーネス・UI の独立並列実装を可能にする統合契約
3. **`ExecutionTarget` & `LeaseToken` 契約**: ローカル／SSH リース先実行の最小抽象（`lease_id`, `lease_epoch` 必須）
4. **DB マイグレーション採番契約**: マイルストーン冒頭でスキーマ変更を先行確定

---

## 5. 中核機能設計

### 5.1 内蔵カスタム可能ハーネス（`nexum-harness`）

#### 統一契約（`AgentDriver`）

外部エージェント（`AcpDriver` / `ClaudeCliDriver`）と `nexum-harness` を同一の `AgentDriver` トレイトと正規化イベントストリーム（`TurnStarted`, `TextDelta`, `ThoughtDelta`, `ToolCallRequested`, `ToolCallOutputDelta`, `ToolCallCompleted`, `AttentionRequired`, `LeaseRequired`, `ContextCompacted`, `SubagentLinked`, `UsageReported`, `TurnFinished`, `SessionError`）で統合します。これにより Attention Inbox・Lease Engine・Workflow Canvas・履歴検索が全ドライバー共通で動作します。

#### 実行ランタイム

Node / Bun サイドカーは常駐メモリとプロセス間 IPC の増加により軽量起動要件と衝突するため不採用とし、**Rust プロセス内完結 + 言語非依存 `stdio JSON` フック**を採用します。LLM 通信正規化は既存 Rust クレート（`genai` 等を M3 前に一次確認して選定）+ `rmcp` を再利用し、ハーネス固有の制御ループのみを Rust で実装します。

#### カスタマイズ可能な 7 軸

正本は Git 管理しやすい宣言的 TOML（`.nexum/harnesses/<name>.toml` + Markdown プロンプト）とし、GUI ハーネスエディタと双方向同期させます。

1. **プロンプト合成パイプライン (`[prompt]`)**: ベースプロンプト → グローバル規約（`AGENTS.md` 自動読込 ON/OFF）→ ワークスペース規約 → 実行環境ファクト（作業ディレクトリ、OS、取得済み SSH リース先/OS ユーザー）→ 役割上書き。実行前に結合全文と推定トークンを確認できる **Prompt Inspector** を提供。
2. **コンテキスト管理・圧縮 (`[context]`)**: 長大ツール出力の自動切り詰め＋ワークスペース外スクラッチファイル退避、閾値到達時の自動/手動コンパクション（`sliding_window` または指定軽量モデル＋編集可能要約プロンプトによる `structured_summary`）、`pinned_files` 保護。
3. **ネイティブツール & MCP 選択ロード (`[tools]`)**: `ExecutionTarget` 契約でローカル／SSH リース先を透過切替する組み込みツール（`fs_read`, `fs_edit`, `fs_list`, `code_search`, `shell_exec`, `ask_user`, `db_query`, `subagent_spawn`）＋ `rmcp` による役割別 MCP ツール許可/拒否リスト。
4. **承認ポリシー & 予算サーキットブレーカー (`[policy]`)**: `(tool, target_kind, command_regex / path_glob)` ごとの `allow | ask | deny` 判定、`max_turns` / `max_input_tokens` / `max_cost_usd` 到達時の自動一時停止（`AttentionRequired(BudgetGate)`）。
5. **ライフサイクルフック (`[hooks]` — 6 箇所に厳選)**: `on_session_start`, `pre_model_call`, `pre_tool_use`, `post_tool_use`, `pre_compact`, `on_stop_check`（完了時の検証スクリプト実行→失敗時差し戻し）。任意言語の実行ファイルを `CREATE_NO_WINDOW`・タイムアウト付きで呼び出し `stdio JSON` で連携。
6. **モデルルーティング & 認証境界（二層分離） (`[models]`)**: `primary` / `compactor` / `roles.<role_name>` ごとのプロバイダ・モデル・effort 指定。内蔵ハーネスは **OS キーリングの API キー / クラウド IAM 直結**、定額プラン認証は **公式 CLI 経由** の二層に分離し、プラン認証失敗時の従量 API 課金への無断フォールバックを構造的に禁止。
7. **軽量ステージ型ワークフロー (`[workflow]`)**: ステージ DAG 定義（例: `design` → `human_gate` → `parallel_implement [worktree]` → `review`）。各ステージに異種ドライバー（例: `AcpDriver` と `NexumHarness` の混在）や必要 SSH リースを指定でき、Visual Workflow Canvas に描画。

### 5.2 SSH/SFTP + 実行 OS ユーザー単位の排他貸出システム（Lease Engine）

- **リソース単位 (`LeaseKey`)**: `(target_id, os_user, scope)`
  - 既定は `scope = "*"`（対象ホスト上の該当 OS ユーザー全体の排他ロック）。
  - ホスト設定で明示許可した場合のみ `workdir:...` や `resource:gpu:0` 等のサブスコープ並列を許可（`scope = "*"` とは相互排他）。
- **状態遷移とフェンシングトークン (`lease_epoch: u64`)**:
  - `Queued` → `Active` ⇄ `GracePeriod`（通信一時切断時の猶予）→ `Expired` / `Released` / `Revoked`（強制回収）。
  - 全 SSH 実行・SFTP 書込は `(lease_id, lease_epoch)` を必須とし、`Expired` / `Revoked` 発生時にエポックを進めると同時に旧 `russh` チャネルを即時切断してゾンビ実行を遮断。
- **待機キュー・監査ログ**: 競合時はポリシーに応じ自動待機（Canvas 上で紫表示）または Attention Inbox に判断カード起票。全リモート操作を `remote_audit_logs` へ秘密情報マスク付きで記録。
- **クラウド接続の統一パイプライン**: `russh::client::connect_stream` に任意の `AsyncRead + AsyncWrite` ストリームを接続し、以下のトランスポートすべてで同一の SSH/SFTP・排他リースを適用：
  - 標準 SSH / Tailscale / `ProxyJump`
  - OpenSSH `ProxyCommand`（ローカル `ssh -W` stdio パイプ）
  - **GCP (GCE IAP)**: `gcloud compute start-iap-tunnel <instance> 22 --listen-on-stdin`
  - **AWS (EC2 SSM)**: `aws ssm start-session --document-name AWS-StartSSHSession`（`sshd` なし環境向け SSM シェルモード併設）
  - **Google Colab / Jupyter**: Colab Enterprise（GCP）および自前 VM / ローカル Jupyter を正式接続対象とし、無料管理版 Colab は公式利用規約上の制約を踏まえ無人 SSH ホスト化は非対応（ローカルランタイム接続案内のみ）。

### 5.3 DB 対応（2 層の責務分離）

1. **Nexum 永続化・共有 DB (`crates/nexum-storage`)**:
   - 既定は設定ゼロの組込 **SQLite (WAL + FTS5)**。
   - 複数 PC・チームで同一リモートサーバー群の排他リース台帳を共有したい場合は **PostgreSQL** へ切替可能（`SELECT ... FOR UPDATE` + `LISTEN/NOTIFY`）。
2. **ワークスペース対象 DB 管理 (`crates/nexum-db-inspector`)**:
   - アクティブ SSH リース上のポートフォワードと連動して対象 DB（PostgreSQL / MySQL / SQLite）へ接続。
   - 軽量 **DB Inspector パネル** とエージェント向け内蔵 MCP ツール（`nexum_db_schema`, `nexum_db_query`）を提供。**`sqlparser`** で構文解析し、読取以外の更新 / DDL / 複文クエリは自動的に Attention Inbox の承認ゲートへ送る。

### 5.4 質問・要求・承認ストック（Attention Inbox）と 3 ビュー切替

`nexumd` から WebSocket（`seq_id` 連番保証）で同期される単一正規化ストアを 3 ビューで投影します（切替時も端末バッファや入力を破棄しません）。

- **Attention Inbox**: `ToolApproval`, `ClarificationQuestion`, `LeaseConflict`, `SecretInput`（平文保存禁止）, `StageOrBudgetGate` を一元管理し、後続ブロック数（`blocked_downstream_count`）と経過時間で優先度ソート。
- **3 ビュー即時切替**:
  1. **Workspace Dock モード (`dockview-react`)**: 会話・差分・PTY 端末・SFTP・DB Inspector の自由分割 & タブ管理。
  2. **Visual Workflow Canvas モード (`@xyflow/react`)**: 親/子エージェント・ステージ DAG と保持/待機中の SSH リースをノード & エッジで可視化（実行中 = 青、回答待ち = 琥珀色パルス＋ノード内即答ボタン、リース待機 = 紫、完了 = 緑、異常 = 赤）。
  3. **Triage Inbox モード**: 大量並列時やスマホ操作に特化した 2 ペイン／ワンキー回答画面（`y` / `a` / `n` / `1-9`）。

### 5.5 スマホ・PC 遠隔操作（App Store 不要）

- **Responsive PWA + Tailscale (`tailscale serve` HTTPS)**: 外部公開ポート不要で Secure Context（HTTPS）を満たし、iOS Safari / Android Chrome のホーム画面追加 PWA として動作（Cloudflare Tunnel / 任意 HTTPS リバースプロキシも利用可）。
- **認証**: ローカルは所有者限定ファイルの Loopback トークン自動認証。リモートは 60 秒ワンタイム QR コードでペアリング後、**WebAuthn Passkey** + HttpOnly セッション + 端末即時失効で保護。
- **通知**: `nexumd` が自己完結で生成した ECDSA P-256 **VAPID 鍵** によりブラウザ Push エンドポイントへ直接暗号化 Web Push 送信（Apple Developer アカウント・中継サーバー不要）。iOS ホーム画面追加ガイド、サイレント Push 回避、`410 Gone` 自動削除、補助 Webhook（Discord / Slack / ntfy）を備える。

### 5.6 セッション移植・多言語（i18n）・SimVer・Post-v1.0 仮想画面確認

- **セッション移植 (`crates/nexum-importer`)**: 「閲覧・全文検索・別エージェントへのフォーク継続用インポート（正規化会話）」と「元 CLI のネイティブ再開リンク（公式 resume 対応時のみ）」を 2 層分離し、他アプリの非公開内部 DB 書き換えは行わない（対象: Codex, Gemini CLI, OpenCode, Claude Code, T3 Code）。
- **多言語（i18n）**: `ja`（第一基準）と `en` を初期同梱し、機能別名前空間 JSON で `zh-CN` / `ko` 等を容易に追加可能。バックエンドは構造化エラーコードを返す。
- **SimVer (`MAJOR.MINOR`)**: 正本ファイル `VERSION`・Git タグ・UI は `MAJOR.MINOR`（例: `0.1`, `1.0`, `1.1`）。3 桁必須の `Cargo.toml` / `package.json` / `tauri.conf.json` は末尾 `.0` 固定の `MAJOR.MINOR.0` と 1 対 1 対応させ、CI で不一致を自動検出する。
- **汎用仮想画面確認システム（Post-v1.0）**: v1.0 時点では VNC / WebRTC クレートや未使用の空抽象を一切入れない。既存機構（Dock パネル URI、WS バイナリストリーム路、Lease サブスコープ）の延長上で `1.1+` にて `crates/nexum-display` として非破壊追加できる境界のみ維持する。

---

## 6. マイルストーン計画（M0〜M6 + Post-v1.0）

| MS (SimVer) | 目標スコープ | 主な完成条件・検証方法 |
| :--- | :--- | :--- |
| **M0 (`0.1`)**<br>骨格 & 起動実測 | リポジトリ初期化（MIT, `develop`/`main`, `deny.toml`, `branding/`）、`nexumd` 最小デーモン + Tauri v2 + React 最小画面、SimVer 同期 CI、起動速度・メモリ実測ベンチ | `cargo check/test`, `pnpm build`, `cargo deny` 通過。<br>**実測ゲート**: コールド起動 `< 800ms`（目標 500ms）、トレイ Warm 再表示 `< 200ms`、`nexumd` アイドル RSS `< 30MB` を実機計測 |
| **M1 (`0.2`)**<br>コア & 外部エージェント | SQLite WAL + WS `seq_id` 同期、`AcpDriver`（`codex-acp`/`gemini`/`opencode`/`agy`）+ `ClaudeCliDriver`、PTY & Git worktree、`dockview-react` 分割 UI + `i18next` (`ja`/`en`) | 複数エージェントの画面分割並列稼働、ウィンドウ閉鎖後のバックグラウンド継続 & 欠損ゼロ復帰を検証 |
| **M2 (`0.3`)**<br>Attention Inbox & 3 ビュー | `AttentionInbox` 永続化・優先度ソート、Visual Workflow Canvas (`@xyflow/react`)、Triage Inbox、3 ビュー即時切替 | 並列エージェントからの承認・選択質問ストックと 3 ビュー横断回答・状態永続化を検証 |
| **M3 (`0.4`)**<br>内蔵カスタムハーネス | LLM 通信層 + OS キーリング、7 軸カスタマイズ（プロンプト合成・圧縮・ツール & `rmcp`・承認 & 予算・6 フック・モデルルーティング・ステージ DAG）、GUI エディタ & Prompt Inspector | モック LLM SSE サーバーによる決定論的 CI テスト（圧縮・承認停止・`on_stop_check` 差し戻し・フック連携）、異種ドライバー混在ステージ実行の Canvas 描画 |
| **M4 (`0.5`)**<br>SSH/SFTP・クラウド・Lease & DB | `nexum-lease`（`host + os_user + scope`・フェンシング・待機キュー・切断解放・強制回収・監査ログ）、`russh`/`russh-sftp` + ProxyCommand / GCP IAP / AWS SSM、PostgreSQL 共有モード + 対象 DB Inspector & 承認付き DB MCP | 競合・キュー昇格・強制回収時の旧エポック遮断・切断自動解放の並行テスト通過、更新 SQL の Inbox ブロック検証 |
| **M5 (`0.6`)**<br>スマホ遠隔 PWA & 移植 | モバイル最適化 PWA + Tailscale HTTPS 案内、QR ペアリング + Passkey + 端末失効、自己完結 VAPID Web Push、`nexum-importer`（Codex / Gemini / OpenCode / Claude / T3 Code） | モバイル幅 E2E、Passkey 認証 / 未認証遮断、VAPID 暗号化 & `410 Gone` 自動掃除テスト、実 JSONL インポート・検索・フォーク継続検証 |
| **M6 (`1.0`)**<br>3OS 横断検証 & 正式公開 | Win / macOS / Linux 配布ビルド・CI、`THIRD_PARTY_NOTICES.html` 同梱、フォーク拡張スモークテスト（コア差分ゼロ確認）、起動性能回帰計測、日英ドキュメント | 全 OS ビルド / ライセンス監査 / 性能基準通過。**ユーザー承認後**に `v1.0` を `main` へリリース |
| **Post-v1.0 (`1.1+`)**<br>仮想画面確認システム | `crates/nexum-display` 追加（仮想ディスプレイ / ブラウザ / VNC 確認パネル + `resource:display:*` リース連動） | v1.0 のコア契約へ破壊的変更を入れず `1.x` として追加 |
