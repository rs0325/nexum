# Nexum へのコントリビューションガイド

Nexum への貢献ありがとうございます。本リポジトリで開発・PR 作成を行う前に、以下の規約と手順を確認してください。詳細な開発規約の正本は [AGENTS.md](AGENTS.md)、設計の正本は [docs/architecture.md](docs/architecture.md) です。

## 1. 開発前提環境（3 OS 対応）

### 共通ツール
- **Rust**: stable toolchain（`edition = "2024"`、`rustfmt` / `clippy` 必須）
- **Node.js**: 24 以上推奨
- **pnpm**: `corepack enable` で有効化可能（または `pnpm` グローバル導入）
- **cargo-deny**: ライセンス・脆弱性・ソース制限の検査に使用
  ```bash
  cargo install cargo-deny --locked
  ```

### OS 別システム依存

#### Windows
- Visual Studio Build Tools（MSVC C++ ワークロード）
- Microsoft Edge WebView2 ランタイム（Windows 11 は標準搭載）

#### macOS
- Xcode Command Line Tools:
  ```bash
  xcode-select --install
  ```

#### Linux（Debian / Ubuntu 系）
```bash
sudo apt-get update
sudo apt-get install -y \
  build-essential \
  pkg-config \
  libssl-dev \
  libwebkit2gtk-4.1-dev \
  libayatana-appindicator3-dev \
  librsvg2-dev \
  libgtk-3-dev \
  patchelf
```

### ソースビルド

```bash
# Web フロントエンドビルド
pnpm install --frozen-lockfile
pnpm --dir apps/web build

# 常駐デーモン + デスクトップシェル（Release ビルド）
cargo build --release -p nexumd -p nexum-desktop
```

- ビルドした `nexum-desktop` は同一ディレクトリの `nexumd` を自動起動します。開発中に普段使いのデータへ影響を与えないよう、`--data-dir <path>`（または `NEXUM_DATA_DIR`）で隔離したデータディレクトリを指定できます。
- ヘッドレス起動オプション・HTTP エンドポイントは [docs/architecture.md](docs/architecture.md) の「HTTP エンドポイントと CLI オプション」を参照してください。

## 2. ブランチ・コミット・ラベル規約

- **言語**: コメント、ドキュメント、Issue、PR、コミットメッセージは日本語で記述します。
- **ブランチ運用**:
  - `develop`: 開発基準ブランチ・PR のマージ先
  - `main`: リリース専用ブランチ（ユーザー承認後のみ更新）
  - 作業ブランチ: `feature/issue-<番号>`
- **コミット形式**: `type: 概要`（例: `feat: ...`, `fix: ...`, `docs: ...`, `test: ...`, `refactor: ...`, `build: ...`, `chore: ...`）
- **ラベル規約**:
  - 優先度: `priority: critical` / `priority: high` / `priority: medium` / `priority: low`
  - 種別: `type: bug` / `type: feature` / `type: refactor` / `type: docs` / `type: test` / `type: build` / `type: chore`

## 3. SimVer 運用規約

- バージョンの単一正本はリポジトリ直下の [VERSION](VERSION)（`MAJOR.MINOR` 形式、先頭 `v` なし）です。
- 3 桁表記が必須のマニフェスト（`Cargo.toml` / ルート `package.json` / `apps/web/package.json` / `packages/rpc-types/package.json` / `crates/nexum-desktop/tauri.conf.json`）は `MAJOR.MINOR.0` に固定します。
- 変更後は必ず `node scripts/check-simver.mjs` で一致を検証してください。リリース時は `node scripts/check-simver.mjs --expect-tag v<MAJOR.MINOR>` を使用します。

## 4. 4 つの共有契約の凍結ルール

並列開発時の手戻りを防ぐため、以下の 4 契約を変更する場合は事前の合意・更新を先行させてください。

1. **RPC / イベント型正本**: `crates/nexum-contracts` から `packages/rpc-types` へ自動生成します。`packages/rpc-types` の手編集は禁止です。
2. **`AgentDriver` トレイト**: 外部ドライバー・内蔵ハーネス・UI が共通利用する統合契約（`crates/nexum-core/src/driver.rs`）。
3. **`ExecutionTarget` & `LeaseToken`**: ローカル実行と SSH リース先実行の最小抽象（`lease_id`, `lease_epoch` 必須）。
4. **DB マイグレーション採番**: マイルストーン冒頭でスキーマ変更を先行確定します（`v1.6` 時点で SQLite: `0001`〜`0012`、PostgreSQL: `migrations_pg/0001`。一覧は [docs/architecture.md](docs/architecture.md) の「4 つの共有契約」を参照）。

