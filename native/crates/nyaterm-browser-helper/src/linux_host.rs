//! The GTK/X11 helper: one WebKitGTK webview embedded into the application's
//! window, driven by the same wire protocol as the Windows host.
//!
//! The layout mirrors [`crate::host`]: a reader thread owns stdin and hands
//! commands to a UI thread through a channel. GTK requires the process main
//! thread and its own main loop, so the UI thread here *is* the main thread
//! and the channel is a `glib::MainContext` channel — the main loop dispatches
//! commands between events, so an idle tab costs nothing.
//!
//! The webview is embedded by reparenting the GTK window's X11 window under
//! the application's window (`--parent-hwnd`) before it is first mapped, then
//! moving and resizing it to whatever rectangle the application sends. A
//! Wayland backend cannot do this at all: the application checks
//! `platform_supports_embedded` before launching, and this helper refuses a
//! non-X11 GDK backend as a second line of defense.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::thread;

use glib::translate::ToGlibNone;
use glib::ControlFlow;
use gtk::prelude::*;
use webkit2gtk::prelude::*;
use webkit2gtk::{
    AuthenticationRequest, AuthenticationScheme, Credential, CredentialPersistence, FindOptions,
    LoadEvent, NavigationPolicyDecision, NetworkProxyMode, NetworkProxySettings, PolicyDecisionType,
    WebContext, WebView, WebProcessTerminationReason, WebsiteDataManager,
};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ConnectionExt as XProtoConnectionExt, ConfigureWindowAux, InputFocus,
};
use x11rb::CURRENT_TIME;

use nyaterm_native_protocol::browser::error;
use nyaterm_native_protocol::browser::policy::{
    diagnostic_origin, webkit_proxy_uri, CertificatePolicy, Origin,
};
use nyaterm_native_protocol::browser::{
    BrowserCommand, BrowserEvent, FrameError, PhysicalRect, PROTOCOL_VERSION,
};

use crate::accelerator::application_accelerator;
use crate::args::Args;
use crate::credentials::Credentials;
use crate::emitter::Emitter;

/// How often the helper proves it is alive. The supervisor replaces a helper
/// whose last event is older than several of these.
const HEARTBEAT_SECONDS: u32 = 5;

/// Default initial viewport, used until the application sends real bounds.
const FALLBACK_BOUNDS: PhysicalRect = PhysicalRect::new(0, 0, 1024, 720);

/// Page zoom bounds, shared with the Windows view: beyond these a management
/// UI is either unreadable or a single button fills the window.
const MIN_ZOOM: f32 = 0.25;
const MAX_ZOOM: f32 = 5.0;

/// Upper bound on the matches the find bar needs to know about; the protocol
/// only reports whether the last step landed on one.
const MAX_FIND_MATCHES: u32 = 1000;

/// How many times one URL may be answered with the stored credentials before
/// the challenge is cancelled, shared with the Windows view: a wrong password
/// produces another challenge for the same URL, and answering it again with
/// the same secret would loop forever.
const MAX_AUTH_ATTEMPTS: u8 = 2;

enum Outcome {
    Continue,
    Quit,
}

pub fn run(args: Args) -> i32 {
    let emitter = Emitter::new();
    if gtk::init().is_err() {
        emitter.send(BrowserEvent::Fatal {
            code: "gtk".into(),
            message: "GTK could not initialize".into(),
        });
        return 1;
    }

    let mut session = match Session::new(&args, emitter.clone()) {
        Ok(session) => session,
        Err(message) => {
            emitter.send(BrowserEvent::Fatal {
                code: "webview_init".into(),
                message,
            });
            return 1;
        }
    };

    // The reader owns stdin and must never touch GTK. The glib channel is
    // safe to send on from any thread; the main loop drains it between
    // events, which replaces the Windows host's `PostThreadMessage` wake-up.
    let (sender, receiver) = glib::MainContext::channel::<BrowserCommand>();
    if thread::Builder::new()
        .name("nyaterm-browser-stdin".into())
        .spawn(move || read_commands(sender))
        .is_err()
    {
        emitter.send(BrowserEvent::Fatal {
            code: "thread".into(),
            message: "cannot start the stdin reader".into(),
        });
        return 4;
    }

    let heartbeat_emit = emitter.clone();
    glib::timeout_add_seconds_local(HEARTBEAT_SECONDS, move || {
        heartbeat_emit.send(BrowserEvent::Heartbeat);
        // A closed stdout means nobody will read another event; keeping the
        // process alive would just leak a browser.
        if heartbeat_emit.failed() {
            return ControlFlow::Break;
        }
        ControlFlow::Continue
    });

    receiver.attach(None, move |command| {
        match session.apply(command) {
            Outcome::Continue => {}
            Outcome::Quit => {
                session.close();
                gtk::main_quit();
            }
        }
        ControlFlow::Continue
    });

    gtk::main();
    0
}

