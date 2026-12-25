//! The helper's UI thread: one message loop, one webview, no COM on the reader.
//!
//! The loop is intentionally boring. It drains queued commands, then blocks in
//! `GetMessageW`; a posted `WM_APP` wakes it for the next command and a timer
//! produces the liveness heartbeat. Nothing here polls, so an idle tab costs
//! nothing.

use std::sync::mpsc::{Receiver, Sender, SyncSender, TryRecvError, channel, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

use nyaterm_native_protocol::browser::{
    BrowserCommand, BrowserEvent, FrameError, PROTOCOL_VERSION, PhysicalRect, capability,
    read_frame,
};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, KillTimer, MSG, PostQuitMessage, PostThreadMessageW, SetTimer,
    TranslateMessage, WM_APP, WM_TIMER,
};

use crate::args::Args;
use crate::credentials::Credentials;
use crate::emitter::Emitter;
use crate::view::{View, ViewOptions};
use crate::window::Container;

/// Liveness timer. The supervisor kills a helper whose last event is older than
/// several of these, so a wedged webview process is replaced instead of leaving
/// a dead rectangle in the layout.
const HEARTBEAT_TIMER: usize = 1;
const SUSPENSION_TIMER: usize = 2;
const HEARTBEAT_INTERVAL_MS: u32 = 5_000;

/// How long the reader waits for the UI thread before giving up.
const READY_TIMEOUT: Duration = Duration::from_secs(10);

/// Default initial viewport, used until the application sends real bounds.
const FALLBACK_BOUNDS: PhysicalRect = PhysicalRect::new(0, 0, 1024, 720);

enum Outcome {
    Continue,
    Quit,
}

pub fn run(args: Args) -> i32 {
    let emitter = Emitter::new();
    let (command_tx, command_rx) = sync_channel(64);
    let (ready_tx, ready_rx) = channel::<u32>();

    let ui_emitter = emitter.clone();
    let ui_args = args.clone();
    let ui = thread::Builder::new()
        .name("nyaterm-browser-ui".to_string())
        .spawn(move || {
            let panic_emitter = ui_emitter.clone();
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                ui_thread(command_rx, ready_tx, ui_emitter, ui_args)
            }))
            .unwrap_or_else(|_| {
                panic_emitter.send(BrowserEvent::Fatal {
                    code: "panic".into(),
                    message: "Browser UI thread panicked".into(),
                });
                4
            })
        });
    let ui = match ui {
        Ok(handle) => handle,
        Err(error) => {
            eprintln!("nyaterm-browser-helper: cannot start the UI thread: {error}");
            return 4;
        }
    };

    match ready_rx.recv_timeout(READY_TIMEOUT) {
        Ok(thread_id) => {
            // Stdin may remain open after a fatal UI error. Keep its blocking
            // reader detached; the main thread joins the UI and process exit
            // closes the reader even when the parent sends no more commands.
            if thread::Builder::new()
                .name("nyaterm-browser-stdin".into())
                .spawn(move || read_commands(command_tx, thread_id))
                .is_err()
            {
                return 4;
            }
        }
        Err(_) => {
            eprintln!("nyaterm-browser-helper: the UI thread did not become ready");
            return 4;
        }
    }
    ui.join().unwrap_or(4)
}

fn ui_thread(
    commands: Receiver<BrowserCommand>,
    ready: Sender<u32>,
    emit: Emitter,
    args: Args,
) -> i32 {
    // COM has to be initialized on the thread that creates the controller, and
    // the process has to be DPI aware before any window exists, or every
    // rectangle is reported in a different coordinate space than GPUI's.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    let thread_id = unsafe { GetCurrentThreadId() };
    let mut session = Session::new(args, emit);
    // A message-only window guarantees the thread queue exists before the reader
    // can post to it, which removes a startup race between the first command and
    // `GetMessageW`.
    if let Err(message) = session.prepare() {
        session.emit.send(BrowserEvent::Fatal {
            code: "host_window".to_string(),
            message,
        });
        return 1;
    }
    let _ = ready.send(thread_id);
    session.pump(commands)
}

/// All mutable state, confined to the UI thread.
struct Session {
    args: Args,
    emit: Emitter,
    anchor: Option<Container>,
    container: Option<Container>,
    view: Option<View>,
    /// Credentials that arrived before the webview existed. The application
    /// sends them as soon as it knows them, which can be before `Initialize`.
    credentials: Credentials,
    rect: PhysicalRect,
    scale_milli: u32,
    visible: bool,
    suspension_timer: Option<Instant>,
}