## 5. フォーク境界 4 箇所の保護

コア層へアプリ名・識別子・フォーク固有分岐をハードコードしないでください。変更頻度の高い拡張点は以下 4 箇所に限定されています。

1. `branding/`（アプリ名、CLI/デーモン名、バンドル識別子、既定 URL、テーマ CSS 変数）
2. `presets/`（ハーネス定義、LLM プロバイダ定義、外部エージェント定義、クラウド接続テンプレート）
3. `crates/nexum-extensions/src/registry.rs`（追加 `AgentDriver` / `CloudConnector` / `SessionImporter` 登録点）
4. `apps/web/src/extensions/`（追加 Dock パネル・カスタム Canvas ノード登録点）

詳細は [docs/forking-guide.md](docs/forking-guide.md) を参照してください。

## 6. 純 MIT 維持と依存ライセンス制約

- 本リポジトリ自身のソースコードは **100% 純 MIT**（[LICENSE](LICENSE)）を維持します。
- `Apache-2.0` / `MPL-2.0` / `GPL` 系プロジェクトからのソースコード転載・ベンダリングを禁止します。
- Rust 依存クレートは [deny.toml](deny.toml) の許可ライセンス・ソース制限（crates.io のみ、git 依存不可、wildcard 禁止）を満たすもののみ採用してください。
  - `MPL-2.0` は原則拒否とし、Tauri v2 の未改変必須推移依存 5 クレート（`option-ext`, `cssparser`, `cssparser-macros`, `dtoa-short`, `selectors`）のみクレート単位例外として許可しています。
- Web 依存パッケージも許可ライセンスのみ採用し、商用パッケージの使用を禁止します。
- 依存関係を変更した際は `node scripts/generate-third-party-notices.mjs` で `THIRD_PARTY_NOTICES.html` を再生成し、`--check` で差分ゼロを確認してください。

## 7. 認証の二層分離と過剰抽象化の禁止

- **認証二層分離**:
  - 内蔵ハーネスは OS キーリングの API キーまたはクラウド IAM に直結します。
  - 定額プラン認証は公式 CLI 経由に分離します。
  - 定額プラン認証が失敗した際に、従量 API 課金へ無断フォールバックする実装は禁止です。
- **過剰抽象化の禁止**:
  - Post-v1.0（`1.1+`）機能（汎用仮想画面確認システム `nexum-display` 等）のための空抽象・未使用トレイト・未使用クレートを先行導入しないでください。

## 8. ローカル必須検証コマンド

PR 提出前に、変更内容に応じて以下の検証コマンドを実行して通過を確認してください。

```bash
# 1. SimVer 一致検証
node scripts/check-simver.mjs

# 2. 共有契約型のエクスポート & 差分ゼロ検証
cargo run -p nexum-contracts --bin export-types
git diff --exit-code packages/rpc-types

# 3. Rust フォーマット / Lint / テスト / ライセンス検査
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny check licenses

# 4. サードパーティライセンス通知 HTML 一致検証
node scripts/generate-third-party-notices.mjs --check

# 5. Web 型チェック / テスト / ビルド / 初期バンドルサイズ検証
pnpm --dir apps/web typecheck
pnpm --dir apps/web test
pnpm --dir apps/web build
node apps/web/scripts/check-bundle-size.mjs

# 6. フォーク境界スモークテスト
node scripts/test-fork-smoke.mjs
```

起動性能ベンチマークのベースライン記録は [docs/benchmarks/m0-startup.md](docs/benchmarks/m0-startup.md) を参照してください。

## 9. 個人情報・シークレット秘匿ルール

- 公開文面、コードコメント、コミットメッセージ、Issue、PR、テストフィクスチャに、ローカル OS ユーザー名、個人環境の絶対パス、API キー・トークン等の認証情報を一切含めないでください。
- 秘密情報は環境変数または OS キーリング経由でのみ扱い、`.env` や `*.token` 等のローカル実行時ファイルはコミットしないでください。