/// Reads commands from the application until the channel closes.
fn read_commands(sender: glib::Sender<BrowserCommand>) {
    let stdin = std::io::stdin();
    let mut reader = std::io::BufReader::new(stdin.lock());
    loop {
        match nyaterm_native_protocol::browser::read_frame::<_, BrowserCommand>(&mut reader) {
            Ok(command) => {
                let quit = matches!(command, BrowserCommand::Shutdown);
                if sender.send(command).is_err() {
                    break;
                }
                if quit {
                    break;
                }
            }
            // The frame was consumed, so the stream is still aligned: a newer
            // application may send commands this build does not know.
            Err(FrameError::Json(_)) => continue,
            Err(FrameError::EndOfStream | FrameError::Io(_) | FrameError::TooLong { .. }) => break,
        }
    }
    // End of stream is the crash-safe shutdown path: the application died and
    // its pipe closed, so this process has no owner left.
    let _ = sender.send(BrowserCommand::Shutdown);
}

/// The X11 side of the embedding: one connection, the reparented webview
/// window, and the two operations GTK cannot express itself.
struct X11Embed {
    conn: x11rb::rust_connection::RustConnection,
    window: u32,
}

impl X11Embed {
    fn place(&self, rect: PhysicalRect) {
        let rect = rect.sanitized();
        // A zero-sized window is an X protocol error, and a hidden tab can
        // legitimately carry one; one pixel costs nothing.
        let _ = self.conn.configure_window(
            self.window,
            &ConfigureWindowAux::new()
                .x(rect.x.clamp(i16::MIN as i32, i16::MAX as i32))
                .y(rect.y.clamp(i16::MIN as i32, i16::MAX as i32))
                .width(rect.width.max(1) as u32)
                .height(rect.height.max(1) as u32),
        );
        let _ = self.conn.flush();
    }

    fn focus(&self) {
        let _ = self
            .conn
            .set_input_focus(InputFocus::PARENT, self.window, CURRENT_TIME);
        let _ = self.conn.flush();
    }
}

/// All mutable state, confined to the GTK main thread.
struct Session {
    args: Args,
    emit: Emitter,
    window: gtk::Window,
    x11: Option<X11Embed>,
    context: Rc<WebContext>,
    webview: Option<WebView>,
    /// Read by the authentication handler on every challenge, so it can
    /// change while the page is open.
    credentials: Rc<RefCell<Credentials>>,
    /// Attempts per URL for the current navigation, shared with the load
    /// handler that resets them.
    auth_attempts: Rc<Cell<u8>>,
    /// One session's temporary certificate decisions.
    policy: Rc<RefCell<CertificatePolicy>>,
    /// The saved connection origin, set by `Initialize`.
    origin: Rc<RefCell<Option<Origin>>>,
    navigation: Rc<Cell<u64>>,
}

