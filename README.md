# Nexum

[English](README.en.md) | **日本語**

`v1.5` | **MIT License** | Windows / macOS / Linux

軽量・高速起動を重視したマルチ AI エージェント統合管理アプリケーションです。
常駐デーモン **`nexumd`**（Rust 単一バイナリ）、**Tauri v2** 薄型デスクトップシェル、およびデスクトップ / モバイル PWA 共通の **単一 React UI** で構成されます。

## アーキテクチャ概要

エージェント実行・SSH/SFTP・排他 Lease・永続化 DB を GUI プロセスから分離し、表示クライアント（Tauri v2 デスクトップシェル / スマホ PWA）は単一の常駐デーモン `nexumd` へ接続します。

```mermaid
flowchart LR
  subgraph Clients["クライアント層 (apps/web: Vite + React)"]
    Desktop["Tauri v2 Shell (nexum-desktop)\nOS WebView + システムトレイ"]
    Mobile["モバイル / 遠隔 PC (PWA)\nTailscale HTTPS 推奨"]
  end

  subgraph Daemon["nexumd (Rust 常駐デーモン)"]
    RPC["HTTP / JSON-RPC / WebSocket\n(seq_id 同期 / Binary PTY)"]
    Auth["二層認証 & Web Push\n(Loopback / QR + Passkey / VAPID)"]
    Core["Orchestrator / Attention Inbox\n(nexum-core)"]
    Lease["Lease Engine\n(nexum-lease)"]
    Drivers["AgentDriver 統合層\n(nexum-drivers / nexum-harness)"]
    Storage["永続化 DB\n(nexum-storage: SQLite / PostgreSQL)"]
  end

  Desktop <-->|"127.0.0.1 Token + WS"| RPC
  Mobile <-->|"HTTPS + __Host- Cookie + WS"| RPC
  RPC --> Auth --> Core
  Core <--> Lease
  Core <--> Drivers
  Core <--> Storage
  Lease <--> Storage
  Drivers --> Remote["SSH / SFTP / クラウドトンネル\n(nexum-remote / nexum-db-inspector)"]
```

### ワークスペース構成（12 クレート + 共有型 + 単一 Web UI）

| パス | 役割 |
| :--- | :--- |
| `crates/nexum-contracts` | 共有 RPC / イベント / Lease / Harness / PWA 契約型（TS 型自動生成の単一正本） |
| `crates/nexum-core` | セッション管理、Attention Inbox、設定・ブランドローダ、`AgentDriver` / `SessionImporter` トレイト |
| `crates/nexum-storage` | `sqlx` 永続化層（SQLite WAL + FTS5 既定 / PostgreSQL 共有台帳モード）、マイグレーション `0001`〜`0010`・PG `0001` |
| `crates/nexum-drivers` | 外部エージェント接続（ACP 4 種 + Claude Code CLI + Mock）、`portable-pty` 端末管理、Git worktree 管理 |
| `crates/nexum-harness` | 7 軸カスタマイズ対応の内蔵ハーネス（`genai` SSE、`rmcp` MCP、6 フック、ステージ DAG 実行） |
| `crates/nexum-lease` | `host + os_user + scope` 排他 Lease エンジン、`lease_epoch` フェンシング、待機キュー、秘密マスク監査ログ |
| `crates/nexum-remote` | `russh` / `russh-sftp` 通信、ポートフォワード、`ProxyJump` / `ProxyCommand` / GCP IAP / AWS SSM 接続 |
| `crates/nexum-db-inspector` | 対象ワークスペース DB 接続（SQLite / PostgreSQL / MySQL）、`sqlparser` Fail-Closed 分類・承認ゲート付き内蔵 DB MCP |
| `crates/nexum-importer` | 12 ツールのローカル会話検出・読み取り専用インポート（大容量 SQLite のゼロコピー WAL MVCC 読取およびスナップショット対応） |
| `crates/nexum-extensions` | **フォーク境界 #3**: 追加 `AgentDriver` / `CloudConnector` / `SessionImporter` の登録点（`registry.rs`） |
| `crates/nexumd` | 常駐デーモン（HTTP / JSON-RPC / WS / PWA 配信 / QR + Passkey 認証 / 自己完結 VAPID Web Push） |
| `crates/nexum-desktop` | Tauri v2 薄型デスクトップシェル（カスタム統合タイトルバー・終了選択・2 段階トレイ常駐・`--data-dir` 隔離起動・デーモン自動起動） |
| `packages/rpc-types` | `nexum-contracts` から自動生成された TypeScript 型パッケージ（手編集禁止） |
| `apps/web` | デスクトップ / モバイル PWA 共通の単一 React + Vite UI（**フォーク境界 #4**: `src/extensions/`） |

