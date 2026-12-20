# Nexum 開発規約（AGENTS.md）

本リポジトリで作業するすべての開発者・エージェントが遵守すべき固有規約です。

## 1. 言語・ブランチ・SimVer 運用

- **言語**: コメント、ドキュメント、Issue、PR、コミットメッセージは日本語で記述する。コミット形式は `type: 概要` とする。
- **ブランチ運用**:
  - `develop`: 開発基準ブランチ・PR のマージ先
  - `main`: リリース専用ブランチ（ユーザー承認後のみ更新）
  - 作業ブランチ: `feature/issue-<番号>`
- **ラベル規約**:
  - 優先度: `priority: critical` / `priority: high` / `priority: medium` / `priority: low`
  - 種別: `type: bug` / `type: feature` / `type: refactor` / `type: docs` / `type: test` / `type: build` / `type: chore`
- **SimVer 運用**:
  - `VERSION` ファイル（通常版 `MAJOR.MINOR` またはパッチ版 `MAJOR.MINOR.PATCH`（`PATCH >= 1`）、先頭 `v` なし）を単一正本とする。
  - 3 桁表記が必須の各マニフェスト（`Cargo.toml` / `package.json` / `tauri.conf.json`）は、通常版を `MAJOR.MINOR.0`、パッチ版を `MAJOR.MINOR.PATCH` に揃え、CI による一致検証を必須とする。

## 2. フォーク境界 4 箇所の隔離

フォーク時のコンフリクトを最小化するため、変更頻度の高い拡張点を以下の 4 箇所に限定する。

1. `branding/`（アプリ名、CLI/デーモン名、バンドル識別子、既定 URL、テーマ CSS 変数）
2. `presets/`（ハーネス定義、LLM プロバイダ定義、クラウド接続テンプレート）
3. `crates/nexum-extensions/src/registry.rs`（追加 Driver / Cloud / Importer の登録点）
4. `apps/web/src/extensions/`（追加 UI パネル・カスタム Canvas ノードの登録点）

コア層へアプリ名・識別子・フォーク固有分岐をハードコードしないこと。

## 3. 純 MIT 維持 + 依存ライセンス規約

- 本リポジトリ自身のソースコードは **100% 純 MIT** を維持する。
- `Apache-2.0` / `MPL-2.0` / `GPL` 系プロジェクトからのソースコード転載・ベンダリングを禁止する。
- Rust 依存クレートは `deny.toml` の許可ライセンス・ソース制限を満たすもののみ採用する。
- Web 依存パッケージも許可ライセンスのみ採用し、商用パッケージ（例: 有償版拡張パッケージ）の使用を禁止する。
- リリース配布物には、依存ライセンス全文と通知を統合した `THIRD_PARTY_NOTICES.html` を同梱する（M6）。

## 4. 4 共有契約の凍結ルール

並列開発時の手戻りを防ぐため、以下の 4 契約を変更する場合は事前の合意・更新を先行させる。

1. **RPC / イベント型正本**: `crates/nexum-contracts` から `packages/rpc-types` へ自動生成する。`packages/rpc-types` の手編集は禁止し、CI で差分ゼロを検証する。
2. **`AgentDriver` トレイト**: 外部ドライバー・内蔵ハーネス・UI が共通利用する統合契約。
3. **`ExecutionTarget` & `LeaseToken`**: ローカル実行と SSH リース先実行の最小抽象（`lease_id`, `lease_epoch` 必須）。
4. **DB マイグレーション採番**: マイルストーン冒頭でスキーマ変更を先行確定する。

## 5. 認証境界・過剰抽象化の禁止

- **認証の二層分離**:
  - 内蔵ハーネスは OS キーリングに保持した API キーまたはクラウド IAM に直結する。
  - 定額プラン認証は公式 CLI 経由に分離する。
  - 定額プラン認証が失敗した際に、従量 API 課金へ無断フォールバックする実装を禁止する。
- **過剰抽象化の禁止**: Post-v1.0 機能（汎用仮想画面確認システム等）のための空抽象・未使用トレイト・未使用クレートを先行導入しない。

## 6. ローカル必須検証コマンド

変更内容に応じて以下を実行し、通過を確認する。

```bash
node scripts/check-simver.mjs
cargo run -p nexum-contracts --bin export-types
git diff --exit-code packages/rpc-types
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo build -p nexumd
cargo test --workspace
cargo deny check licenses
pnpm --dir apps/web typecheck
pnpm --dir apps/web test
pnpm --dir apps/web build
```

## 7. 個人情報・秘密情報の秘匿

- 公開文面、コードコメント、コミットメッセージ、Issue、PR、テストフィクスチャに、ローカル OS ユーザー名、個人環境の絶対パス、API キー・トークン等の認証情報を一切含めない。
- 秘密情報は環境変数または OS キーリング経由でのみ扱い、`.env` や `*.token` 等のローカル実行時ファイルはコミットしない。