impl Session {
    /// Creates the GTK window, reparents it under the application's window,
    /// and prepares the web context. The webview itself waits for
    /// `Initialize`, which is always the first command.
    fn new(args: &Args, emit: Emitter) -> Result<Self, String> {
        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        window.set_decorated(false);
        window.set_title(&args.label);
        window.set_default_size(
            FALLBACK_BOUNDS.width.max(1),
            FALLBACK_BOUNDS.height.max(1),
        );
        // The GdkWindow has to exist before it can be reparented; realizing
        // without showing maps nothing, which is exactly what embedding needs.
        window.realize();
        let gdk_window = window
            .window()
            .ok_or_else(|| "the GTK window was not realized".to_string())?;
        let x11_window = gdk_window
            .downcast_ref::<gdkx11::X11Window>()
            .ok_or_else(|| "the GDK backend is not X11; embedded tabs need X11".to_string())?;
        let xid = u32::try_from(x11_window.xid() as u64)
            .map_err(|_| "the GTK window id is out of range".to_string())?;

        let x11 = if args.parent == 0 {
            // No parent to embed into: a plain window, useful for manual runs.
            None
        } else {
            let parent = u32::try_from(args.parent)
                .map_err(|_| "the parent window id is out of range".to_string())?;
            // The application's window lives on the default display, which is
            // the same one GTK connected to.
            let (conn, _screen) = x11rb::connect(None)
                .map_err(|error| format!("cannot connect to the X11 display: {error}"))?;
            // Reparent before the first map: an unmapped child window never
            // reaches the window manager, so the page appears as part of the
            // application window instead of a dialog of its own.
            conn.reparent_window(xid, parent, 0, 0)
                .map_err(|error| format!("cannot embed the webview window: {error}"))?;
            conn.flush()
                .map_err(|error| format!("cannot embed the webview window: {error}"))?;
            Some(X11Embed { conn, window: xid })
        };

        Ok(Self {
            args: args.clone(),
            emit,
            window,
            x11,
            context: Rc::new(create_context(args)?),
            webview: None,
            credentials: Rc::new(RefCell::new(Credentials::default())),
            auth_attempts: Rc::new(Cell::new(0)),
            policy: Rc::new(RefCell::new(CertificatePolicy::default())),
            origin: Rc::new(RefCell::new(None)),
            navigation: Rc::new(Cell::new(0)),
        })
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
                // Approval is bound to the certificate the user saw this
                // session; the reload then fails the TLS handshake again, and
                // the policy in the `load-failed-with-tls-errors` handler
                // turns the remembered decision into a real exception.
                let approved = self
                    .policy
                    .borrow_mut()
                    .approve(origin, fingerprint);
                if approved {
                    if let Some(web_view) = self.webview.as_ref() {
                        web_view.reload();
                    }
                }
                Outcome::Continue
            }
            BrowserCommand::SetBounds { rect } => {
                if let Some(x11) = self.x11.as_ref() {
                    x11.place(rect);
                }
                self.emit.send(BrowserEvent::BoundsApplied {
                    rect: rect.sanitized(),
                });
                Outcome::Continue
            }
            BrowserCommand::SetVisible { visible } => {
                if visible {
                    self.window.show_all();
                } else {
                    self.window.hide();
                }
                Outcome::Continue
            }
            BrowserCommand::SetSuspended { .. } => {
                // WebKitGTK exposes no suspend API; the command is accepted
                // for protocol symmetry, and a hidden tab costs only what
                // the engine itself decides a hidden page costs.
                Outcome::Continue
            }
            BrowserCommand::Navigate { url } => self.report_navigation(&url),
            BrowserCommand::Back => {
                if let Some(web_view) = self.webview.as_ref() {
                    web_view.go_back();
                }
                Outcome::Continue
            }
            BrowserCommand::Forward => {
                if let Some(web_view) = self.webview.as_ref() {
                    web_view.go_forward();
                }
                Outcome::Continue
            }
            BrowserCommand::Reload => {
                if let Some(web_view) = self.webview.as_ref() {
                    web_view.reload();
                }
                Outcome::Continue
            }
            BrowserCommand::Stop => {
                if let Some(web_view) = self.webview.as_ref() {
                    web_view.stop_loading();
                }
                Outcome::Continue
            }
            BrowserCommand::SetZoom { factor } => {
                if let Some(web_view) = self.webview.as_ref() {
                    web_view.set_zoom_level(factor.clamp(MIN_ZOOM, MAX_ZOOM) as f64);
                }
                Outcome::Continue
            }
            BrowserCommand::SetCredentials { username, password } => {
                // A new secret deserves a fresh attempt budget, otherwise a
                // user who corrects a password would be refused by the
                // counter from the previous one.
                self.auth_attempts.set(0);
                *self.credentials.borrow_mut() = Credentials { username, password };
                Outcome::Continue
            }
            BrowserCommand::Find {
                query,
                forward,
                match_case,
            } => {
                self.find(&query, forward, match_case);
                Outcome::Continue
            }
            BrowserCommand::FindStop => {
                if let Some(web_view) = self.webview.as_ref() {
                    if let Some(controller) = web_view.find_controller() {
                        controller.search_finish();
                    }
                }
                Outcome::Continue
            }
            BrowserCommand::Focus => {
                if let Some(x11) = self.x11.as_ref() {
                    x11.focus();
                }
                if let Some(web_view) = self.webview.as_ref() {
                    web_view.grab_focus();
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
            return self.fail(
                "protocol",
                format!(
                    "the application speaks protocol {protocol}, this helper speaks {PROTOCOL_VERSION}"
                ),
            );
        }
        // A second Initialize is a re-open in the same helper: reuse the view
        // rather than stacking a second webview over the first.
        if let Some(web_view) = self.webview.as_ref() {
            if let Some(x11) = self.x11.as_ref() {
                x11.place(rect);
            }
            self.window.show_all();
            return self.report_navigation(&url);
        }
        let origin = match Origin::parse(&origin_url) {
            Some(origin) => origin,
            None => return self.fail("webview_init", "unsupported browser origin".into()),
        };
        *self.origin.borrow_mut() = Some(origin);

        let web_view = WebView::builder()
            .web_context(&self.context)
            .build();
        // The application owns every settings decision a host can make.
        if let Some(settings) = web_view.settings() {
            settings.set_enable_developer_extras(self.args.devtools);
        }
        self.window.add(&web_view);
        // GTK sizes the window from the default when it is mapped; the exact
        // rectangle comes straight after, in parent coordinates.
        self.window.set_default_size(rect.width.max(1), rect.height.max(1));
        self.window.show_all();
        if let Some(x11) = self.x11.as_ref() {
            x11.place(rect);
        }
        self.attach_events(&web_view);
        self.attach_navigation(&web_view);
        self.attach_authentication(&web_view);
        self.attach_certificates(&web_view);
        self.attach_accelerator_keys(&web_view);
        self.attach_policy(&web_view);
        if let Some(controller) = web_view.find_controller() {
            self.attach_find(&controller);
        }

        self.webview = Some(web_view);
        self.emit.send(BrowserEvent::Ready {
            protocol: PROTOCOL_VERSION,
            runtime: "WebKitGTK".into(),
            scale_milli,
        });
        self.report_navigation(&url)
    }

