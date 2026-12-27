//! ファイルマネージャーに貼り付けられる形式でローカルパスを渡す。

use std::path::Path;
use tauri::{State, Webview};

use crate::external_open::file_action_path;
use crate::state::AppRuntimeState;

#[tauri::command]
pub async fn desktop_copy_file_to_clipboard(
    webview: Webview,
    state: State<'_, AppRuntimeState>,
    workspace_id: String,
    session_id: Option<String>,
    path: String,
) -> Result<(), String> {
    let target = file_action_path(&webview, state.inner(), workspace_id, session_id, path).await?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    let owner = webview.clone();
    webview
        .run_on_main_thread(move || {
            let _ = tx.send(write_file(&owner, &target));
        })
        .map_err(|err| err.to_string())?;
    rx.await.map_err(|err| err.to_string())?
}

/// DROPFILES の固定長ヘッダーとダブル NUL 終端の UTF-16LE パスを生成する。
#[cfg(windows)]
pub fn encode_dropfiles(path: &Path) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;
    let mut bytes = vec![0; 20];
    bytes[0] = 20;
    bytes[16] = 1; // fWide
    bytes.extend(
        path.as_os_str()
            .encode_wide()
            .chain([0, 0])
            .flat_map(u16::to_le_bytes),
    );
    bytes
}

#[cfg(windows)]
fn write_file(owner: &Webview, path: &Path) -> Result<(), String> {
    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
    use windows::Win32::System::Ole::{CF_HDROP, DROPEFFECT_COPY};
    use windows::core::{Error, w};

    struct Clipboard;
    impl Drop for Clipboard {
        fn drop(&mut self) {
            // SAFETY: OpenClipboard に成功したスレッド上で一度だけ閉じる。
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    struct Block(HGLOBAL);
    impl Drop for Block {
        fn drop(&mut self) {
            // SAFETY: 所有権が OS に移っていないブロックだけを解放する。
            unsafe {
                let _ = GlobalFree(Some(self.0));
            }
        }
    }

    fn publish(format: u32, bytes: &[u8]) -> windows::core::Result<()> {
        // SAFETY: 確保サイズ内に書き込み、ロック解除後に所有権を移す。
        unsafe {
            let block = Block(GlobalAlloc(GMEM_MOVEABLE, bytes.len())?);
            let dest = GlobalLock(block.0);
            if dest.is_null() {
                return Err(Error::from_thread());
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), dest.cast(), bytes.len());
            // ロック数がゼロになる通常の解除でも戻り値は FALSE。
            let _ = GlobalUnlock(block.0);
            SetClipboardData(format, Some(HANDLE(block.0.0)))?;
            std::mem::forget(block);
        }
        Ok(())
    }

    let hwnd = owner.window().hwnd().map_err(|err| err.to_string())?;
    // SAFETY: 所有元のウィンドウが有効なメインスレッド内で操作を完結する。
    unsafe {
        let effect = RegisterClipboardFormatW(w!("Preferred DropEffect"));
        if effect == 0 {
            return Err(Error::from_thread().to_string());
        }
        OpenClipboard(Some(hwnd)).map_err(|err| err.to_string())?;
        let _clipboard = Clipboard;
        EmptyClipboard().map_err(|err| err.to_string())?;
        publish(CF_HDROP.0.into(), &encode_dropfiles(path)).map_err(|err| err.to_string())?;
        publish(effect, &DROPEFFECT_COPY.0.to_le_bytes()).map_err(|err| err.to_string())
    }
}

#[cfg(target_os = "macos")]
fn write_file(_: &Webview, path: &Path) -> Result<(), String> {
    use objc2::runtime::ProtocolObject;
    use objc2_app_kit::{NSPasteboard, NSPasteboardWriting};
    use objc2_foundation::{NSArray, NSString, NSURL};

    let name = NSString::from_str(path.to_str().ok_or("非 UTF-8 パスです")?);
    let url = NSURL::fileURLWithPath(&name);
    let item: &ProtocolObject<dyn NSPasteboardWriting> = ProtocolObject::from_ref(&*url);
    let items = NSArray::from_slice(&[item]);
    let board = NSPasteboard::generalPasteboard();
    board.clearContents();
    if !board.writeObjects(&items) {
        return Err("ファイルをコピーできませんでした".to_owned());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn write_file(_: &Webview, path: &Path) -> Result<(), String> {
    use gtk::{Clipboard, TargetEntry, TargetFlags};
    let uri = tauri::Url::from_file_path(path).map_err(|_| "ファイル URL に変換できません")?;
    let targets = [
        TargetEntry::new("x-special/gnome-copied-files", TargetFlags::empty(), 0),
        TargetEntry::new("text/uri-list", TargetFlags::empty(), 1),
    ];
    let clipboard = Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD);
    if !clipboard.set_with_data(&targets, move |_, data, info| {
        let payload = if info == 0 {
            format!("copy\n{uri}")
        } else {
            format!("{uri}\r\n")
        };
        data.set(&data.target(), 8, payload.as_bytes());
    }) {
        return Err("ファイルをコピーできませんでした".to_owned());
    }
    Ok(())
}
