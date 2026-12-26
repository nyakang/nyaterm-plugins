//! The GTK/X11 helper: one WebKitGTK webview embedded into the application's
//! window, driven by the same wire protocol as the Windows host.
//!
//! The layout mirrors [`crate::host`]: a reader thread owns stdin and hands
//! commands to a UI thread through a channel. GTK requires the process main
//! thread and its own main loop, so the UI thread here *is* the main thread
//! and the channel is a bounded asynchronous channel — the main loop dispatches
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

use glib::ControlFlow;
use glib::translate::ToGlibPtr;
use gtk::prelude::*;
use javascriptcore::ValueExt;
use webkit2gtk::{
    AuthenticationRequest, AuthenticationScheme, Credential, CredentialPersistence, FindOptions,
    LoadEvent, NavigationPolicyDecision, NetworkProxyMode, NetworkProxySettings,
    PolicyDecisionType, WebContext, WebProcessTerminationReason, WebView, WebsiteDataManager,
};
use webkit2gtk::{
    AuthenticationRequestExt, DownloadExt, FindControllerExt, NavigationPolicyDecisionExt,
    PermissionRequestExt, PolicyDecisionExt, SettingsExt, URIRequestExt, WebContextExt, WebViewExt,
    WebsiteDataManagerExt,
};
use x11rb::CURRENT_TIME;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ConfigureWindowAux, ConnectionExt as XProtoConnectionExt, InputFocus,
};

use nyaterm_native_protocol::browser::error;
use nyaterm_native_protocol::browser::fill::{FillReport, fill_login_script};
use nyaterm_native_protocol::browser::policy::{CertificatePolicy, Origin, webkit_proxy_uri};
use nyaterm_native_protocol::browser::{
    BrowserCommand, BrowserEvent, FrameError, PROTOCOL_VERSION, PhysicalRect,
};

use crate::accelerator::AcceleratorPolicy;
use crate::args::Args;
use crate::certificate::{TlsFailure, TlsPortPolicy, classify_tls_failure, fingerprint};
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

/// How many consecutive releases one failure episode may trigger. A host the
/// engine never exempts (an unexpected host spelling, a future API change)
/// would otherwise be retried forever; the host then fails closed instead.
const MAX_CERTIFICATE_RETRIES: u8 = 3;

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

    // Bounded backpressure keeps a stalled UI from accumulating commands.
    let (sender, receiver) = async_channel::bounded::<BrowserCommand>(64);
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
    let heartbeat = glib::timeout_add_seconds_local(HEARTBEAT_SECONDS, move || {
        heartbeat_emit.send(BrowserEvent::Heartbeat);
        // A closed stdout means nobody will read another event; keeping the
        // process alive would just leak a browser.
        if heartbeat_emit.failed() {
            gtk::main_quit();
            return ControlFlow::Continue;
        }
        ControlFlow::Continue
    });

    let commands = glib::MainContext::default().spawn_local(async move {
        while let Ok(command) = receiver.recv().await {
            if matches!(session.apply(command), Outcome::Quit) {
                break;
            }
        }
        receiver.close();
        session.close();
        gtk::main_quit();
    });

    gtk::main();
    commands.abort();
    heartbeat.remove();
    0
}