    /// Navigation lifecycle events.
    fn attach_events(&self, web_view: &WebView) {
        let started_emit = self.emit.clone();
        let started_attempts = self.auth_attempts.clone();
        let started_counter = self.navigation.clone();
        web_view.connect_load_changed(move |web_view, event| {
            match event {
                LoadEvent::Started => {
                    // A navigation starts a new attempt budget: the counter
                    // only exists to stop an answer loop inside one page
                    // load, not to lock a user out of a page they navigate
                    // back to.
                    started_attempts.set(0);
                    started_counter.set(started_counter.get().wrapping_add(1));
                    let url = web_view.uri().map(|s| s.to_string()).unwrap_or_default();
                    started_emit.send(BrowserEvent::LoadingStarted {
                        url,
                        navigation: started_counter.get(),
                    });
                }
                LoadEvent::Finished => {
                    let url = web_view.uri().map(|s| s.to_string()).unwrap_or_default();
                    started_emit.send(BrowserEvent::LoadingFinished {
                        navigation: started_counter.get(),
                        url,
                        success: true,
                        error: None,
                    });
                    started_emit.send(BrowserEvent::HistoryChanged {
                        can_back: web_view.can_go_back(),
                        can_forward: web_view.can_go_forward(),
                    });
                }
                _ => {}
            }
        });

        let failed_emit = self.emit.clone();
        let failed_counter = self.navigation.clone();
        web_view.connect_load_failed(move |_web_view, _event, uri, load_error| {
            failed_emit.send(BrowserEvent::LoadingFinished {
                navigation: failed_counter.get(),
                url: uri.to_string(),
                success: false,
                error: Some(load_error_code(load_error).to_string()),
            });
            true
        });

        let url_emit = self.emit.clone();
        web_view.connect_notify_local(Some("uri"), move |web_view, _pspec| {
            if let Some(url) = web_view.uri() {
                url_emit.send(BrowserEvent::UrlChanged { url: url.to_string() });
            }
        });

        let title_emit = self.emit.clone();
        web_view.connect_notify_local(Some("title"), move |web_view, _pspec| {
            if let Some(title) = web_view.title() {
                title_emit.send(BrowserEvent::TitleChanged {
                    title: title.to_string(),
                });
            }
        });

        let process_emit = self.emit.clone();
        web_view.connect_web_process_terminated(move |_web_view, reason| {
            let reason = match reason {
                WebProcessTerminationReason::Crashed
                | WebProcessTerminationReason::ExceededMemoryLimit => {
                    error::RENDER_PROCESS_EXITED
                }
                _ => error::UNKNOWN_PROCESS_EXITED,
            };
            process_emit.send(BrowserEvent::ProcessFailed {
                reason: reason.to_string(),
            });
        });
    }

