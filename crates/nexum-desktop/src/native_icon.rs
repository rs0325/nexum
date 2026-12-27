//! ファイル名による関連付けを優先し、固有アイコンだけ検証済みの実体を参照する。
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::Mutex,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Serialize;
use tauri::{State, Webview};

use crate::{
    external_open::{validate_file_action_target, validate_raw_path, validate_resolved_path},
    state::AppRuntimeState,
    window::ensure_authorized_main_webview,
};

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopFileIcon {
    mime_type: &'static str,
    data_base64: String,
    width: u32,
    height: u32,
}

#[derive(Default)]
struct Cache(VecDeque<(String, DesktopFileIcon)>);

impl Cache {
    fn get(&mut self, key: &str) -> Option<DesktopFileIcon> {
        let index = self.0.iter().position(|(k, _)| k == key)?;
        let entry = self.0.remove(index)?;
        let icon = entry.1.clone();
        self.0.push_back(entry);
        Some(icon)
    }

    fn insert(&mut self, key: String, (png, size): (Vec<u8>, u32)) -> Option<DesktopFileIcon> {
        if png.is_empty() || png.len().div_ceil(3) * 4 > 64 * 1024 {
            return None;
        }
        let icon = DesktopFileIcon {
            mime_type: "image/png",
            data_base64: STANDARD.encode(png),
            width: size,
            height: size,
        };
        self.0.retain(|(k, _)| k != &key);
        if self.0.len() == 256 {
            self.0.pop_front();
        }
        self.0.push_back((key, icon.clone()));
        Some(icon)
    }
}

fn local_path(raw: &str, data_dir: &Path, ext: &str) -> Option<PathBuf> {
    if !matches!(ext, "exe" | "ico" | "lnk" | "app") || !Path::new(raw).is_absolute() {
        return None;
    }
    validate_raw_path(raw).ok()?;
    let canonical = std::fs::canonicalize(raw).ok()?;
    let path = validate_resolved_path(&canonical).ok()?;
    validate_file_action_target(&path, data_dir).ok()?;
    if !path.extension()?.eq_ignore_ascii_case(ext)
        || !(path.is_file() || (ext == "app" && path.is_dir()))
    {
        return None;
    }
    Some(path)
}

fn lookup(
    cache: &Mutex<Cache>,
    raw: &str,
    dir: bool,
    data_dir: &Path,
    load: impl Fn(&str, bool, Option<&Path>) -> Option<(Vec<u8>, u32)>,
) -> Option<DesktopFileIcon> {
    let ext = Path::new(
        raw.trim_end_matches(['/', '\\'])
            .rsplit(['/', '\\'])
            .next()?,
    )
    .extension()
    .and_then(|s| s.to_str())
    .filter(|s| {
        s.len() <= 64
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+'))
    })
    .unwrap_or_default()
    .to_ascii_lowercase();
    let dir = dir && ext != "app";
    let cached = |key: String, path: Option<&Path>| {
        if let Some(icon) = cache.lock().ok()?.get(&key) {
            return Some(icon);
        }
        let bytes = load(&ext, dir, path)?;
        cache.lock().ok()?.insert(key, bytes)
    };
    if !dir
        && let Some(path) = local_path(raw, data_dir, &ext)
        && let Some(icon) = cached(format!("path:{}", path.display()), Some(&path))
    {
        return Some(icon);
    }
    cached(
        if dir {
            "dir".into()
        } else {
            format!("ext:{ext}")
        },
        None,
    )
}

/// メイン画面に 32〜64px の透過 PNG を返す。取得できない環境ではバッジ表示に委ねる。
#[tauri::command]
pub async fn desktop_get_file_icon(
    webview: Webview,
    state: State<'_, AppRuntimeState>,
    path_or_name: String,
    is_directory: Option<bool>,
) -> Result<Option<DesktopFileIcon>, String> {
    ensure_authorized_main_webview(&webview).map_err(|err| format!("permission_denied: {err}"))?;
    static CACHE: Mutex<Cache> = Mutex::new(Cache(VecDeque::new()));
    let data_dir = state.data_dir().to_path_buf();
    let get = move || {
        lookup(
            &CACHE,
            &path_or_name,
            is_directory.unwrap_or(false),
            &data_dir,
            platform::load,
        )
    };
    #[cfg(windows)]
    {
        tokio::task::spawn_blocking(get)
            .await
            .map_err(|err| err.to_string())
    }
    #[cfg(not(windows))]
    {
        let (send, recv) = tokio::sync::oneshot::channel();
        webview
            .run_on_main_thread(move || {
                let _ = send.send(get());
            })
            .map_err(|err| err.to_string())?;
        recv.await.map_err(|err| err.to_string())
    }
}

