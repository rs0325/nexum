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
      (function () {
        function signalUiReady() {
          if (typeof window.__NEXUM_ON_UI_READY__ === "function") {
            window.__NEXUM_ON_UI_READY__({ uiReadyEpochMs: Date.now() });
          }
        }
        if (window.__NEXUM_BOOTSTRAP__) {
          signalUiReady();
        } else if (typeof window.__NEXUM_GET_BOOTSTRAP__ === "function") {
          window.__NEXUM_GET_BOOTSTRAP__({ refresh: false }).then(signalUiReady, function () {});
        } else {
          signalUiReady();
        }
        if (typeof window.__NEXUM_ON_WARM_SHOWN__ === "function") {
          window.__NEXUM_ON_WARM_SHOWN__(function (detail) {
            if (typeof window.__NEXUM_REPORT_WARM_READY__ === "function") {
              requestAnimationFrame(function () {
                window.__NEXUM_REPORT_WARM_READY__({
                  reopenSeq: detail && detail.reopenSeq,
                  warmReadyEpochMs: Date.now(),
                });
              });
            }
          });
        }
      })();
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
