//! Focus arbitration: a page that owns the keyboard hands it back.
//!
//! A webview is a real native child window, so `Focus` moves the platform
//! keyboard focus out of the application's window and into the page. Hiding the
//! view afterwards does not move it back: the application then receives no key
//! events at all, which is the "terminal stopped accepting input" bug this test
//! guards. `Blur` is the host's half of the fix, and the only way to prove it is
//! against real windows: a unit test cannot observe a platform focus move.
//!
//! The parent window is this test's own, not NyaTerm's, so the process boundary
//! the release has to cross is the same one the application crosses.
//!
//! It needs a desktop session and the WebView2 Evergreen runtime. When the test
//! window cannot be made foreground — a headless or locked session — the focus
//! assertions are skipped with a notice instead of failing on a permission the
//! test cannot obtain.

#![cfg(windows)]

mod support;

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use nyaterm_native_protocol::browser::{
    Accelerator, BrowserCommand, BrowserEvent, PROTOCOL_VERSION, PhysicalRect, capability, modifier,
};
use support::Helper as BrowserHelper;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::GetFocus;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowExW, GetMessageW,
    IsWindowVisible, PostMessageW, PostQuitMessage, RegisterClassW, SW_SHOW, SetForegroundWindow,
    ShowWindow, TranslateMessage, WM_APP, WM_DESTROY, WNDCLASSW, WS_OVERLAPPEDWINDOW,
};
use windows::core::{HSTRING, w};

/// Posted to the window thread to ask what its input queue is focused on.
const ASK_FOCUS: u32 = WM_APP + 1;
/// The answer, as a raw `HWND` value; `0` means "another thread has the focus".
static FOCUS_REPORT: AtomicIsize = AtomicIsize::new(0);
static FOCUS_ANSWERED: AtomicBool = AtomicBool::new(false);