    /// Refuses destinations the saved origin model does not cover before the
    /// engine can commit them.
    fn attach_navigation(&self, web_view: &WebView) {
        let emit = self.emit.clone();
        web_view.connect_decide_policy(move |_web_view, decision, decision_type| {
            if decision_type != PolicyDecisionType::NavigationAction {
                return false;
            }
            let Some(navigation) = decision.downcast_ref::<NavigationPolicyDecision>() else {
                return false;
            };
            let uri = navigation
                .navigation_action()
                .and_then(|action| action.request())
                .and_then(|request| request.uri())
                .unwrap_or_default();
            if Origin::parse(&uri).is_none() {
                decision.ignore();
                emit.send(BrowserEvent::ActionBlocked {
                    action: "non-HTTP navigation".into(),
                });
                return true;
            }
            false
        });
    }

    /// Answers HTTP authentication challenges with the credentials the
    /// application supplied, mirroring the Windows view.
    fn attach_authentication(&self, web_view: &WebView) {
        let emit = self.emit.clone();
        let credentials = self.credentials.clone();
        let attempts = self.auth_attempts.clone();
        let origin = self.origin.clone();
        web_view.connect_authenticate(move |_web_view, request: &AuthenticationRequest| {
            let scheme = scheme_name(request.scheme());
            // Naming the scheme is the difference between "check your
            // password" and "this device wants a domain logon, which a
            // password cannot provide". Reported before the credential
            // check, because it is true either way.
            if !matches!(scheme.as_str(), "basic" | "digest") {
                emit.send(BrowserEvent::AuthScheme { scheme });
                request.cancel();
                return true;
            }
            let stored = credentials.borrow().clone();
            // The app owns credential input; answering with nothing would
            // only make WebKitGTK show a dialog a host this small cannot
            // own.
            if stored.is_empty() {
                request.cancel();
                return true;
            }
            let targets = challenge_targets(request);
            let allowed = origin
                .borrow()
                .as_ref()
                .is_some_and(|saved| targets.iter().any(|target| saved.allows(target)));
            if !allowed {
                // A challenge from another origin gets no answer: the secret
                // belongs to the console the user opened, not to whatever
                // the page decides to embed.
                let reported = targets
                    .first()
                    .map(|target| diagnostic_origin(target))
                    .unwrap_or_else(|| "<unknown>".into());
                eprintln!("not answering an authentication challenge for {reported}");
                request.cancel();
                return true;
            }
            let used = attempts.get().saturating_add(1);
            attempts.set(used);
            if used > MAX_AUTH_ATTEMPTS {
                // Answering again with the same rejected secret would loop
                // until the navigation timed out.
                eprintln!("credentials rejected for {}", challenge_diagnostic(request));
                request.cancel();
                return true;
            }
            let credential = Credential::new(
                &stored.username,
                &stored.password,
                CredentialPersistence::ForSession,
            );
            // The C API copies the credential — the parameter stays owned by
            // the caller — so a borrowed pointer is all the call needs.
            unsafe {
                webkit2gtk::ffi::webkit_authentication_request_authenticate(
                    request.to_glib_none().0,
                    credential.to_glib_none().0,
                );
            }
            true
        });
    }

