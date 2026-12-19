//! STA adapter. Completion callbacks enqueue small results, never re-enter View.
use crate::emitter::Emitter;
use crate::suspension::{Action, State};
use nyaterm_native_protocol::browser::BrowserEvent;
use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;
use webview2_com::Microsoft::Web::WebView2::Win32::{ICoreWebView2, ICoreWebView2_3};
use webview2_com::TrySuspendCompletedHandler;
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_APP};
use windows::core::{BOOL, Interface as _};

#[derive(Default)]
struct Mailbox {
    // At most one WebView2 suspend request can be outstanding.
    completion: Option<(u64, bool)>,
    expected: Option<u64>,
    activity: bool,
}

#[derive(Clone)]
pub(crate) struct ActivityHandle {
    mailbox: Weak<Mutex<Mailbox>>,
    thread: u32,
}

impl ActivityHandle {
    pub(crate) fn signal(&self) {
        if let Some(mailbox) = self.mailbox.upgrade() {
            mailbox.lock().unwrap_or_else(|e| e.into_inner()).activity = true;
            wake(self.thread);
        }
    }
}

pub(crate) struct Suspension {
    webview: Option<ICoreWebView2_3>,
    state: State,
    mailbox: Option<Arc<Mutex<Mailbox>>>,
    thread: u32,
    emit: Emitter,
    reported: Option<bool>,
}

impl Suspension {
    pub(crate) fn new(webview: &ICoreWebView2, emit: Emitter) -> Self {
        Self {
            webview: webview.cast().ok(),
            state: State::default(),
            mailbox: Some(Arc::new(Mutex::new(Mailbox::default()))),
            thread: unsafe { GetCurrentThreadId() },
            emit,
            reported: None,
        }
    }

    pub(crate) fn activity_handle(&self) -> ActivityHandle {
        ActivityHandle {
            mailbox: self
                .mailbox
                .as_ref()
                .map(Arc::downgrade)
                .unwrap_or_default(),
            thread: self.thread,
        }
    }

    pub(crate) fn desire(&mut self, suspended: bool) {
        if self.webview.is_some() {
            self.state.desire(suspended, Instant::now());
        }
        self.drive();
    }

    fn observe(&mut self) -> Option<bool> {
        let webview = self.webview.as_ref()?;
        let mut suspended = BOOL(0);
        unsafe { webview.IsSuspended(&mut suspended) }.ok()?;
        let suspended = suspended.as_bool();
        if self.reported != Some(suspended) {
            self.reported = Some(suspended);
            self.emit.send(BrowserEvent::Suspended { suspended });
        }
        Some(suspended)
    }

    pub(crate) fn drive(&mut self) {
        let Some(mailbox) = &self.mailbox else { return };
        let (completion, activity) = {
            let mut mailbox = mailbox.lock().unwrap_or_else(|e| e.into_inner());
            let completion = mailbox.completion.take();
            if completion.is_some() {
                mailbox.expected = None;
            }
            (completion, std::mem::take(&mut mailbox.activity))
        };
        let now = Instant::now();
        if activity && self.webview.is_some() {
            self.state.activity(now);
        }
        if let Some((token, succeeded)) = completion {
            let actual = self.observe();
            // Even a successful HRESULT/isSuccessful is only a request result;
            // IsSuspended is the source of truth. Failures may still race a
            // successful runtime transition, so query in both cases.
            if !succeeded && actual != Some(true) {
                eprintln!("browser suspension was not accepted; retry policy applies");
            }
            self.state.completed(token, actual, now);
        }
        while let Some(action) = self.state.next(now) {
            match action {
                Action::Resume => {
                    if let Some(webview) = &self.webview {
                        let _ = unsafe { webview.Resume() };
                    }
                    self.observe();
                }
                Action::Inspect => {
                    self.observe();
                }
                Action::Suspend(token) => {
                    let Some(webview) = self.webview.as_ref() else {
                        break;
                    };
                    let weak = self
                        .mailbox
                        .as_ref()
                        .map(Arc::downgrade)
                        .unwrap_or_default();
                    let thread = self.thread;
                    if let Some(mailbox) = &self.mailbox {
                        mailbox.lock().unwrap_or_else(|e| e.into_inner()).expected = Some(token);
                    }
                    let handler =
                        TrySuspendCompletedHandler::create(Box::new(move |error, successful| {
                            if let Some(mailbox) = weak.upgrade() {
                                let mut mailbox = mailbox.lock().unwrap_or_else(|e| e.into_inner());
                                if mailbox.expected == Some(token) {
                                    mailbox.completion = Some((token, error.is_ok() && successful));
                                    drop(mailbox);
                                    wake(thread);
                                }
                            }
                            Ok(())
                        }));
                    // No mailbox lock or state borrow may cross COM: a runtime
                    // may complete synchronously or dispatch nested messages.
                    if unsafe { webview.TrySuspend(&handler) }.is_err() {
                        if let Some(mailbox) = &self.mailbox {
                            let mut mailbox = mailbox.lock().unwrap_or_else(|e| e.into_inner());
                            mailbox.expected = None;
                            mailbox.completion = None;
                        }
                        let actual = self.observe();
                        self.state.completed(token, actual, now);
                    }
                }
            }
        }
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.state.deadline()
    }

    pub(crate) fn close(&mut self) {
        self.state.close();
        self.mailbox = None;
        self.webview = None;
    }
}

fn wake(thread: u32) {
    unsafe {
        let _ = PostThreadMessageW(thread, WM_APP, WPARAM(0), LPARAM(0));
    }
}
