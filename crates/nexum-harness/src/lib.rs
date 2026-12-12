//! Nexum 内蔵カスタム可能ハーネス (`nexum-harness`)。
//!
//! 7 軸カスタマイズ（プロンプト・コンテキスト・ツール/MCP・承認ポリシー/予算・
//! ライフサイクルフック・モデルルーティング・ステージ DAG）を提供する。

pub mod config;
pub mod context;
pub mod dag;
pub mod driver;
pub mod hooks;
pub mod llm;
pub mod mcp;
pub mod policy;
pub mod ports;
pub mod prompt;
pub mod tools;
