use super::{Mode, Outcome, PathBuf, Permit};
use std::sync::mpsc;
use std::time::Duration;
use tokio::sync::oneshot;
use windows::Win32::Foundation::{ERROR_CANCELLED, HWND, LPARAM, WPARAM};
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
    CreateWindowExW, DestroyWindow, EnumWindows, GA_ROOTOWNER, GWL_STYLE, GetAncestor,
    GetWindowLongW, GetWindowThreadProcessId, IsWindowVisible, PostMessageW, SetForegroundWindow,
    WM_CLOSE, WS_DISABLED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
};
use windows::core::{BOOL, HRESULT, HSTRING, Result, w};

// Close the enabled leaf first. The next pass reaches its parent once the
// nested modal loop unwinds. Never target the owner itself or another app.
unsafe extern "system" fn close_popup(hwnd: HWND, owner: LPARAM) -> BOOL {
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == std::process::id()
            && hwnd.0 as isize != owner.0
            && IsWindowVisible(hwnd).as_bool()
            && GetWindowLongW(hwnd, GWL_STYLE) as u32 & WS_DISABLED.0 == 0
            && GetAncestor(hwnd, GA_ROOTOWNER).0 as isize == owner.0
        {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
    BOOL(1)
}

pub(super) async fn show(mode: Mode, initial: Option<PathBuf>, permit: Permit) -> Outcome {
    let (tx, rx) = oneshot::channel();
    let _ = std::thread::Builder::new().spawn(move || {
        // Keep the reservation through Show and COM teardown even if the
        // receiver disappears. A hung window stays busy until closed or the
        // gateway is restarted. Never terminate a thread inside the shell.
        unsafe {
            if CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_err() {
                return;
            }
            let result = show_dialog(mode, initial, &tx);
            CoUninitialize();
            drop(permit);
            let _ = tx.send(result.unwrap_or(Outcome::Unavailable));
        }
    });
    rx.await.unwrap_or(Outcome::Unavailable)
}

fn show_dialog(
    mode: Mode,
    initial: Option<PathBuf>,
    request: &oneshot::Sender<Outcome>,
) -> Result<Outcome> {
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
        if request.is_closed() {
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
        // A modal shell loop need not dispatch thread timers. Watch the
        // request independently, without sharing COM objects or depending
        // on the gateway runtime. Join before destroying the owner HWND.
        let result = std::thread::scope(|scope| {
            let root = LPARAM(owner.0 as isize);
            let (done, stopped) = mpsc::channel::<()>();
            std::thread::Builder::new()
                .spawn_scoped(scope, move || {
                    while let Err(mpsc::RecvTimeoutError::Timeout) =
                        stopped.recv_timeout(Duration::from_millis(75))
                    {
                        if request.is_closed() {
                            let _ = EnumWindows(Some(close_popup), root);
                        }
                    }
                })
                .ok()?;
            let _ = SetForegroundWindow(owner);
            let result = dialog.Show(Some(owner));
            drop(done);
            Some(result)
        });
        let _ = DestroyWindow(owner);
        let Some(result) = result else {
            return Ok(Outcome::Unavailable);
        };
        if request.is_closed() {
            return Ok(Outcome::Cancelled);
        }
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