詳細は [docs/architecture.md](docs/architecture.md) を参照してください。

## 主要機能（v1.5）

1. **外部エージェント統合 & PTY / Worktree 管理**
   - 統一 `AgentDriver` 契約で外部エージェント（`codex-acp`, `gemini --acp`, `opencode acp`, `agy --acp`, Claude Code CLI `stream-json`）を接続（[presets/drivers/external-agents.toml](presets/drivers/external-agents.toml)）。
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
    - プロンプト Markdown ライブ自動整形 ⇔ Raw 切替入力・添付ステージング・`@` ファイル検索・`$` スキル補完・`/` コマンド補完に加え、独立モーダル群（消費率 `%` ドーナツゲージで公式 CLI ローカルテレメトリ優先＋編集可能 5 時間 / 週間参考上限フォールバックを備えた「使用量・上限」、GitHub、グループ見出しと選択中タブを整理した縦ナビ「ハーネス設定」、縦タブ「リモートツール」）と左縦タブ 10 カテゴリ統合設定モーダル（送信キー `composer.submit` や Canvas 連結ドラッグ `canvas.dragConnected` を含む全 24 操作キーボード録音キーバインド・背景画像 / Canvas ドット / プロンプト＆出力カード不透明度 `0%`〜`100%`・Web Audio 通知音・終了選択・アプリ情報等）を提供。

## 認証の二層分離ポリシー

- **内蔵ハーネス（`AuthLayer::ApiKeyOrIam`）**: OS キーリングに保持した API キーまたはクラウド IAM に直結します。
- **定額プラン CLI（`AuthLayer::PlanCli`）**: 公式 CLI 経由での認証に完全分離しています。
- **無断フォールバック禁止**: 定額プラン認証が失敗した際に、従量課金 API へ無断フォールバックする実装を行いません。

## インストール（3 OS 対応）

### 1. デスクトップ版・ヘッドレス版の配布物

GitHub Releases から各 OS 向けの配布アーカイブを取得できます。

| OS | デスクトップ版（Tauri v2 + `nexumd`） | ヘッドレス常駐デーモン |
| :--- | :--- | :--- |
| **Windows (x64)** | MSI / NSIS インストーラ | `nexumd.exe` 単体バイナリ |
| **macOS (Apple Silicon / Intel)** | DMG / `.app` バンドル | `nexumd` 単体バイナリ |
| **Linux (x64)** | AppImage / `.deb` | `nexumd` 単体バイナリ |

配布パッケージには依存ライセンス全文を統合した `THIRD_PARTY_NOTICES.html` が同梱されます。

### 2. ソースビルド

#### 前提ツール

- **Rust**（stable toolchain、`rustfmt` / `clippy` 含む）
- **Node.js**（24 以上推奨）
- **pnpm**（`corepack enable` で有効化可能）
- **OS 別システム依存**:
  - **Windows**: Visual Studio Build Tools（MSVC）、WebView2 ランタイム
  - **macOS**: Xcode Command Line Tools（`xcode-select --install`）
  - **Linux (Debian / Ubuntu 系)**:
    ```bash
    sudo apt-get update
    sudo apt-get install -y \
      build-essential pkg-config libssl-dev \
      libwebkit2gtk-4.1-dev libayatana-appindicator3-dev \
      librsvg2-dev libgtk-3-dev patchelf
    ```

#### ビルド手順

```bash
# Web フロントエンドビルド
pnpm install --frozen-lockfile
pnpm --dir apps/web build

# 常駐デーモン + デスクトップシェル（Release ビルド）
cargo build --release -p nexumd -p nexum-desktop
```

## クイックスタート

### デスクトップ起動

`nexum-desktop` を起動すると、同一ディレクトリ内の `nexumd` をバックグラウンドで自動起動し、カスタム統合タイトルバー付きで表示されます。ウィンドウ `×` 閉鎖時は初回確認ダイアログから動作（トレイ格納 / アプリのみ終了 / `nexumd` 含め完全終了）を選択・永続化できます。トレイ格納後は Stage 1（非表示・即座復帰）となり、アイドル時間経過後またはトレイメニューから Stage 2（WebView 解放・`nexumd` のみ常駐）へ移行します。また `--data-dir <path>`（または `NEXUM_DATA_DIR`）を指定すると、DB・設定・WebView プロファイルを隔離した別インスタンスとして起動できます。

※ `v1.5` のヘッドレス・CLI 制御は `nexumd` バイナリを直接使用します（`nexum` CLI 名は `branding/brand.toml` に定義）。

