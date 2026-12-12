//! `packages/rpc-types/src/generated.ts` を決定論的に生成するバイナリ。

use std::fs;
use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root must be two levels above nexum-contracts");
    let output_path = workspace_root
        .join("packages")
        .join("rpc-types")
        .join("src")
        .join("generated.ts");

    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent).expect("failed to create rpc-types/src directory");
    }

    let content = nexum_contracts::render_typescript_definitions();
    fs::write(&output_path, content).expect("failed to write generated.ts");
}
