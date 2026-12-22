//! Run alone in a disposable desktop session. These tests open real windows.
use super::{Mode, Outcome, PICKER, pick};
use std::time::Duration;
use tokio::time::{sleep, timeout};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{OpenThread, THREAD_SYNCHRONIZE, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowThreadProcessId, IsWindow, IsWindowVisible,
};
use windows::core::BOOL;

fn dialogs() -> Vec<HWND> {
    unsafe extern "system" fn collect(hwnd: HWND, data: LPARAM) -> BOOL {
        let mut pid = 0;
        let mut class = [0u16; 32];
        // EnumWindows calls this synchronously with our live vector.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == std::process::id() && IsWindowVisible(hwnd).as_bool() {
                let len = GetClassNameW(hwnd, &mut class) as usize;
                if String::from_utf16_lossy(&class[..len]) == "#32770" {
                    (*(data.0 as *mut Vec<HWND>)).push(hwnd);
                }
            }
        }
        BOOL(1)
    }

    let mut found = Vec::new();
    unsafe {
        EnumWindows(
            Some(collect),
            LPARAM(std::ptr::from_mut(&mut found) as isize),
        )
        .unwrap()
    };
    found
}

#[tokio::test]
#[ignore = "opens native file dialogs on the Windows desktop"]
async fn cancelling_closes_native_picker_before_reopening() {
    let temp = tempfile::tempdir().unwrap();
    let _env = meshy_dcc_test_utils::EnvVarsGuard::set(&[(
        "MESHY_DCC_DATA_DIR",
        Some(temp.path().to_str().unwrap()),
    )]);
    for mode in [Mode::Folder, Mode::App] {
        let mut request = Box::pin(pick("godot".into(), mode, Some(temp.path().into())));
        let hwnd = tokio::select! {
            _ = &mut request => panic!("picker returned without a visible dialog"),
            result = timeout(Duration::from_secs(15), async {
                loop {
                    let visible = dialogs();
                    if !visible.is_empty() {
                        assert_eq!(visible.len(), 1);
                        break visible[0];
                    }
                    sleep(Duration::from_millis(20)).await;
                }
            }) => result.expect("native dialog did not appear"),
        };
        let thread = unsafe {
            OpenThread(
                THREAD_SYNCHRONIZE,
                false,
                GetWindowThreadProcessId(hwnd, None),
            )
            .unwrap()
        };
        assert!(matches!(
            pick("godot".into(), mode, None).await,
            Outcome::Busy
        ));
        eprintln!("Native dialog is visible and rejects a second request");
        if matches!(mode, Mode::App) {
            assert!(
                timeout(Duration::from_millis(50), &mut request)
                    .await
                    .is_err()
            );
        }
        drop(request);
        timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(_guard) = PICKER.try_lock() {
                    assert!(
                        !unsafe { IsWindow(Some(hwnd)) }.as_bool(),
                        "lock released with a live dialog"
                    );
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
            while unsafe { WaitForSingleObject(thread, 0) } != WAIT_OBJECT_0 {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("dialog or STA outlived cancellation");
        unsafe { CloseHandle(thread).unwrap() };
        assert!(dialogs().is_empty());
        eprintln!("Dialog destroyed, lock available and STA exited");
    }
}