### ヘッドレス起動（`nexumd`）

```bash
nexumd \
  --host 127.0.0.1 \
  --port 47820 \
  --data-dir /path/to/nexum-data \
  --web-dist-dir apps/web/dist
```

主な CLI オプション:

| オプション | 説明 |
| :--- | :--- |
| `--host <addr>` | リッスンアドレス（既定: `127.0.0.1`） |
| `--port <u16>` | リッスンポート（既定: `47820`） |
| `--data-dir <path>` | SQLite DB・認証トークン・設定の保存先ディレクトリ |
| `--web-dist-dir <path>` | PWA / Web UI 静的配信ディレクトリ（`apps/web/dist` 等） |
| `--remote-origin <url>` | リモートアクセスで許可する HTTPS オリジン（カンマ区切りで複数指定可） |
| `-h`, `--help` | ヘルプ表示 |

主な HTTP エンドポイント:

- `GET /health`: ヘルスチェック
- `POST /api/rpc`: JSON-RPC 2.0 エンドポイント
- `GET /ws`, `GET /ws/pty/{pty_id}`: イベントストリーム / PTY バイナリストリーム
- `GET /manifest.webmanifest`, `GET /sw.js`: PWA マニフェスト / Service Worker
- `GET /notices`, `GET /third-party-notices.html`: サードパーティライセンス通知表示（Web UI の設定モーダル内「アプリ情報」からも閲覧可能）

### スマホ遠隔接続（Tailscale HTTPS 推奨）

1. ホスト PC で `tailscale serve` を用い、ローカル `nexumd` へ HTTPS オリジンを公開します。
2. `nexumd` に `--remote-origin https://<your-host>.<tailnet>.ts.net` と `--web-dist-dir apps/web/dist` を指定して起動します。
3. デスクトップ UI の遠隔設定画面から 60 秒単回 QR コードを表示し、スマートフォンのカメラで開いて WebAuthn Passkey を登録します。
4. iOS Safari / Android Chrome で「ホーム画面に追加」を実行すると、PWA として VAPID Web Push 通知を受信できます。

## フォーク・独自ブランディング

Nexum はコア層への変更を最小限に抑え、以下の **フォーク境界 4 箇所** だけで独自ブランド・プリセット・ドライバー・UI 拡張を追加できる構成です。

1. `branding/`（`brand.toml`, `theme.css`）
2. `presets/`（ハーネス・プロバイダ・外部エージェント・クラウド接続テンプレート）
3. `crates/nexum-extensions/src/registry.rs`（追加 `AgentDriver` / `CloudConnector` / `SessionImporter`）
4. `apps/web/src/extensions/`（追加 Dock パネル / カスタム Canvas ノード）

具体的なカスタマイズ手順と上流追従フローは [docs/forking-guide.md](docs/forking-guide.md) を参照してください。

## 開発・検証コマンド

```bash
# SimVer 一致検証
node scripts/check-simver.mjs

# 共有契約型エクスポート & 差分ゼロ検証
cargo run -p nexum-contracts --bin export-types
git diff --exit-code packages/rpc-types

# Rust フォーマット / Lint / テスト / ライセンス監査
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny check licenses

# サードパーティ通知 HTML 生成 / 一致検証
node scripts/generate-third-party-notices.mjs --check

# Web 型チェック / テスト / ビルド / 初期バンドルサイズ検証
pnpm --dir apps/web typecheck
pnpm --dir apps/web test
pnpm --dir apps/web build
node apps/web/scripts/check-bundle-size.mjs

# フォーク境界スモークテスト
node scripts/test-fork-smoke.mjs
```

起動性能ベンチマークのベースライン記録は [docs/benchmarks/m0-startup.md](docs/benchmarks/m0-startup.md) を参照してください。

## ライセンスと関連ドキュメント

- 本リポジトリ自身のソースコードは **100% 純 MIT License**（[LICENSE](LICENSE)）で公開されています。
- 依存サードパーティのライセンス全文と通知は `THIRD_PARTY_NOTICES.html`、`nexumd` の `/notices`（`/third-party-notices.html`）、および Web UI 設定モーダル内の **アプリ情報 / サードパーティライセンス** から確認できます。
- [CHANGELOG.md](CHANGELOG.md): `0.1`〜`1.5` のリリース履歴
- [CONTRIBUTING.md](CONTRIBUTING.md): 開発環境・規約・検証手順
- [docs/forking-guide.md](docs/forking-guide.md): フォーク境界 4 箇所の拡張ガイド
- [docs/architecture.md](docs/architecture.md): アーキテクチャ設計正本