impl Session {
    fn new(args: Args, emit: Emitter) -> Self {
        Self {
            args,
            emit,
            anchor: None,
            container: None,
            view: None,
            credentials: Credentials::default(),
            rect: FALLBACK_BOUNDS,
            scale_milli: 1000,
            visible: true,
            suspension_timer: None,
        }
    }

    fn prepare(&mut self) -> Result<(), String> {
        let anchor = Container::create_message_only()?;
        unsafe {
            SetTimer(
                Some(anchor.hwnd()),
                HEARTBEAT_TIMER,
                HEARTBEAT_INTERVAL_MS,
                None,
            );
        }
        self.anchor = Some(anchor);
        Ok(())
    }

    fn pump(&mut self, commands: Receiver<BrowserCommand>) -> i32 {
        loop {
            loop {
                match commands.try_recv() {
                    Ok(command) => {
                        if let Outcome::Quit = self.apply(command) {
                            self.close();
                            return 0;
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    // The application dropped its end: that is a shutdown.
                    Err(TryRecvError::Disconnected) => {
                        self.close();
                        return 0;
                    }
                }
            }
            self.drive_suspension();
            // A closed stdout means nobody will read another event; keeping the
            // process alive would just leak a browser.
            if self.emit.failed() {
                self.close();
                return 0;
            }
            let mut message = MSG::default();
            let result = unsafe { GetMessageW(&mut message, None, 0, 0) }.0;
            if result == 0 {
                break;
            }
            if result == -1 {
                eprintln!("nyaterm-browser-helper: the message loop failed");
                self.close();
                return 1;
            }
            if message.message == WM_TIMER && message.wParam.0 == HEARTBEAT_TIMER {
                self.emit.send(BrowserEvent::Heartbeat);
                continue;
            }
            if message.message == WM_TIMER && message.wParam.0 == SUSPENSION_TIMER {
                continue;
            }
            if message.message == WM_APP {
                continue;
            }
            unsafe {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        self.close();
        0
    }

    fn drive_suspension(&mut self) {
        if let Some(view) = self.view.as_mut() {
            view.drive_suspension();
        }
        let deadline = self.view.as_ref().and_then(View::suspension_deadline);
        if self.suspension_timer == deadline {
            return;
        }
        self.suspension_timer = deadline;
        if let Some(anchor) = &self.anchor {
            unsafe {
                let _ = KillTimer(Some(anchor.hwnd()), SUSPENSION_TIMER);
                if let Some(deadline) = deadline {
                    let delay = deadline.saturating_duration_since(std::time::Instant::now());
                    SetTimer(
                        Some(anchor.hwnd()),
                        SUSPENSION_TIMER,
                        delay.as_millis().clamp(1, u32::MAX as u128) as u32,
                        None,
                    );
                }
            }
        }
    }

    fn apply(&mut self, command: BrowserCommand) -> Outcome {
        match command {
            BrowserCommand::Initialize {
                protocol,
                url,
                origin_url,
                rect,
                scale_milli,
            } => self.initialize(protocol, url, origin_url, rect, scale_milli),
            BrowserCommand::TrustCertificate {
                origin,
                fingerprint,
            } => {
                if let Some(view) = self.view.as_mut() {
                    view.trust_certificate(origin, fingerprint);
                }
                Outcome::Continue
            }
            BrowserCommand::SetBounds { rect } => {
                self.rect = rect;
                if let Some(container) = self.container.as_ref() {
                    container.set_bounds(rect);
                }
                if let Some(view) = self.view.as_mut() {
                    view.apply_bounds(rect);
                }
                self.emit.send(BrowserEvent::BoundsApplied {
                    rect: rect.sanitized(),
                });
                Outcome::Continue
            }
            BrowserCommand::SetVisible { visible } => {
                self.visible = visible;
                if let Some(container) = self.container.as_ref() {
                    container.set_visible(visible);
                }
                if let Some(view) = self.view.as_mut() {
                    view.set_visible(visible);
                }
                Outcome::Continue
            }
            BrowserCommand::SetSuspended { suspended } => {
                if let Some(view) = self.view.as_mut() {
                    view.set_suspended(suspended);
                }
                Outcome::Continue
            }
            BrowserCommand::Navigate { url } => {
                self.report_navigation(&url);
                Outcome::Continue
            }
            BrowserCommand::Back => {
                if let Some(view) = self.view.as_ref() {
                    view.go_back();
                }
                Outcome::Continue
            }
            BrowserCommand::Forward => {
                if let Some(view) = self.view.as_ref() {
                    view.go_forward();
                }
                Outcome::Continue
            }
            BrowserCommand::Reload => {
                if let Some(view) = self.view.as_ref() {
                    view.reload();
                }
                Outcome::Continue
            }
            BrowserCommand::Stop => {
                if let Some(view) = self.view.as_ref() {
                    view.stop();
                }
                Outcome::Continue
            }
            BrowserCommand::SetZoom { factor } => {
                if let Some(view) = self.view.as_ref() {
                    view.set_zoom(factor);
                }
                Outcome::Continue
            }
            BrowserCommand::SetCredentials { username, password } => {
                self.credentials = Credentials { username, password };
                if let Some(view) = self.view.as_mut() {
                    view.set_credentials(self.credentials.clone());
                }
                Outcome::Continue
            }
            BrowserCommand::FillLogin {
                token,
                username,
                password,
                submit,
            } => {
                // The secret is wiped as soon as the engine has copied the
                // script it is spliced into.
                let username = zeroize::Zeroizing::new(username);
                let password = zeroize::Zeroizing::new(password);
                // An answer always goes back, because the application keeps its
                // control disabled until one arrives. A page that is not there
                // yet and a script the engine refused are the same failure from
                // the button's point of view.
                let filled = match self.view.as_ref() {
                    Some(view) => view.fill_login(token, &username, &password, submit, &self.emit),
                    None => Err("no view".to_string()),
                };
                if filled.is_err() {
                    self.emit.send(BrowserEvent::LoginFillFailed {
                        token,
                        code: "script_error".to_string(),
                    });
                }
                Outcome::Continue
            }
            BrowserCommand::Find {
                query,
                forward,
                match_case,
            } => {
                if let Some(view) = self.view.as_ref() {
                    // A failed script must not look like "no matches": report it
                    // as a page error so the toolbar can show the real reason.
                    if let Err(message) = view.find(&query, forward, match_case, &self.emit) {
                        self.emit.send(BrowserEvent::Fatal {
                            code: "find".to_string(),
                            message,
                        });
                    }
                }
                Outcome::Continue
            }
            BrowserCommand::FindStop => {
                if let Some(view) = self.view.as_ref() {
                    let _ = view.find_stop();
                }
                Outcome::Continue
            }
            BrowserCommand::Focus => {
                if let (Some(view), Some(container)) = (self.view.as_ref(), self.container.as_ref())
                {
                    view.focus(container.hwnd());
                }
                Outcome::Continue
            }
            BrowserCommand::Blur => {
                if let (Some(view), Some(container)) = (self.view.as_ref(), self.container.as_ref())
                {
                    view.blur(container.hwnd(), self.parent_window());
                }
                Outcome::Continue
            }
            BrowserCommand::SetAccelerators { keys } => {
                if let Some(view) = self.view.as_ref() {
                    view.set_accelerators(keys);
                }
                Outcome::Continue
            }
            BrowserCommand::Ping { seq } => {
                self.emit.send(BrowserEvent::Pong { seq });
                Outcome::Continue
            }
            BrowserCommand::Shutdown => Outcome::Quit,
        }
    }

    fn initialize(
        &mut self,
        protocol: u32,
        url: String,
        origin_url: String,
        rect: PhysicalRect,
        scale_milli: u32,
    ) -> Outcome {
        if protocol != PROTOCOL_VERSION {
            self.emit.send(BrowserEvent::Fatal {
                code: "protocol".to_string(),
                message: format!(
                    "the application speaks protocol {protocol}, this helper speaks {PROTOCOL_VERSION}"
                ),
            });
            return Outcome::Quit;
        }
        self.rect = rect;
        self.scale_milli = scale_milli;
        // A second Initialize is a re-open in the same helper: reuse the view
        // rather than stacking a second webview over the first.
        if let Some(view) = self.view.as_mut() {
            view.apply_bounds(rect);
            view.set_scale(scale_milli);
            view.set_visible(true);
            return self.report_navigation(&url);
        }
        let parent = self.parent_window();
        let container = match Container::create(parent, rect, &self.args.label) {
            Ok(container) => container,
            Err(message) => return self.fail("host_window", message),
        };
        let mut view = match View::create(
            container.hwnd(),
            ViewOptions {
                user_data: &self.args.user_data_dir,
                origin_url: &origin_url,
                proxy: self.args.proxy.as_deref(),
                devtools: self.args.devtools,
                allow_invalid_certificates: self.args.allow_invalid_certificates,
            },
            scale_milli,
            rect,
            &self.emit,
        ) {
            Ok(view) => view,
            Err(message) => {
                container.destroy();
                return self.fail("webview_init", message);
            }
        };
        let runtime = view.runtime().to_string();
        // The application may have resolved the connection's credentials before
        // this view existed; they have to be in place before the first page
        // load or the challenge arrives unanswered.
        if !self.credentials.username.is_empty() || !self.credentials.password.is_empty() {
            view.set_credentials(self.credentials.clone());
        }
        self.container = Some(container);
        self.view = Some(view);
        self.visible = true;
        self.emit.send(BrowserEvent::Ready {
            protocol: PROTOCOL_VERSION,
            runtime,
            scale_milli,
            // WebView2 already scopes exceptions to the presented certificate
            // and the saved origin, so the capability is the same one Linux
            // reports. The application only sends `Blur` to a host that
            // advertises FOCUS_RELEASE, because an older host fails on a
            // command it does not know.
            capabilities: vec![
                capability::CERTIFICATE_EXCEPTION.into(),
                capability::FOCUS_RELEASE.into(),
                capability::ACCELERATOR_POLICY.into(),
                capability::LOGIN_FILL.into(),
            ],
        });
        self.report_navigation(&url)
    }

    fn report_navigation(&self, url: &str) -> Outcome {
        match self.view.as_ref() {
            Some(view) => {
                if let Err(message) = view.navigate(url) {
                    // A refused navigation is reported as a failed load: the tab
                    // stays open so the user can edit the address and retry.
                    self.emit
                        .send(BrowserEvent::ActionBlocked { action: message });
                }
                Outcome::Continue
            }
            None => self.fail(
                "not_initialized",
                "a navigation arrived before the webview existed".to_string(),
            ),
        }
    }

    /// The application's window, taken from argv when the helper was spawned.
    fn parent_window(&self) -> HWND {
        HWND(std::ptr::with_exposed_provenance_mut(
            self.args.parent as usize,
        ))
    }

    fn fail(&self, code: &str, message: String) -> Outcome {
        self.emit.send(BrowserEvent::Fatal {
            code: code.to_string(),
            message,
        });
        Outcome::Quit
    }

    fn close(&mut self) {
        if let Some(mut view) = self.view.take() {
            view.close();
        }
        if let Some(container) = self.container.take() {
            container.destroy();
        }
        if let Some(anchor) = self.anchor.take() {
            anchor.destroy();
        }
        unsafe { PostQuitMessage(0) };
    }
}

/// Reads commands from the application until the channel closes.
fn read_commands(commands: SyncSender<BrowserCommand>, thread_id: u32) {
    let stdin = std::io::stdin();
    let mut reader = std::io::BufReader::new(stdin.lock());
    loop {
        match read_frame::<_, BrowserCommand>(&mut reader) {
            Ok(command) => {
                let quit = matches!(command, BrowserCommand::Shutdown);
                if commands.send(command).is_err() {
                    break;
                }
                kick(thread_id);
                if quit {
                    break;
                }
            }
            // The frame was consumed, so the stream is still aligned: a newer
            // application may send commands this build does not know.
            Err(FrameError::Json(error)) => {
                let _ = error;
                break;
            }
            Err(FrameError::EndOfStream | FrameError::Io(_) | FrameError::TooLong { .. }) => break,
        }
    }
    // End of stream is the crash-safe shutdown path: the application died and
    // its pipe closed, so this process has no owner left.
    let _ = commands.send(BrowserCommand::Shutdown);
    kick(thread_id);
}

fn kick(thread_id: u32) {
    unsafe {
        let _ = PostThreadMessageW(thread_id, WM_APP, WPARAM(0), LPARAM(0));
    }
}
