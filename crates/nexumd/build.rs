use flate2::{Compression, write::GzEncoder};
use std::env;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

fn collect(root: &Path, dir: &Path, files: &mut Vec<String>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            collect(root, &path, files)?;
        } else if kind.is_file() && entry.file_name() != "third-party-notices.html" {
            files.push(
                path.strip_prefix(root)
                    .unwrap()
                    .to_str()
                    .expect("配信パスは UTF-8 必須")
                    .replace('\\', "/"),
            );
        }
    }
    Ok(())
}

fn main() -> io::Result<()> {
    println!("cargo:rerun-if-env-changed=NEXUM_REQUIRE_WEB_DIST");
    println!("cargo:rustc-check-cfg=cfg(embedded_web)");
    let dist = Path::new("../../apps/web/dist");
    let watch = if dist.is_dir() {
        dist
    } else {
        dist.parent().unwrap()
    };
    println!("cargo:rerun-if-changed={}", watch.display());
    let mut files = Vec::new();
    if dist.is_dir() {
        collect(dist, dist, &mut files)?;
    }
    let ready = files.iter().any(|p| p == "sw.js")
        && files.iter().any(|p| {
            p.strip_prefix("assets/")
                .is_some_and(|name| name.ends_with(".js") && !name.contains('/'))
        })
        && files.iter().any(|p| p == "index.html")
        && !fs::read_to_string(dist.join("index.html"))?.contains("UI bundle not built yet.");
    if ready {
        println!("cargo:rustc-cfg=embedded_web");
    } else {
        assert!(
            env::var("NEXUM_REQUIRE_WEB_DIST").as_deref() != Ok("1"),
            "apps/web/dist が未ビルドです。Web UI をビルドしてください"
        );
        files.clear();
    }
    files.sort();
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let mut table = File::create(out.join("embedded_web_dist.rs"))?;
    writeln!(table, "static EMBEDDED_WEB_ASSETS: &[(&str, &[u8])] = &[")?;
    for (i, path) in files.iter().enumerate() {
        let name = format!("asset-{i}.gz");
        let mut gzip = GzEncoder::new(File::create(out.join(&name))?, Compression::best());
        io::copy(&mut File::open(dist.join(path))?, &mut gzip)?;
        gzip.finish()?;
        writeln!(table, "({path:?}, include_bytes!({name:?})),")?;
    }
    writeln!(table, "];")
}