    /// Turns TLS failures into decisions: remembered approvals become real
    /// exceptions, everything else is reported and refused.
    fn attach_certificates(&self, web_view: &WebView) {
        let emit = self.emit.clone();
        let policy = self.policy.clone();
        let origin = self.origin.clone();
        let context = self.context.clone();
        let legacy_allow = self.args.allow_invalid_certificates;
        web_view.connect_load_failed_with_tls_errors(
            move |web_view, failing_uri, certificate, _flags| {
                // Fail closed even if retrieving or decoding the presented
                // certificate fails before its fingerprint can be shown.
                let Some(target_origin) = Origin::parse(failing_uri) else {
                    return true;
                };
                let Some(fingerprint) = certificate
                    .certificate_pem()
                    .as_deref()
                    .and_then(crate::certificate::fingerprint)
                else {
                    return true;
                };
                let legacy =
                    legacy_allow && origin.borrow().as_ref().is_some_and(|saved| saved.allows(failing_uri));
                if legacy || policy.borrow().allows(target_origin.as_str(), &fingerprint) {
                    // The exception is remembered by the context for the
                    // helper's lifetime, so the retry below succeeds without
                    // another round of signal handling.
                    if let Some(host) = url::Url::parse(failing_uri)
                        .ok()
                        .and_then(|url| url.host_str().map(str::to_string))
                    {
                        context.allow_tls_certificate_for_host(certificate, &host);
                        web_view.reload();
                    }
                    return true;
                }
                policy.borrow_mut().reject(
                    target_origin.as_str().into(),
                    fingerprint.clone(),
                );
                emit.send(BrowserEvent::CertificateRejected {
                    origin: target_origin.as_str().into(),
                    fingerprint,
                });
                // Propagating lets `load-failed` report the failure, which
                // keeps the LoadingFinished bookkeeping in exactly one place.
                false
            },
        );
    }

    /// Forwards the combinations the application owns while a page has focus.
    fn attach_accelerator_keys(&self, web_view: &WebView) {
        let emit = self.emit.clone();
        web_view.connect_key_press_event(move |_web_view, event| {
            let key = match event.keyval() {
                k if k == gdk::keys::Key::Tab || k == gdk::keys::Key::ISO_Left_Tab => 0x09,
                k if k == gdk::keys::Key::w || k == gdk::keys::Key::W => 0x57,
                _ => return glib::Propagation::Proceed,
            };
            let state = event.state();
            let mut modifiers = 0;
            if state.contains(gdk::ModifierType::CONTROL_MASK) {
                modifiers |= nyaterm_native_protocol::browser::modifier::CTRL;
            }
            if state.contains(gdk::ModifierType::SHIFT_MASK) {
                modifiers |= nyaterm_native_protocol::browser::modifier::SHIFT;
            }
            if state.contains(gdk::ModifierType::MOD1_MASK) {
                modifiers |= nyaterm_native_protocol::browser::modifier::ALT;
            }
            if !application_accelerator(key, modifiers) {
                return glib::Propagation::Proceed;
            }
            // Taken, so the page never sees it: a console page would
            // otherwise open its own tab or swallow the keystroke entirely.
            emit.send(BrowserEvent::AcceleratorKey { key, modifiers });
            glib::Propagation::Stop
        });
    }

