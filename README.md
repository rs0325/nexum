# Nexum

軽量・高速起動を重視したマルチ AI エージェント統合管理アプリケーションです。
常駐デーモン **`nexumd`**（Rust 単一バイナリ）、**Tauri v2** 薄型デスクトップシェル、およびデスクトップ / モバイル PWA 共通の **単一 React UI** で構成されます。

## 主な特徴

- **外部エージェント統合 & 内蔵カスタム可能ハーネス**
  - ACP（Agent Client Protocol）および CLI ブリッジで外部エージェント（`codex-acp` / `gemini` / `opencode` / `agy` / Claude Code 等）を統一インターフェースで管理
  - Rust 内蔵のカスタム可能ハーネス（`nexum-harness`）により、プロンプト合成・コンテキスト圧縮・ツール/MCP 選択・承認ポリシー & 予算制限・6 箇所のライフサイクルフック・モデルルーティング・軽量ステージ DAG ワークフローを宣言的 TOML と GUI で設定可能
- **OS ユーザー単位の SSH/SFTP 排他貸出 & クラウド連携**
  - `russh` / `russh-sftp` による非同期 SSH/SFTP と、`host + os_user [+ scope]` 単位の排他 Lease 制御（フェンシングトークン、待機キュー、切断猶予、強制回収、監査ログ）
  - 標準 SSH / Tailscale / `ProxyJump` / `ProxyCommand` に加え、GCP IAP（`gcloud`）、AWS SSM（`aws` + `session-manager-plugin`）、Colab Enterprise / 自前 VM・ローカル Jupyter に対応
- **2 層 DB 対応**
  - Nexum 永続化・共有 DB: 既定は組込 **SQLite (WAL + FTS5)**、複数 PC・チーム共有時は **PostgreSQL** に切替可能
  - ワークスペース対象 DB 管理: SSH リースと連動した DB Inspector パネルおよび承認ゲート付き内蔵 MCP ツール（`sqlparser` による読取/更新判定）
- **Attention Inbox & 3 ビュー即時切替**
  - 承認要求・質問・リース競合・秘密情報入力・ステージ/予算ゲートを **Attention Inbox** で一元管理し、後続ブロック数と経過時間で優先度ソート
  - **Workspace Dock**（分割タブ UI）・**Visual Workflow Canvas**（DAG・リース状態の可視化）・**Triage Inbox**（ワンキー回答）を単一状態ストアから即時切替
- **App Store 不要のスマホ遠隔 PWA & VAPID Web Push**
  - Tailscale（`tailscale serve` HTTPS）等の上で動作するレスポンシブ PWA、60 秒ワンタイム QR ペアリング + WebAuthn Passkey 認証、自己完結型 ECDSA P-256 **VAPID Web Push** 通知
- **他ツールからのセッション移植**
  - Codex / Gemini CLI / OpenCode / Claude Code / T3 Code の会話ログを正規化インポートして閲覧・全文検索・別エージェントでのフォーク継続が可能（非公開 DB の書き換えなし）
- **フォーク拡張性**
  - ブランド定義・宣言的プリセット・バックエンド登録点・UI 拡張点の 4 境界にカスタマイズ箇所を隔離し、上流追従時のコンフリクトを最小化
- **多言語対応（i18n）**
  - 日本語（`ja`）および英語（`en`）を初期同梱

## ロードマップ概要

SimVer（`MAJOR.MINOR`）で段階的に開発を進めます。

| バージョン | マイルストーン | 概要 |
| :--- | :--- | :--- |
| `0.1` | M0 | リポジトリ骨格、最小 `nexumd` + Tauri v2 + React、起動速度・メモリ実測 |
| `0.2` | M1 | SQLite WAL + WS `seq_id` 同期、外部エージェント接続、PTY & Git worktree、Dock UI & i18n |
| `0.3` | M2 | Attention Inbox、Visual Workflow Canvas、Triage Inbox、3 ビュー即時切替 |
| `0.4` | M3 | 内蔵カスタム可能ハーネス（7 軸カスタマイズ）、GUI エディタ & Prompt Inspector |
| `0.5` | M4 | SSH/SFTP・クラウド接続・OS ユーザー排他 Lease、PostgreSQL 共有モード、DB Inspector & 承認 MCP |
| `0.6` | M5 | モバイル遠隔 PWA、QR ペアリング & Passkey、VAPID Web Push、セッション移植 |
| `1.0` | M6 | Windows / macOS / Linux 配布ビルド、サードパーティ通知同梱、フォーク拡張検証、正式公開 |
| `1.1+` | Post-v1.0 | 汎用仮想画面確認システム（`nexum-display`）を非破壊追加予定 |

詳細な設計は [docs/architecture.md](docs/architecture.md) を参照してください。

## 開発前提環境

- **Rust**（stable ツールチェーン）
- **Node.js**（LTS）
- **pnpm**
- **各 OS の Tauri v2 前提パッケージ**（Windows: WebView2 / Build Tools、macOS: Xcode Command Line Tools、Linux: WebKitGTK・GTK 等）

### 基本検証コマンド

※ 各スクリプト・クレート・フロントエンドパッケージは M0 で順次整備されます。

```bash
# SimVer 一致検証
node scripts/check-simver.mjs

# 共有契約型エクスポート & 差分チェック
cargo run -p nexum-contracts --bin export-types
git diff --exit-code packages/rpc-types

# Rust フォーマット / Lint / テスト / ライセンス検査
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo build -p nexumd
cargo test --workspace
cargo deny check licenses

# Web 型チェック / テスト / ビルド
pnpm --dir apps/web typecheck
pnpm --dir apps/web test
pnpm --dir apps/web build
```

## ライセンス方針

本リポジトリのソースコードは **MIT License**（[LICENSE](LICENSE)）の下で公開されています。
バイナリ配布時には、`Apache-2.0` 等の依存サードパーティパッケージに関するライセンス全文および通知をまとめた `THIRD_PARTY_NOTICES.html` を同梱します。