/// A plain application window, pumped on its own thread like a real one.
struct TestWindow {
    hwnd: HWND,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl TestWindow {
    fn open() -> Self {
        let (ready, created) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let thread = thread::spawn(move || unsafe {
            let module = GetModuleHandleW(None).expect("module handle");
            let instance = HINSTANCE(module.0);
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                lpszClassName: w!("NyaTermBrowserFocusTest"),
                ..Default::default()
            };
            assert_ne!(RegisterClassW(&class), 0, "register the test window class");
            let hwnd = CreateWindowExW(
                Default::default(),
                w!("NyaTermBrowserFocusTest"),
                &HSTRING::from("NyaTerm browser focus test"),
                WS_OVERLAPPEDWINDOW,
                40,
                40,
                900,
                700,
                None,
                None,
                Some(instance),
                None,
            )
            .expect("create the application window");
            let _ = ShowWindow(hwnd, SW_SHOW);
            ready.send(hwnd.0 as isize).expect("report the window");

            let mut message = Default::default();
            while !stopping.load(Ordering::Acquire) {
                let result = GetMessageW(&mut message, None, 0, 0);
                if !result.as_bool() {
                    break;
                }
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            let _ = DestroyWindow(hwnd);
        });
        let raw = created.recv().expect("the window thread must start");
        Self {
            hwnd: HWND(raw as *mut core::ffi::c_void),
            stop,
            thread: Some(thread),
        }
    }

    /// Asks the window's own thread what its input queue has focused.
    fn focus(&self) -> isize {
        FOCUS_ANSWERED.store(false, Ordering::Release);
        FOCUS_REPORT.store(0, Ordering::Release);
        unsafe {
            let _ = PostMessageW(Some(self.hwnd), ASK_FOCUS, WPARAM(0), LPARAM(0));
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if FOCUS_ANSWERED.load(Ordering::Acquire) {
                return FOCUS_REPORT.load(Ordering::Acquire);
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("the window thread never reported its focus");
    }

    fn raw(&self) -> isize {
        self.hwnd.0 as isize
    }
}

impl Drop for TestWindow {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        unsafe {
            let _ = PostMessageW(Some(self.hwnd), WM_DESTROY, WPARAM(0), LPARAM(0));
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        ASK_FOCUS => {
            // `GetFocus` answers for the calling thread's queue, which is exactly
            // the question: another thread owning the focus reports zero.
            let focus = unsafe { GetFocus() };
            FOCUS_REPORT.store(focus.0 as isize, Ordering::Release);
            FOCUS_ANSWERED.store(true, Ordering::Release);
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}

fn spawn_helper(parent: isize) -> BrowserHelper {
    BrowserHelper::spawn_parent(
        Path::new(env!("CARGO_BIN_EXE_nyaterm-browser-helper")),
        "focus",
        parent as u64,
    )
}

/// Waits for one event without treating an unreachable page as a failure: this
/// probe navigates to a closed loopback port on purpose.
fn wait_for(
    helper: &mut BrowserHelper,
    timeout: Duration,
    predicate: impl Fn(&BrowserEvent) -> bool,
) -> Option<BrowserEvent> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        for event in helper.drain_events() {
            if let BrowserEvent::Fatal { code, message } = &event {
                panic!("the helper refused to start a webview: {code}: {message}");
            }
            if predicate(&event) {
                return Some(event);
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    None
}

#[test]
fn a_focused_page_hands_the_keyboard_back_when_the_tab_goes_away() {
    let window = TestWindow::open();
    let mut helper = spawn_helper(window.raw());
    // A closed port keeps the probe offline; the view still exists and takes
    // focus, which is all this test needs.
    let url = "http://127.0.0.1:9/".to_string();
    helper
        .send(BrowserCommand::Initialize {
            protocol: PROTOCOL_VERSION,
            origin_url: url.clone(),
            url,
            rect: PhysicalRect::new(0, 0, 800, 600),
            scale_milli: 1000,
        })
        .expect("send Initialize");

    let ready = wait_for(&mut helper, Duration::from_secs(45), |event| {
        matches!(event, BrowserEvent::Ready { .. })
    })
    .expect("no Ready event; is the WebView2 runtime installed?");
    let BrowserEvent::Ready { capabilities, .. } = ready else {
        unreachable!("the predicate matched Ready");
    };
    assert!(
        capabilities
            .iter()
            .any(|name| name == capability::FOCUS_RELEASE),
        "the application only releases focus on a host that advertises it: {capabilities:?}"
    );
    assert!(
        capabilities
            .iter()
            .any(|name| name == capability::ACCELERATOR_POLICY),
        "a host that forwards shortcuts must say so: {capabilities:?}"
    );

    let child = unsafe { FindWindowExW(Some(window.hwnd), None, w!("NyaTermBrowserHost"), None) }
        .expect("embedded window");
    assert!(!unsafe { IsWindowVisible(child) }.as_bool());
    helper
        .send(BrowserCommand::SetVisible { visible: true })
        .unwrap();
    helper.send(BrowserCommand::Ping { seq: 1 }).unwrap();
    wait_for(&mut helper, Duration::from_secs(5), |event| {
        matches!(event, BrowserEvent::Pong { seq: 1 })
    })
    .expect("show the page before focusing it");
    assert!(unsafe { IsWindowVisible(child) }.as_bool());

    // The policy command must be accepted by the running host.
    helper
        .send(BrowserCommand::SetAccelerators {
            keys: vec![Accelerator {
                key: 0x09,
                modifiers: modifier::CTRL,
            }],
        })
        .expect("send SetAccelerators");

    let foreground = unsafe { SetForegroundWindow(window.hwnd) }.as_bool();
    let focused_before = window.focus();

    helper.send(BrowserCommand::Focus).expect("focus the page");
    // The page takes the keyboard asynchronously, once WebView2 moves its own
    // child window in.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut page_focused = false;
    while Instant::now() < deadline {
        // A window whose thread does not own the focus reports zero; that is how
        // this thread sees the page holding the keyboard.
        if window.focus() != window.raw() {
            page_focused = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }

    // This is the release the application sends when the user switches away.
    helper
        .send(BrowserCommand::Blur)
        .expect("release the focus");
    thread::sleep(Duration::from_millis(200));
    let focused_after = window.focus();

    // A `Ping` proves the helper survived both commands: an unknown command is
    // fatal, so this is also the regression test for the capability gate.
    helper
        .send(BrowserCommand::Ping { seq: 7 })
        .expect("ping the helper");
    assert!(
        wait_for(&mut helper, Duration::from_secs(10), |event| matches!(
            event,
            BrowserEvent::Pong { seq: 7 }
        ))
        .is_some(),
        "the helper must stay responsive after Focus, Blur and SetAccelerators"
    );

    helper.shutdown();

    eprintln!(
        "foreground {foreground}; focus before {focused_before:#x}, parent {:#x}, \
         page focused {page_focused}, after {focused_after:#x}",
        window.raw()
    );

    if !foreground {
        // The session refused to activate the test window, so whether the page
        // ever held the keyboard cannot be observed from here. The release
        // itself still has to move the focus into this window's queue.
        eprintln!(
            "the session refused SetForegroundWindow; asserting only the release \
             (before {focused_before:#x}, parent {:#x}, page focused {page_focused}, after {focused_after:#x})",
            window.raw()
        );
        assert_eq!(
            focused_after,
            window.raw(),
            "Blur must hand the keyboard to the application window"
        );
        return;
    }
    assert_eq!(
        focused_before,
        window.raw(),
        "the test window must start with the keyboard"
    );
    assert!(
        page_focused,
        "Focus must move the keyboard out of the application window"
    );
    assert_eq!(
        focused_after,
        window.raw(),
        "Blur must hand the keyboard back to the application window"
    );
}
