use std::fs;
use std::path::Path;

use nexum_desktop::external_open::{
    is_execution_target, is_image_viewer_target, normalize_external_open_path,
    resolve_and_validate_workspace_path, validate_file_action_target,
};

#[test]
fn only_host_executables_are_allowed() {
    let temp = tempfile::tempdir().unwrap();
    for (ext, allowed) in [
        ("EXE", cfg!(windows)),
        ("bat", cfg!(windows)),
        ("cmd", cfg!(windows)),
        ("Ps1", cfg!(windows)),
        ("sh", cfg!(unix)),
        ("bash", cfg!(unix)),
        ("zsh", cfg!(unix)),
        ("command", cfg!(target_os = "macos")),
        ("AppImage", cfg!(target_os = "linux")),
        ("exe.txt", false),
        ("app", false),
    ] {
        let path = temp.path().join(format!("run.{ext}"));
        fs::write(&path, []).unwrap();
        assert_eq!(is_execution_target(&path), allowed, "{ext}");
    }
    for ext in ["exe", "sh", "app"] {
        let path = temp.path().join(format!("dir.{ext}"));
        fs::create_dir(&path).unwrap();
        assert_eq!(
            is_execution_target(&path),
            cfg!(target_os = "macos") && ext == "app"
        );
    }
}

#[test]
fn rejects_special_paths_before_access() {
    for path in [
        r"\\host\share\a.exe",
        r"\\.\pipe\test",
        "x.txt:stream",
        "dir/CON.exe",
        "NUL",
    ] {
        assert!(
            normalize_external_open_path(path)
                .unwrap_err()
                .starts_with("path_denied:"),
            "{path}"
        );
    }
}

fn resolve(root: &Path, path: &str) -> std::path::PathBuf {
    resolve_and_validate_workspace_path(path, "ws", root, None, &root.join("data")).unwrap()
}

#[test]
fn protects_internal_data_even_when_copying_a_parent() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let data = root.join("data");
    fs::create_dir(&data).unwrap();
    for name in [
        "daemon.token",
        "state.db",
        "run.exe",
        "run.sh",
        "attachments-old",
    ] {
        fs::write(data.join(name), []).unwrap();
    }
    for name in [
        ".",
        "data",
        "data/daemon.token",
        "data/state.db",
        "data/run.exe",
        "data/run.sh",
        "data/attachments-old",
    ] {
        assert!(
            validate_file_action_target(&resolve(root, name), &data)
                .unwrap_err()
                .starts_with("path_denied:"),
            "{name}"
        );
    }
    for dir in [
        "data/attachments",
        "data/scratch",
        "data/worktrees",
        "data-other",
    ] {
        fs::create_dir(root.join(dir)).unwrap();
        fs::write(root.join(dir).join("a.txt"), []).unwrap();
        validate_file_action_target(&resolve(root, dir), &data).unwrap();
        validate_file_action_target(&resolve(root, &format!("{dir}/a.txt")), &data).unwrap();
    }
}

#[test]
fn image_viewer_accepts_only_raster_files() {
    let temp = tempfile::tempdir().unwrap();
    for ext in [
        "PNG", "jpg", "Jpeg", "gif", "webp", "bmp", "ico", "avif", "tif", "tiff", "heic", "heif",
        "svg", "svgz", "html", "png.exe", "sh",
    ] {
        let path = temp.path().join(format!("sample.{ext}"));
        fs::write(&path, []).unwrap();
        assert_eq!(
            is_image_viewer_target(&path),
            !matches!(ext, "svg" | "svgz" | "html" | "png.exe" | "sh"),
            "{ext}"
        );
    }
    let dir = temp.path().join("folder.png");
    fs::create_dir(&dir).unwrap();
    assert!(!is_image_viewer_target(&dir));
}

#[test]
fn executable_and_image_links_cannot_disguise_a_secret() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let data = root.join("data");
    fs::create_dir_all(data.join("scratch")).unwrap();
    let secret = data.join("daemon.token");
    fs::write(&secret, []).unwrap();
    let name = if cfg!(windows) {
        "data/scratch/run.exe"
    } else {
        "data/scratch/run.sh"
    };
    for name in [name, "data/scratch/photo.png"] {
        #[cfg(windows)]
        if let Err(err) = std::os::windows::fs::symlink_file(&secret, root.join(name)) {
            if err.raw_os_error() == Some(1314) {
                eprintln!("シンボリックリンク作成権限がないため未検証");
                return;
            }
            panic!("{err}");
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&secret, root.join(name)).unwrap();
        let target = resolve(root, name);
        assert_eq!(target.file_name().unwrap(), "daemon.token");
        assert!(!is_execution_target(&target));
        assert!(!is_image_viewer_target(&target));
        assert!(validate_file_action_target(&target, &data).is_err());
    }
}

#[cfg(windows)]
#[test]
fn dropfiles_contains_wide_path_and_double_terminator() {
    let path = r"C:\資料\📁 テスト.txt";
    let data = nexum_desktop::os_clipboard::encode_dropfiles(Path::new(path));
    assert_eq!(
        &data[..20],
        &[20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0]
    );
    let (pairs, remainder) = data[20..].as_chunks::<2>();
    assert!(remainder.is_empty());
    let units: Vec<_> = pairs.iter().copied().map(u16::from_le_bytes).collect();
    assert_eq!(String::from_utf16(&units).unwrap(), format!("{path}\0\0"));
}
