use std::path::Path;

use windows::{
    Win32::{
        Foundation::RPC_E_CHANGED_MODE,
        System::Com::{
            COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
        },
        UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
    },
    core::{HSTRING, w},
};

struct Com;

impl Drop for Com {
    fn drop(&mut self) {
        // 初期化に成功した同じスレッドで解放する。
        unsafe { CoUninitialize() }
    }
}

/// 検証済みのローカルファイルを Windows の関連付けで開く。
pub(crate) fn open_file(target: &Path) -> Result<(), String> {
    let status = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
    let _com = if status.is_ok() {
        Some(Com)
    } else if status == RPC_E_CHANGED_MODE {
        None
    } else {
        return Err(format!(
            "画像ビューア起動の COM 初期化に失敗しました: {status:?}"
        ));
    };

    let path = HSTRING::from(target.as_os_str());
    let result = unsafe { ShellExecuteW(None, w!("open"), &path, None, None, SW_SHOWNORMAL) };
    let code = result.0 as isize;
    if code > 32 {
        Ok(())
    } else {
        Err(format!(
            "画像ビューアの起動に失敗しました (ShellExecuteW: {code})"
        ))
    }
}