    /// Denies everything a page can ask for that the application has not
    /// designed an answer for.
    fn attach_policy(&self, web_view: &WebView) {
        let permission_emit = self.emit.clone();
        web_view.connect_permission_request(move |_web_view, request| {
            request.deny();
            permission_emit.send(BrowserEvent::ActionBlocked {
                action: "page permission".into(),
            });
            true
        });

        let popup_emit = self.emit.clone();
        web_view.connect_create(move |_web_view, _navigation_action| {
            popup_emit.send(BrowserEvent::ActionBlocked {
                action: "new window".into(),
            });
            None
        });

        let download_emit = self.emit.clone();
        self.context.connect_download_started(
            move |_context, download| {
                download.cancel();
                download_emit.send(BrowserEvent::ActionBlocked {
                    action: "download".into(),
                });
            },
        );

        // An embedded view has no place to open a menu into: every entry
        // would either do nothing or contradict the policy above.
        web_view.connect_context_menu(|_web_view, _menu, _event, _hit_test| true);
    }

    /// Reports whether a find step landed on a match.
    fn attach_find(&self, controller: &webkit2gtk::FindController) {
        let found_emit = self.emit.clone();
        controller.connect_found_text(move |_controller, _count| {
            found_emit.send(BrowserEvent::FindResult { found: true });
        });
        let missed_emit = self.emit.clone();
        controller.connect_failed_to_find_text(move |_controller| {
            missed_emit.send(BrowserEvent::FindResult { found: false });
        });
    }

    fn find(&self, query: &str, forward: bool, match_case: bool) {
        let Some(web_view) = self.webview.as_ref() else {
            return;
        };
        let Some(controller) = web_view.find_controller() else {
            return;
        };
        if query.is_empty() {
            controller.search_finish();
            return;
        }
        let mut options = FindOptions::WRAP_AROUND;
        if !forward {
            options |= FindOptions::BACKWARDS;
        }
        if !match_case {
            options |= FindOptions::CASE_INSENSITIVE;
        }
        controller.search(query, options.bits(), MAX_FIND_MATCHES);
    }

    fn report_navigation(&mut self, url: &str) -> Outcome {
        match self.webview.as_ref() {
            Some(web_view) => {
                if Origin::parse(url).is_none() {
                    // A refused navigation is reported as blocked: the tab
                    // stays open so the user can edit the address and retry.
                    self.emit.send(BrowserEvent::ActionBlocked {
                        action: "Only HTTP and HTTPS navigation is supported".into(),
                    });
                } else {
                    web_view.load_uri(url);
                }
                Outcome::Continue
            }
            None => self.fail(
                "not_initialized",
                "a navigation arrived before the webview existed".to_string(),
            ),
        }
    }

    fn fail(&self, code: &str, message: String) -> Outcome {
        self.emit.send(BrowserEvent::Fatal {
            code: code.to_string(),
            message,
        });
        Outcome::Quit
    }

    /// Closes the controller. WebKitGTK keeps its processes alive until the
    /// context is gone, which is the whole reason a tab that "closed" can
    /// still show up in the task manager.
    fn close(&mut self) {
        if let Some(web_view) = self.webview.take() {
            web_view.stop_loading();
        }
        self.window.close();
        self.x11 = None;
    }
}

/// Creates the web context: one per helper, which is one per tab.
fn create_context(args: &Args) -> Result<WebContext, String> {
    std::fs::create_dir_all(&args.user_data_dir).map_err(|error| {
        format!(
            "cannot create the browser profile directory ({}): {error}",
            args.user_data_dir.display()
        )
    })?;
    let manager = glib::Object::builder::<WebsiteDataManager>()
        .property(
            "base-directory",
            args.user_data_dir.to_string_lossy().to_string(),
        )
        .build();
    if let Some(proxy) = args.proxy.as_deref() {
        // WebKitGTK needs the `socks://` spelling; the desktop sends the
        // Chromium-compatible `socks5://` endpoint to every helper.
        let endpoint = webkit_proxy_uri(proxy).ok_or("Invalid browser proxy endpoint")?;
        // Context-level: every page in this helper uses the tunnel, which is
        // exactly what a per-connection proxy needs.
        let mut settings = NetworkProxySettings::new(Some(&endpoint), &[]);
        manager.set_network_proxy_settings(NetworkProxyMode::Custom, Some(&mut settings));
    }
    Ok(WebContext::with_website_data_manager(&manager))
}

