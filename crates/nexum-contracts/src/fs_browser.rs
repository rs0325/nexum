//! `v1.3` 共有契約: Web / Remote PWA フォールバック用ローカルディレクトリ参照（読み取り専用メタデータ）。

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// ローカルファイルシステム参照用 JSON-RPC 2.0 メソッド名定数。
pub mod rpc_methods {
    pub const FS_BROWSE_LOCAL: &str = "fs.browse_local";
    pub const FS_PREVIEW_IMAGE: &str = "fs.preview_image";
}

/// 参照エントリ種別（ファイル内容は一切扱わずディレクトリ／通常ファイル種別のみ）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum FsBrowseEntryKind {
    Directory,
    File,
}

/// クイックジャンプ先ルート種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum FsQuickRootKind {
    Home,
    Root,
    Drive,
}

/// クイックジャンプ先ルート（ホームディレクトリ、Unix `/`、Windows `C:\` 等）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct FsQuickRoot {
    pub label: String,
    pub path: String,
    pub kind: FsQuickRootKind,
}

/// 単一ディレクトリ／ファイルエントリの最小メタデータ。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct FsBrowseEntry {
    pub name: String,
    pub path: String,
    pub kind: FsBrowseEntryKind,
    pub is_hidden: bool,
    pub is_symlink: bool,
}

/// `fs.browse_local` RPC パラメータ型（省略または空オブジェクト `{}` でホーム／既定ルートを開く）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct FsBrowseLocalParams {
    /// 参照先パス。未指定・空文字時はホームディレクトリ（不在時は `/` または先頭ドライブ）。
    /// ファイルパスや未作成の子パスが渡された場合は最近傍の実在親ディレクトリへ自動フォールバックする。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub path: Option<String>,
    /// 通常ファイルを一覧に含めるか（フォルダ選択モードでは `false`、ファイル選択モードでは `true`）。
    #[serde(default)]
    pub include_files: bool,
    /// ドットファイル（`.` 始まり）および Windows 隠し属性エントリを含めるか（既定 `false`）。
    #[serde(default)]
    pub include_hidden: bool,
    /// `include_files == true` 時の拡張子フィルタ（先頭ドットなし小文字比較。空配列なら全ファイル表示）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<String>,
    /// 返却エントリ上限（未指定時 `500`、`1..=1000` にクランプ）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub limit: Option<u32>,
}

/// `fs.browse_local` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct FsBrowseLocalResult {
    /// 実際に開かれたディレクトリの正規化済み絶対パス。
    pub current_path: String,
    /// 親ディレクトリパス（ルート到達時は `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub parent_path: Option<String>,
    /// ディレクトリ優先・名前昇順でソート済みのエントリ一覧。
    pub entries: Vec<FsBrowseEntry>,
    /// 上限により一部エントリが省略された場合 `true`。
    pub truncated: bool,
    /// ホスト OS 上で利用可能なクイックルート一覧（Home, `/` または `C:\`, `D:\` 等）。
    pub quick_roots: Vec<FsQuickRoot>,
}

/// `fs.preview_image` RPC パラメータ型（ワークスペース / Worktree 境界内のラスタ画像プレビュー取得）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct FsPreviewImageParams {
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub session_id: Option<String>,
    pub path: String,
}

/// `fs.preview_image` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct FsPreviewImageResult {
    pub mime_type: String,
    #[ts(type = "number")]
    pub byte_length: u64,
    pub data_base64: String,
}
