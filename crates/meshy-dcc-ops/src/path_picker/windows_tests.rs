//! Run alone in a disposable desktop session. These tests open real windows.
use super::{Mode, Outcome, PICKER, pick};
use std::time::{Duration, Instant};
use tokio::time::{sleep, timeout};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, WAIT_OBJECT_0, WPARAM};
use windows::Win32::System::Threading::{OpenThread, THREAD_SYNCHRONIZE, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowThreadProcessId, IDCANCEL, IsWindow, IsWindowVisible,
    MB_ICONERROR, MB_OKCANCEL, MessageBoxW, PostMessageW, WM_CLOSE,
};
use windows::core::{BOOL, w};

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

async fn wait_for_dialogs(count: usize) -> Vec<HWND> {
    timeout(Duration::from_secs(15), async {
        loop {
            let visible = dialogs();
            if visible.len() >= count {
                assert_eq!(visible.len(), count);
                return visible;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("native dialog did not appear")
}

#[tokio::test]
#[ignore = "opens native file dialogs on the Windows desktop"]
async fn cancelling_closes_native_picker_before_reopening() {
    let temp = tempfile::tempdir().unwrap();
    let _env = meshy_dcc_test_utils::EnvVarsGuard::set(&[(
        "MESHY_DCC_DATA_DIR",
        Some(temp.path().to_str().unwrap()),
    )]);
    enum End {
        Disconnect,
        Timeout,
        NestedPrompt,
        UserCancel,
    }
    for (mode, end) in [
        (Mode::Folder, End::Disconnect),
        (Mode::App, End::Timeout),
        (Mode::Folder, End::NestedPrompt),
        (Mode::Folder, End::UserCancel),
    ] {
        let mut request = Box::pin(pick("godot".into(), mode, Some(temp.path().into())));
        let hwnd = tokio::select! {
            _ = &mut request => panic!("picker returned without a visible dialog"),
            visible = wait_for_dialogs(1) => visible[0],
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
        let child = if matches!(end, End::NestedPrompt) {
            let parent = hwnd.0 as isize;
            let child = std::thread::spawn(move || unsafe {
                MessageBoxW(
                    Some(HWND(parent as _)),
                    w!("Could not create folder"),
                    w!("Test folder"),
                    MB_OKCANCEL | MB_ICONERROR,
                )
            });
            let visible = wait_for_dialogs(2).await;
            assert!(visible.contains(&hwnd));
            eprintln!("Owned error prompt is visible");
            Some(child)
        } else {
            None
        };
        if matches!(end, End::Timeout) {
            assert!(
                timeout(Duration::from_millis(50), &mut request)
                    .await
                    .is_err()
            );
        }
        let start = Instant::now();
        if matches!(end, End::UserCancel) {
            unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)).unwrap() };
            assert!(matches!(
                timeout(Duration::from_secs(2), &mut request).await,
                Ok(Outcome::Cancelled)
            ));
            eprintln!("Closing the dialog returned cancellation");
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
            while unsafe { WaitForSingleObject(thread, 0) } != WAIT_OBJECT_0
                || child.as_ref().is_some_and(|child| !child.is_finished())
            {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("dialog or STA outlived cancellation");
        unsafe { CloseHandle(thread).unwrap() };
        if let Some(child) = child {
            assert_eq!(child.join().unwrap(), IDCANCEL);
        }
        assert!(dialogs().is_empty());
        assert!(!temp.path().join("ui-prefs.json").exists());
        eprintln!(
            "Dialog destroyed, lock available and STA exited in {:?}",
            start.elapsed()
        );
    }
}