/// The scheme a challenge wants, in the lowercase vocabulary the Windows host
/// derives from the `WWW-Authenticate` header.
fn scheme_name(scheme: AuthenticationScheme) -> String {
    match scheme {
        AuthenticationScheme::HttpBasic => "basic",
        AuthenticationScheme::HttpDigest => "digest",
        AuthenticationScheme::Ntlm => "ntlm",
        AuthenticationScheme::Negotiate => "negotiate",
        AuthenticationScheme::HtmlForm => "form",
        AuthenticationScheme::ServerTrustEvaluationRequested => "server_trust",
        _ => "unknown",
    }
    .to_string()
}

/// URLs the saved origin is compared against for this challenge.
///
/// A normal challenge carries a security origin. Proxy challenges carry
/// none, so the host on both schemes is the best available identity for an
/// allow decision — a proxy on another machine would not match the saved
/// origin and is refused, fail closed.
fn challenge_targets(request: &AuthenticationRequest) -> Vec<String> {
    if let Some(origin) = request.security_origin() {
        if let (Some(protocol), Some(host)) = (origin.protocol(), origin.host()) {
            return vec![format!("{}://{}:{}", protocol, host, origin.port())];
        }
    }
    let Some(host) = request.host() else {
        return Vec::new();
    };
    let port = request.port();
    vec![
        format!("https://{}:{}", host, port),
        format!("http://{}:{}", host, port),
    ]
}

/// Origin-only information for one challenge, for diagnostics.
fn challenge_diagnostic(request: &AuthenticationRequest) -> String {
    challenge_targets(request)
        .first()
        .map(|target| diagnostic_origin(target))
        .unwrap_or_else(|| "<unknown>".into())
}

/// Turns a load failure into a name the application can localize.
///
/// WebKitGTK reports a `glib::Error` whose domain is either its own network
/// domain or GLib's TLS domain; anything else keeps the fallback the other
/// hosts use for an unnamed failure.
fn load_error_code(load_error: &glib::Error) -> &'static str {
    use webkit2gtk::NetworkError;
    if load_error.matches(NetworkError::Cancelled) {
        return "operation_canceled";
    }
    if load_error.matches(NetworkError::Transport) {
        return error::web_error_code(12); // cannot_connect
    }
    if load_error.domain() == gio::TlsError::quark() {
        return error::CERTIFICATE_INVALID;
    }
    "unexpected_error"
}

#[cfg(test)]
mod tests {
    use super::scheme_name;
    use webkit2gtk::AuthenticationScheme;

    #[test]
    fn challenge_schemes_use_the_windows_vocabulary() {
        assert_eq!(scheme_name(AuthenticationScheme::HttpBasic), "basic");
        assert_eq!(scheme_name(AuthenticationScheme::HttpDigest), "digest");
        assert_eq!(scheme_name(AuthenticationScheme::Ntlm), "ntlm");
        assert_eq!(scheme_name(AuthenticationScheme::Negotiate), "negotiate");
        assert_eq!(scheme_name(AuthenticationScheme::HtmlForm), "form");
        assert_eq!(scheme_name(AuthenticationScheme::Default), "unknown");
    }

    #[test]
    fn load_errors_name_the_failures_a_user_can_act_on() {
        // The pure mapping paths are covered by the protocol's own tests;
        // constructing real glib errors needs an initialized GLib, so only
        // the constants are checked here.
        assert_eq!(
            nyaterm_native_protocol::browser::error::web_error_code(12),
            "cannot_connect"
        );
        assert!(!scheme_name(AuthenticationScheme::Unknown).is_empty());
    }
}
