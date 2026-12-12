use std::fs;
use std::path::PathBuf;

const PLACEHOLDER_INDEX_HTML: &str = r#"<!doctype html>
<html lang="en">
  <head>
    <meta charset="utf-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1" />
    <title>Desktop Shell</title>
  </head>
  <body>
    <main id="root">UI bundle not built yet.</main>
    <script>
      if (typeof window.__NEXUM_ON_UI_READY__ === "function") {
        window.__NEXUM_ON_UI_READY__({ uiReadyEpochMs: Date.now() });
      }
    </script>
  </body>
</html>
"#;

fn main() {
    let manifest_dir =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let dist_dir = manifest_dir.join("../../apps/web/dist");
    let index_html = dist_dir.join("index.html");

    if !index_html.exists() {
        println!("cargo:warning=apps/web/dist/index.html not found; generating placeholder HTML");
        fs::create_dir_all(&dist_dir).expect("failed to create placeholder apps/web/dist");
        fs::write(&index_html, PLACEHOLDER_INDEX_HTML)
            .expect("failed to write placeholder apps/web/dist/index.html");
    }

    tauri_build::build();
}
