use super::{Mode, Outcome, PathBuf};
use std::cell::RefCell;
use std::sync::{Arc, Weak};
use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize,
};
use windows::Win32::UI::Shell::{
    Common::COMDLG_FILTERSPEC, FOS_DONTADDTORECENT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM,
    FOS_NOCHANGEDIR, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog,
    IShellItem, SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, KillTimer, SetForegroundWindow, SetTimer, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
};
use windows::core::{HRESULT, HSTRING, Result, w};

thread_local! {
    static ACTIVE: RefCell<Option<(IFileOpenDialog, Weak<()>)>> = const { RefCell::new(None) };
}

// The modal message loop runs this callback on the owning STA. Never send
// a COM interface across threads or close an unrelated foreground window.
unsafe extern "system" fn check_request(_: HWND, _: u32, _: usize, _: u32) {
    ACTIVE.with_borrow(|active| {
        if let Some((dialog, request)) = active
            && request.strong_count() == 0
        {
            let _ = unsafe { dialog.Close(HRESULT::from_win32(ERROR_CANCELLED.0)) };
        }
    });
}

pub(super) async fn show(mode: Mode, initial: Option<PathBuf>) -> Outcome {
    let request = Arc::new(());
    let weak = Arc::downgrade(&request);
    let (tx, rx) = tokio::sync::oneshot::channel();
    let _ = std::thread::Builder::new().spawn(move || {
        // This fresh thread owns all COM objects until before CoUninitialize.
        unsafe {
            if CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_err() {
                return;
            }
            let result = show_dialog(mode, initial, weak);
            CoUninitialize();
            let _ = tx.send(result.unwrap_or(Outcome::Unavailable));
        }
    });
    let result = rx.await;
    drop(request);
    result.unwrap_or(Outcome::Unavailable)
}

fn show_dialog(mode: Mode, initial: Option<PathBuf>, request: Weak<()>) -> Result<Outcome> {
    // All handles are local to this STA. The zero-size topmost tool window
    // owns the dialog even when the service was started without a console.
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        let options =
            FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST | FOS_NOCHANGEDIR | FOS_DONTADDTORECENT;
        match mode {
            Mode::Folder => dialog.SetOptions(options | FOS_PICKFOLDERS)?,
            Mode::App => {
                dialog.SetOptions(options | FOS_FILEMUSTEXIST)?;
                dialog.SetFileTypes(&[COMDLG_FILTERSPEC {
                    pszName: w!("*.exe"),
                    pszSpec: w!("*.exe"),
                }])?;
            }
        }
        if let Some(dir) = initial
            && let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(
                &HSTRING::from(dir.as_os_str()),
                None,
            )
        {
            let _ = dialog.SetFolder(&item);
        }
        if request.strong_count() == 0 {
            return Ok(Outcome::Cancelled);
        }
        let owner = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            w!("STATIC"),
            w!(""),
            WS_POPUP | WS_VISIBLE,
            0,
            0,
            0,
            0,
            None,
            None,
            None,
            None,
        )?;
        let timer = SetTimer(None, 0, 200, Some(check_request));
        if timer == 0 {
            let _ = DestroyWindow(owner);
            return Ok(Outcome::Unavailable);
        }
        ACTIVE.set(Some((dialog.clone(), request)));
        let _ = SetForegroundWindow(owner);
        let result = dialog.Show(Some(owner));
        ACTIVE.set(None);
        let _ = KillTimer(None, timer);
        let _ = DestroyWindow(owner);
        if let Err(error) = result {
            return if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
                Ok(Outcome::Cancelled)
            } else {
                Err(error)
            };
        }
        let path = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let text = path.to_string();
        CoTaskMemFree(Some(path.0.cast()));
        Ok(Outcome::Picked(PathBuf::from(text?)))
    }
}