/// Reads commands from the application until the channel closes.
fn read_commands(sender: async_channel::Sender<BrowserCommand>) {
    let stdin = std::io::stdin();
    let mut reader = std::io::BufReader::new(stdin.lock());
    loop {
        match nyaterm_native_protocol::browser::read_frame::<_, BrowserCommand>(&mut reader) {
            Ok(command) => {
                let quit = matches!(command, BrowserCommand::Shutdown);
                if sender.send_blocking(command).is_err() {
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
    let _ = sender.send_blocking(BrowserCommand::Shutdown);
}

/// The X11 side of the embedding: one connection, the reparented webview
/// window, and the operations GTK cannot express itself.
struct X11Embed {
    conn: x11rb::rust_connection::RustConnection,
    window: u32,
    /// The application window this page was embedded into, which is where the
    /// keyboard belongs whenever the page is not in front.
    parent: u32,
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

    /// Hands the X input focus back to the application window.
    ///
    /// Hiding the page does not move the focus out of it: the webview is a
    /// window of its own, so the application behind it keeps receiving nothing
    /// until the focus is set explicitly.
    fn blur(&self) {
        // IPC may race a switch to another native pane or application. GTK
        // can focus an input proxy below the embedded top-level window.
        let Some(mut focused) = self
            .conn
            .get_input_focus()
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.focus)
        else {
            return;
        };
        while focused != self.window {
            if focused <= 1 || focused == self.parent {
                return;
            }
            let Some(tree) = self
                .conn
                .query_tree(focused)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
            else {
                return;
            };
            focused = tree.parent;
        }
        let _ = self
            .conn
            .set_input_focus(InputFocus::PARENT, self.parent, CURRENT_TIME);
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
    /// The URI whose certificate was just rejected, so an approval can retry
    /// that navigation instead of the document already on screen.
    rejected_navigation: Rc<RefCell<Option<String>>>,
    /// Set when a TLS failure is released. WebKitGTK still reports that
    /// attempt as finished, so its spurious completion is skipped.
    released_tls_failure: Rc<Cell<bool>>,
    /// Consecutive releases without a successful load, bounding the retry.
    certificate_retries: Rc<Cell<u8>>,
    tls_ports: Rc<RefCell<TlsPortPolicy>>,
    /// The saved connection origin, set by `Initialize`.
    origin: Rc<RefCell<Option<Origin>>>,
    navigation: Rc<Cell<u64>>,
    /// Application-owned shortcuts while the page has focus; replaced from the
    /// application's resolved keymap via `SetAccelerators`.
    accelerators: AcceleratorPolicy,
    visible: bool,
    bounds: PhysicalRect,
}

impl Session {
    /// Creates the GTK window, reparents it under the application's window,
    /// and prepares the web context. The webview itself waits for
    /// `Initialize`. Credentials can arrive before the view exists.
    fn new(args: &Args, emit: Emitter) -> Result<Self, String> {
        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        window.set_decorated(false);
        window.set_title(&args.label);
        window.set_default_size(FALLBACK_BOUNDS.width.max(1), FALLBACK_BOUNDS.height.max(1));
        // The GdkWindow has to exist before it can be reparented; realizing
        // without showing maps nothing, which is exactly what embedding needs.
        window.realize();
        gdk::Display::default().ok_or("no GDK display")?.sync();
        let gdk_window = window
            .window()
            .ok_or_else(|| "the GTK window was not realized".to_string())?;
        let x11_window = gdk_window
            .downcast_ref::<gdkx11::X11Window>()
            .ok_or_else(|| "the GDK backend is not X11; embedded tabs need X11".to_string())?;
        let xid = u32::try_from(x11_window.xid())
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
                .map_err(|error| format!("cannot embed the webview window: {error}"))?
                .check()
                .map_err(|error| format!("cannot embed the webview window: {error}"))?;
            conn.flush()
                .map_err(|error| format!("cannot embed the webview window: {error}"))?;
            Some(X11Embed {
                conn,
                window: xid,
                parent,
            })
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
            rejected_navigation: Rc::new(RefCell::new(None)),
            released_tls_failure: Rc::new(Cell::new(false)),
            certificate_retries: Rc::new(Cell::new(0)),
            tls_ports: Rc::new(RefCell::new(TlsPortPolicy::default())),
            origin: Rc::new(RefCell::new(None)),
            navigation: Rc::new(Cell::new(0)),
            accelerators: AcceleratorPolicy::default(),
            visible: false,
            bounds: FALLBACK_BOUNDS,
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
                // session. The retry repeats the handshake, and the policy in
                // the `load-failed-with-tls-errors` handler turns the
                // remembered decision into an origin-scoped exception.
                if self.rejected_navigation.borrow().is_none()
                    || !self.policy.borrow_mut().approve(origin, fingerprint)
                {
                    return Outcome::Continue;
                }
                // A rejected navigation never committed a document, and
                // `reload` would repeat the page already on screen — or do
                // nothing at all in a fresh tab — so retry the URI whose
                // certificate was approved.
                let failed_navigation = self.rejected_navigation.borrow_mut().take();
                if let (Some(web_view), Some(uri)) = (self.webview.as_ref(), failed_navigation) {
                    web_view.load_uri(&uri);
                }
                Outcome::Continue
            }
            BrowserCommand::SetBounds { rect } => {
                self.place(rect);
                self.emit.send(BrowserEvent::BoundsApplied {
                    rect: rect.sanitized(),
                });
                Outcome::Continue
            }
            BrowserCommand::SetVisible { visible } => {
                self.visible = visible;
                self.place(self.bounds);
                Outcome::Continue
            }
            BrowserCommand::SetSuspended { .. } => {
                // WebKitGTK throttles unmapped views automatically. There is
                // no public API to suspend or confirm suspension of the page.
                self.emit.send(BrowserEvent::Suspended { suspended: false });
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
            BrowserCommand::FillLogin {
                token,
                username,
                password,
                submit,
            } => {
                // The secret is wiped as soon as WebKit has copied the script
                // it is spliced into.
                let username = zeroize::Zeroizing::new(username);
                let password = zeroize::Zeroizing::new(password);
                self.fill_login(token, &username, &password, submit);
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
                if let Some(web_view) = self.webview.as_ref()
                    && let Some(controller) = web_view.find_controller()
                {
                    controller.search_finish();
                }
                Outcome::Continue
            }
            BrowserCommand::Focus => {
                if !self.visible || self.bounds.is_empty() || self.webview.is_none() {
                    return Outcome::Continue;
                }
                if let Some(x11) = self.x11.as_ref() {
                    // GTK maps the window on a separate connection. Finish the map
                    // before XSetInputFocus, even for back-to-back Show and Focus.
                    self.window.display().sync();
                    x11.focus();
                }
                if let Some(web_view) = self.webview.as_ref() {
                    web_view.grab_focus();
                }
                Outcome::Continue
            }
            BrowserCommand::Blur => {
                // The page owns the keyboard in a window of its own, so leaving
                // it has to move the X input focus back to the embedding
                // application. A standalone run (no parent) has nothing to
                // return it to and is left as it is.
                if let Some(x11) = self.x11.as_ref() {
                    x11.blur();
                }
                Outcome::Continue
            }
            BrowserCommand::SetAccelerators { keys } => {
                self.accelerators.replace(keys);
                Outcome::Continue
            }
            BrowserCommand::Ping { seq } => {
                self.emit.send(BrowserEvent::Pong { seq });
                Outcome::Continue
            }
            BrowserCommand::Shutdown => Outcome::Quit,
        }
    }

    fn place(&mut self, rect: PhysicalRect) {
        self.bounds = rect.sanitized();
        let scale = self.window.scale_factor().max(1);
        self.window.resize(
            (self.bounds.width / scale).max(1),
            (self.bounds.height / scale).max(1),
        );
        if self.visible && !self.bounds.is_empty() {
            self.window.show();
        } else {
            self.window.hide();
        }
        if let Some(x11) = self.x11.as_ref() {
            x11.place(self.bounds);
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
        if self.webview.is_some() {
            return self.fail("protocol", "duplicate initialization".into());
        }
        let origin = match Origin::parse(&origin_url) {
            Some(origin) => origin,
            None => return self.fail("webview_init", "unsupported browser origin".into()),
        };
        self.tls_ports.borrow_mut().admit(&origin_url);
        *self.origin.borrow_mut() = Some(origin);

        let web_view = WebView::builder().web_context(&*self.context).build();
        // The application owns every settings decision a host can make.
        if let Some(settings) = WebViewExt::settings(&web_view) {
            settings.set_enable_developer_extras(self.args.devtools);
        }
        self.window.add(&web_view);
        web_view.show();
        self.place(rect);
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
            capabilities: vec![
                nyaterm_native_protocol::browser::capability::CERTIFICATE_EXCEPTION.into(),
                nyaterm_native_protocol::browser::capability::FOCUS_RELEASE.into(),
                nyaterm_native_protocol::browser::capability::ACCELERATOR_POLICY.into(),
                nyaterm_native_protocol::browser::capability::LOGIN_FILL.into(),
            ],
        });
        self.report_navigation(&url)
    }

    /// Navigation lifecycle events.
    fn attach_events(&self, web_view: &WebView) {
        let failed = Rc::new(Cell::new(false));
        let load_failed = failed.clone();
        let started_emit = self.emit.clone();
        let started_attempts = self.auth_attempts.clone();
        let started_counter = self.navigation.clone();
        let started_rejected = self.rejected_navigation.clone();
        let started_released = self.released_tls_failure.clone();
        let finished_released = started_released.clone();
        let finished_retries = self.certificate_retries.clone();
        web_view.connect_load_changed(move |web_view, event| {
            match event {
                LoadEvent::Started => {
                    failed.set(false);
                    // A navigation starts a new attempt budget: the counter
                    // only exists to stop an answer loop inside one page
                    // load, not to lock a user out of a page they navigate
                    // back to.
                    started_attempts.set(0);
                    // A new navigation supersedes the URI whose certificate
                    // was rejected; a later approval must not retry it.
                    *started_rejected.borrow_mut() = None;
                    started_released.set(false);
                    started_counter.set(started_counter.get().wrapping_add(1));
                    let url = web_view.uri().map(|s| s.to_string()).unwrap_or_default();
                    started_emit.send(BrowserEvent::LoadingStarted {
                        url,
                        navigation: started_counter.get(),
                    });
                }
                LoadEvent::Finished if !failed.get() => {
                    // A released certificate failure still finishes the
                    // attempt that produced it; only the retry that follows
                    // reports the real outcome.
                    if finished_released.replace(false) {
                        return;
                    }
                    finished_retries.set(0);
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
            load_failed.set(true);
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
            // A view without a document reports an empty URI while it clears;
            // an empty `url_changed` would read as a navigation to nowhere.
            if let Some(url) = web_view.uri().filter(|uri| !uri.as_str().is_empty()) {
                url_emit.send(BrowserEvent::UrlChanged {
                    url: url.to_string(),
                });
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
                | WebProcessTerminationReason::ExceededMemoryLimit => error::RENDER_PROCESS_EXITED,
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
        let tls_ports = self.tls_ports.clone();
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
            if Origin::parse(&uri).is_none() || !tls_ports.borrow_mut().admit(&uri) {
                decision.ignore();
                emit.send(BrowserEvent::ActionBlocked {
                    action: "unsupported navigation or another TLS port on this host".into(),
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
                request.cancel();
                return true;
            }
            let used = attempts.get().saturating_add(1);
            attempts.set(used);
            if used > MAX_AUTH_ATTEMPTS {
                // Answering again with the same rejected secret would loop
                // until the navigation timed out.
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

    /// Releases a certificate exception only for the saved origin or for a
    /// certificate this tab already had approved, and only for a server trust
    /// failure the user can actually act on.
    fn attach_certificates(&self, web_view: &WebView) {
        let emit = self.emit.clone();
        let policy = self.policy.clone();
        let origin = self.origin.clone();
        let context = self.context.clone();
        let rejected_navigation = self.rejected_navigation.clone();
        let released_tls_failure = self.released_tls_failure.clone();
        let certificate_retries = self.certificate_retries.clone();
        let navigation = self.navigation.clone();
        let allow_invalid_certificates = self.args.allow_invalid_certificates;
        web_view.connect_load_failed_with_tls_errors(
            move |web_view, failing_uri, certificate, flags| {
                // Fail closed even if retrieving or decoding the presented
                // certificate fails before its fingerprint can be shown.
                let presented = certificate
                    .certificate_pem()
                    .as_deref()
                    .and_then(fingerprint);
                let trusted = presented.as_deref().is_some_and(|fingerprint| {
                    Origin::parse(failing_uri)
                        .is_some_and(|target| policy.borrow().allows(target.as_str(), fingerprint))
                });
                match classify_tls_failure(
                    failing_uri,
                    presented.as_deref(),
                    server_trust_failure(flags),
                    allow_invalid_certificates,
                    origin.borrow().as_ref(),
                    trusted,
                ) {
                    TlsFailure::Allow { host } => {
                        let attempts = certificate_retries.get().saturating_add(1);
                        if attempts > MAX_CERTIFICATE_RETRIES {
                            // The exception never reached this host; stop
                            // retrying and let the load fail.
                            return false;
                        }
                        certificate_retries.set(attempts);
                        // WebKitGTK keeps this exception for the rest of the
                        // helper session and applies it to one host, so the
                        // navigation port policy above remains the bound on
                        // how far a tab can reach. Nothing is persisted.
                        context.allow_tls_certificate_for_host(certificate, &host);
                        // A handled TLS failure still finishes the attempt, so
                        // the page is loaded again once the exception is in
                        // place.
                        released_tls_failure.set(true);
                        retry_after_exception(web_view, failing_uri, navigation.clone());
                        // Handled: no `load-failed` is emitted for this
                        // attempt, so it cannot be reported as a failure.
                        true
                    }
                    TlsFailure::Reject {
                        origin,
                        fingerprint,
                    } => {
                        certificate_retries.set(0);
                        policy
                            .borrow_mut()
                            .reject(origin.clone(), fingerprint.clone());
                        *rejected_navigation.borrow_mut() = Some(failing_uri.to_string());
                        emit.send(BrowserEvent::CertificateRejected {
                            origin,
                            fingerprint,
                        });
                        // Propagating lets `load-failed` report the failure,
                        // which keeps the LoadingFinished bookkeeping in
                        // exactly one place.
                        false
                    }
                    TlsFailure::Closed => false,
                }
            },
        );
    }

    /// Forwards the combinations the application owns while a page has focus.
    fn attach_accelerator_keys(&self, web_view: &WebView) {
        let emit = self.emit.clone();
        let accelerators = self.accelerators.clone();
        web_view.connect_key_press_event(move |_web_view, event| {
            // GDK names the symbol without the `GDK_KEY_` prefix, in the letter
            // case the modifiers imply, which is what the shared table expects.
            let Some(name) = event.keyval().name() else {
                return glib::Propagation::Proceed;
            };
            let Some(key) = nyaterm_native_protocol::browser::vk_for_key_name(name.as_str()) else {
                return glib::Propagation::Proceed;
            };
            let state = event.state();
            if state.intersects(
                gdk::ModifierType::SUPER_MASK
                    | gdk::ModifierType::META_MASK
                    | gdk::ModifierType::MOD4_MASK,
            ) {
                return glib::Propagation::Proceed;
            }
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
            if !accelerators.owns(key, modifiers) {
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
        self.context
            .connect_download_started(move |_context, download| {
                download.cancel();
                download_emit.send(BrowserEvent::ActionBlocked {
                    action: "download".into(),
                });
            });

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
        let Some(controller) = self
            .webview
            .as_ref()
            .and_then(|view| view.find_controller())
        else {
            if !query.is_empty() {
                self.emit.send(BrowserEvent::FindResult { found: false });
            }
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

    /// Writes the connection's identity and secret into the page's login form.
    ///
    /// One-shot by design: the script is built here, run in the main frame and
    /// dropped, and the only thing that comes back is a flag string. The page
    /// therefore has no channel to ask for the secret — it can only read what a
    /// user would have typed, which is what a login form is for.
    fn fill_login(&self, token: u64, username: &str, password: &str, submit: bool) {
        let Some(web_view) = self.webview.as_ref() else {
            // No page means no form; the application holds its control disabled
            // until an answer arrives, so a missing webview still answers.
            self.emit.send(BrowserEvent::LoginFillFailed {
                token,
                code: "script_error".to_string(),
            });
            return;
        };
        let script = fill_login_script(username, password, submit);
        // The secret lives in this string until WebKit has copied it.
        let script = zeroize::Zeroizing::new(script);
        let emit = self.emit.clone();
        web_view.evaluate_javascript(
            script.as_str(),
            None,
            None,
            None::<&gio::Cancellable>,
            move |result| {
                let report = match result {
                    Ok(value) => FillReport::parse(&value.to_str()),
                    // A script that throws surfaces as an error here; the page
                    // said nothing about a form, so this is a failed run rather
                    // than an empty one.
                    Err(_) => FillReport::failed("script_error"),
                };
                match report.error {
                    Some(code) => emit.send(BrowserEvent::LoginFillFailed { token, code }),
                    None => emit.send(BrowserEvent::LoginFilled {
                        token,
                        filled_username: report.filled_username,
                        filled_password: report.filled_password,
                        submitted: report.submitted,
                    }),
                }
            },
        );
    }

    fn report_navigation(&mut self, url: &str) -> Outcome {
        match self.webview.as_ref() {
            Some(web_view) => {
                if Origin::parse(url).is_none() || !self.tls_ports.borrow_mut().admit(url) {
                    // A refused navigation is reported as blocked: the tab
                    // stays open so the user can edit the address and retry.
                    self.emit.send(BrowserEvent::ActionBlocked {
                        action: "Only HTTP/HTTPS and one TLS port per host are supported".into(),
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
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&args.user_data_dir, std::fs::Permissions::from_mode(0o700))
        .map_err(|_| "cannot protect the browser profile directory")?;
    let manager = WebsiteDataManager::builder()
        .base_data_directory(args.user_data_dir.join("data").to_string_lossy())
        .base_cache_directory(args.user_data_dir.join("cache").to_string_lossy())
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

/// Proxy and unknown-origin challenges never receive a saved page credential.
fn challenge_targets(request: &AuthenticationRequest) -> Vec<String> {
    if request.is_for_proxy() {
        return Vec::new();
    }
    let Some(origin) = request.security_origin() else {
        return Vec::new();
    };
    let (Some(protocol), Some(host)) = (origin.protocol(), origin.host()) else {
        return Vec::new();
    };
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let port = origin.port();
    vec![if port == 0 {
        format!("{protocol}://{host}")
    } else {
        format!("{protocol}://{host}:{port}")
    }]
}

/// Loads `uri` again once the current signal emission returns, so a granted
/// certificate exception applies to a fresh navigation rather than a
/// re-entrant one.
fn retry_after_exception(web_view: &WebView, uri: &str, navigation: Rc<Cell<u64>>) {
    let attempt = navigation.get();
    let uri = uri.to_string();
    let web_view = web_view.clone();
    glib::idle_add_local_once(move || {
        if navigation.get() == attempt {
            web_view.load_uri(&uri);
        }
    });
}

/// Whether the engine reported a server certificate the trust store rejects.
///
/// Only those flags describe something a user can approve. An empty set, an
/// unknown generic error or any bit outside the server trust chain (a proxy or
/// client certificate problem) must keep the load failed.
fn server_trust_failure(flags: gio::TlsCertificateFlags) -> bool {
    use gio::TlsCertificateFlags;
    let releasable = TlsCertificateFlags::UNKNOWN_CA
        | TlsCertificateFlags::BAD_IDENTITY
        | TlsCertificateFlags::NOT_ACTIVATED
        | TlsCertificateFlags::EXPIRED;
    !flags.is_empty() && releasable.contains(flags)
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
    if load_error.is::<gio::TlsError>() {
        return error::CERTIFICATE_INVALID;
    }
    "unexpected_error"
}

#[cfg(test)]
mod tests {
    use super::{scheme_name, server_trust_failure};
    use gio::TlsCertificateFlags;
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
    fn only_a_server_trust_failure_may_be_released() {
        for flags in [
            TlsCertificateFlags::UNKNOWN_CA,
            TlsCertificateFlags::BAD_IDENTITY,
            TlsCertificateFlags::EXPIRED,
            TlsCertificateFlags::NOT_ACTIVATED,
            TlsCertificateFlags::UNKNOWN_CA | TlsCertificateFlags::BAD_IDENTITY,
        ] {
            assert!(server_trust_failure(flags), "{flags:?}");
        }
        for flags in [
            TlsCertificateFlags::empty(),
            TlsCertificateFlags::REVOKED,
            TlsCertificateFlags::INSECURE,
            TlsCertificateFlags::UNKNOWN_CA | TlsCertificateFlags::REVOKED,
            TlsCertificateFlags::EXPIRED | TlsCertificateFlags::INSECURE,
            TlsCertificateFlags::GENERIC_ERROR,
            TlsCertificateFlags::UNKNOWN_CA | TlsCertificateFlags::GENERIC_ERROR,
        ] {
            assert!(!server_trust_failure(flags), "{flags:?}");
        }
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