#[cfg(windows)]
mod platform {
    use std::path::Path;
    use windows::{
        Win32::{
            Graphics::Gdi::*,
            Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL},
            System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
            UI::{
                Shell::*,
                WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO},
            },
        },
        core::HSTRING,
    };

    struct Com;
    impl Drop for Com {
        fn drop(&mut self) {
            // 初期化に成功したワーカースレッド内で対になる解放を行う。
            unsafe { CoUninitialize() }
        }
    }

    struct Icon(HICON);
    impl Drop for Icon {
        fn drop(&mut self) {
            // SHGetFileInfoW が返すハンドルは呼び出し元が所有する。
            unsafe {
                let _ = DestroyIcon(self.0);
            }
        }
    }

    struct Bitmaps(ICONINFO);
    impl Drop for Bitmaps {
        fn drop(&mut self) {
            for bitmap in [self.0.hbmColor, self.0.hbmMask] {
                if !bitmap.is_invalid() {
                    unsafe {
                        let _ = DeleteObject(bitmap.into());
                    }
                }
            }
        }
    }

    struct Screen(HDC);
    impl Drop for Screen {
        fn drop(&mut self) {
            unsafe {
                ReleaseDC(None, self.0);
            }
        }
    }

    fn pixels(dc: HDC, bitmap: HBITMAP, size: i32) -> Option<Vec<u8>> {
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size,
                biHeight: -size,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bytes = vec![0; (size * size * 4) as usize];
        // 32bpp の上から下への DIB は行ごとのパディングが不要。
        let lines = unsafe {
            GetDIBits(
                dc,
                bitmap,
                0,
                size as u32,
                Some(bytes.as_mut_ptr().cast()),
                &mut info,
                DIB_RGB_COLORS,
            )
        };
        (lines == size).then_some(bytes)
    }

    pub(super) fn load(ext: &str, dir: bool, path: Option<&Path>) -> Option<(Vec<u8>, u32)> {
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().ok()? };
        let _com = Com;
        let mut flags = SHGFI_ICON | SHGFI_LARGEICON;
        let name = if let Some(path) = path {
            HSTRING::from(path.as_os_str())
        } else {
            flags |= SHGFI_USEFILEATTRIBUTES;
            HSTRING::from(if dir || ext.is_empty() {
                "file".to_owned()
            } else {
                format!("file.{ext}")
            })
        };
        let attrs = if dir {
            FILE_ATTRIBUTE_DIRECTORY
        } else {
            FILE_ATTRIBUTE_NORMAL
        };
        let mut file = SHFILEINFOW::default();
        // 各出力先は対応する Win32 構造体で、成功直後に所有権をガードへ渡す。
        let (bitmaps, size, dc) = unsafe {
            if SHGetFileInfoW(
                &name,
                attrs,
                Some(&mut file),
                size_of::<SHFILEINFOW>() as u32,
                flags,
            ) == 0
            {
                return None;
            }
            let icon = Icon(file.hIcon);
            let mut info = ICONINFO::default();
            GetIconInfo(icon.0, &mut info).ok()?;
            let bitmaps = Bitmaps(info);
            let mut bitmap = BITMAP::default();
            if GetObjectW(
                info.hbmColor.into(),
                size_of::<BITMAP>() as i32,
                Some((&raw mut bitmap).cast()),
            ) == 0
                || !(1..=256).contains(&bitmap.bmWidth)
                || bitmap.bmWidth != bitmap.bmHeight
            {
                return None;
            }
            let dc = GetDC(None);
            if dc.is_invalid() {
                return None;
            }
            (bitmaps, bitmap.bmWidth as usize, Screen(dc))
        };
        let color = pixels(dc.0, bitmaps.0.hbmColor, size as i32)?;
        let mask = if color.as_chunks::<4>().0.iter().all(|p| p[3] == 0) {
            Some(pixels(dc.0, bitmaps.0.hbmMask, size as i32)?)
        } else {
            None
        };
        encode_icon(&color, mask.as_deref(), size)
    }

    fn encode_icon(color: &[u8], mask: Option<&[u8]>, size: usize) -> Option<(Vec<u8>, u32)> {
        let out = size.clamp(32, 64);
        let mut rgba = Vec::with_capacity(out * out * 4);
        for pixel in 0..out * out {
            let source = if size == out {
                pixel
            } else {
                let (x, y) = (pixel % out, pixel / out);
                (y * size / out) * size + x * size / out
            };
            let i = source * 4;
            let alpha = mask.map_or(color[i + 3], |m| 255 - m[i]);
            // Windows の乗算済み BGRA を PNG の非乗算 RGBA に戻す。
            for &v in color[i..i + 3].iter().rev() {
                rgba.push(((v as u16 * 255) / alpha.max(1) as u16).min(255) as u8);
            }
            rgba.push(alpha);
        }
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, out as u32, out as u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.write_header().ok()?.write_image_data(&rgba).ok()?;
        Some((png, out as u32))
    }

    #[cfg(test)]
    #[test]
    fn icon_png_normalizes_small_and_high_dpi_sizes() {
        for (size, out, last) in [
            (16, 32, 15),
            (32, 32, 31),
            (48, 48, 47),
            (64, 64, 63),
            (72, 64, 70),
            (80, 64, 78),
            (96, 64, 94),
        ] {
            let mut color = Vec::with_capacity(size * size * 4);
            for y in 0..size {
                for x in 0..size {
                    color.extend_from_slice(&[x as u8, y as u8, 32, 128]);
                }
            }
            let (png, width) = encode_icon(&color, None, size).unwrap();
            assert_eq!(width, out);
            let mut reader = png::Decoder::new(std::io::Cursor::new(png))
                .read_info()
                .unwrap();
            let mut buf = vec![0; (out * out * 4) as usize];
            let info = reader.next_frame(&mut buf).unwrap();
            assert_eq!(info.width, out);
            assert_eq!(info.height, out);
            assert_eq!(info.color_type, png::ColorType::Rgba);
            let last = (last * 255 / 128) as u8;
            assert_eq!(&buf[..4], &[63, 0, 0, 128]);
            assert_eq!(&buf[buf.len() - 4..], &[63, last, last, 128]);
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use gtk::{
        IconLookupFlags, IconTheme,
        gdk_pixbuf::InterpType,
        gio::{self, prelude::FileExt},
        prelude::IconThemeExt,
    };
    use std::path::Path;

    pub(super) fn load(ext: &str, dir: bool, path: Option<&Path>) -> Option<(Vec<u8>, u32)> {
        if !gtk::is_initialized_main_thread() {
            return None;
        }
        let theme = IconTheme::default()?;
        let icon = if let Some(path) = path {
            gio::File::for_path(path)
                .query_info(
                    "standard::icon",
                    gio::FileQueryInfoFlags::NONE,
                    None::<&gio::Cancellable>,
                )
                .ok()?
                .icon()?
        } else if dir {
            gio::content_type_get_icon("inode/directory")
        } else {
            let (mime, _) = gio::content_type_guess(Some(format!("file.{ext}")), None);
            gio::content_type_get_icon(&mime)
        };
        let pixbuf = theme
            .lookup_by_gicon(&icon, 64, IconLookupFlags::FORCE_SIZE)?
            .load_icon()
            .ok()?;
        pixbuf
            .scale_simple(64, 64, InterpType::Bilinear)?
            .save_to_bufferv("png", &[])
            .ok()
            .map(|png| (png, 64))
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use objc2::AnyThread;
    use objc2_app_kit::{
        NSBitmapImageFileType, NSBitmapImageRep, NSCompositingOperation, NSDeviceRGBColorSpace,
        NSGraphicsContext, NSWorkspace,
    };
    use objc2_foundation::{NSDictionary, NSPoint, NSRect, NSSize, NSString};
    use objc2_uniform_type_identifiers::{UTType, UTTypeData, UTTypeFolder};
    use std::path::Path;

    pub(super) fn load(ext: &str, dir: bool, path: Option<&Path>) -> Option<(Vec<u8>, u32)> {
        let workspace = NSWorkspace::sharedWorkspace();
        let image = if let Some(path) = path {
            workspace.iconForFile(&NSString::from_str(path.to_str()?))
        } else {
            let ty = UTType::typeWithFilenameExtension(&NSString::from_str(ext));
            // AppKit の型定数はプロセス全体で有効。
            let ty = unsafe {
                if dir {
                    UTTypeFolder
                } else {
                    ty.as_deref().unwrap_or(UTTypeData)
                }
            };
            workspace.iconForContentType(ty)
        };
        // planes が null の場合、バッファは AppKit が確保・解放する。
        let rep = unsafe {
            NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
                NSBitmapImageRep::alloc(), std::ptr::null_mut(), 64, 64, 8, 4, true, false,
                NSDeviceRGBColorSpace, 256, 32,
            )?
        };
        let context = NSGraphicsContext::graphicsContextWithBitmapImageRep(&rep)?;
        NSGraphicsContext::saveGraphicsState_class();
        NSGraphicsContext::setCurrentContext(Some(&context));
        image.drawInRect_fromRect_operation_fraction(
            NSRect::new(NSPoint::new(0., 0.), NSSize::new(64., 64.)),
            NSRect::default(),
            NSCompositingOperation::Copy,
            1.,
        );
        NSGraphicsContext::restoreGraphicsState_class();
        // 空の辞書には型の異なるプロパティが混入しない。
        unsafe {
            rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new())
        }
        .map(|data| (data.to_vec(), 64))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn extensions_and_directories_share_icons() {
        let cache = Mutex::default();
        let calls = std::cell::Cell::new(0);
        for (name, dir) in [
            ("a.MD", false),
            ("//host/b.md", false),
            ("a.txt", true),
            ("b", true),
        ] {
            lookup(&cache, name, dir, Path::new("."), |_, _, path| {
                assert!(path.is_none());
                calls.set(calls.get() + 1);
                Some((vec![1], 64))
            })
            .unwrap();
        }
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn app_directory_uses_bundle_before_extension() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let bundle = root.path().join("Example.APP");
        std::fs::create_dir(&data).unwrap();
        std::fs::create_dir(&bundle).unwrap();
        let cache = Mutex::default();
        let load = |ext: &str, dir: bool, path: Option<&Path>| {
            assert_eq!(ext, "app");
            assert!(!dir);
            Some((vec![u8::from(path.is_some())], 64))
        };
        let remote = lookup(&cache, "Remote.app", true, &data, load).unwrap();
        let local = lookup(&cache, bundle.to_str().unwrap(), true, &data, load).unwrap();
        assert_ne!(local.data_base64, remote.data_base64);
    }

    #[test]
    fn denied_paths_use_extension_only() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let secret = data.join("secret.exe");
        std::fs::write(&secret, []).unwrap();
        let file = root.path().join("local.exe");
        std::fs::write(&file, []).unwrap();
        assert!(local_path(file.to_str().unwrap(), &data, "exe").is_some());
        for raw in [
            r"\\host\share\a.exe",
            r"\\?\C:\a.exe",
            "//host/a.exe",
            "C:/a:stream.exe",
            "C:/NUL.exe",
            secret.to_str().unwrap(),
        ] {
            lookup(&Mutex::default(), raw, false, &data, |ext, _, path| {
                assert_eq!(ext, "exe");
                assert!(path.is_none());
                Some((vec![1], 64))
            })
            .unwrap();
        }
    }

    #[test]
    fn evicts_least_recent_and_bounds_encoded_bytes() {
        let mut cache = Cache::default();
        for i in 0..256 {
            cache.insert(i.to_string(), (vec![1], 64)).unwrap();
        }
        cache.get("0").unwrap();
        cache.insert("new".into(), (vec![0; 49152], 64)).unwrap();
        assert!(cache.insert("large".into(), (vec![0; 49153], 64)).is_none());
        assert_eq!(cache.0.len(), 256);
        assert!(cache.get("1").is_none());
        assert!(cache.get("0").is_some());
    }

    #[cfg(windows)]
    #[test]
    fn native_png_has_transparent_and_visible_pixels() {
        for dir in [true, false] {
            let icon = lookup(
                &Mutex::default(),
                "sample.txt",
                dir,
                Path::new("."),
                platform::load,
            )
            .unwrap();
            assert!((32..=64).contains(&icon.width));
            assert_eq!(icon.width, icon.height);
            let png = STANDARD.decode(icon.data_base64).unwrap();
            let mut reader = png::Decoder::new(std::io::Cursor::new(png))
                .read_info()
                .unwrap();
            let mut buf = vec![0; (icon.width * icon.height * 4) as usize];
            let info = reader.next_frame(&mut buf).unwrap();
            assert_eq!(
                (info.width, info.height, info.color_type),
                (icon.width, icon.height, png::ColorType::Rgba)
            );
            assert!(buf.as_chunks::<4>().0.iter().any(|p| p[3] == 0));
            assert!(buf.as_chunks::<4>().0.iter().any(|p| p[3] != 0));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn no_gtk_on_test_thread() {
        assert!(platform::load("txt", false, None).is_none());
    }
}
