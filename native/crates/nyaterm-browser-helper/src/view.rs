//! WebView2 controller lifecycle.
//!
//! Everything here runs on the helper's UI thread. The wrapper exists so the
//! message loop in [`crate::host`] never sees a raw COM pointer: suspend/resume,
//! visibility and bounds all funnel through one place, which is also where the
//! "hidden means suspended" rule is enforced.
//!
//! Suspension matters for the product, not for tidiness: an invisible WebView2
//! keeps timers, animations and video decoding alive, so a tab the user switched
//! away from would otherwise keep a core busy.

use nyaterm_native_protocol::browser::fill::{FillReport, fill_login_script};
use nyaterm_native_protocol::browser::policy::{CertificatePolicy, Origin, diagnostic_origin};
use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use nyaterm_native_protocol::browser::{BrowserEvent, PhysicalRect};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::take_pwstr;
use webview2_com::{
    AcceleratorKeyPressedEventHandler, BasicAuthenticationRequestedEventHandler,
    CoreWebView2EnvironmentOptions, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, DocumentTitleChangedEventHandler,
    DownloadStartingEventHandler, ExecuteScriptCompletedHandler, HistoryChangedEventHandler,
    LaunchingExternalUriSchemeEventHandler, NavigationCompletedEventHandler,
    NavigationStartingEventHandler, NewWindowRequestedEventHandler,
    PermissionRequestedEventHandler, ProcessFailedEventHandler,
    ServerCertificateErrorDetectedEventHandler, SourceChangedEventHandler,
    WebResourceRequestedEventHandler,
};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_MENU, VK_SHIFT};
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GUITHREADINFO, GetAncestor, GetGUIThreadInfo, GetWindowThreadProcessId, IsChild,
};
use windows::core::{BOOL, HSTRING, Interface as _, PCWSTR, PWSTR};

use crate::accelerator::AcceleratorPolicy;
use crate::credentials::Credentials;
use crate::emitter::Emitter;
use crate::suspension::platform::Suspension;

/// Page zoom bounds. Beyond these a management UI is either unreadable or a
/// single button fills the window; both are user mistakes worth refusing.
const MIN_ZOOM: f32 = 0.25;
const MAX_ZOOM: f32 = 5.0;

const TLS_PORT_BLOCKED: &str = "another TLS port on this host; open a separate connection";

/// How many times one URL may be answered with the stored credentials before
/// the challenge is cancelled.
///
/// A wrong password produces another challenge for the same URL, and answering
/// it again with the same secret would loop forever — the navigation would never
/// finish and the tab would look frozen. Two attempts cover the ordinary
/// "the device asked twice" case and still stop on a rejection.
const MAX_AUTH_ATTEMPTS: u8 = 2;

/// Everything a view needs at creation time besides its window and geometry.
pub struct ViewOptions<'a> {
    /// WebView2 profile directory, created if missing.
    pub user_data: &'a Path,
    pub origin_url: &'a str,
    /// Environment-level proxy, for a connection bound to a tunnel.
    pub proxy: Option<&'a str>,
    /// Leave the developer tools reachable.
    pub devtools: bool,
    /// Accept a server certificate the platform trust store rejects.
    pub allow_invalid_certificates: bool,
}

/// One live webview, bound to one container window.
pub struct View {
    controller: ICoreWebView2Controller,
    webview: ICoreWebView2,
    runtime: String,
    scale_milli: u32,
    bounds: PhysicalRect,
    visible: bool,
    suspension: Suspension,
    tls_ports: Rc<RefCell<crate::certificate::TlsPortPolicy>>,
    /// Read by the authentication handler on every challenge, so it can change
    /// while the page is open.
    credentials: Arc<Mutex<Credentials>>,
    /// Attempts per URL for the current navigation, shared with the navigation
    /// handler that resets them.
    auth_attempts: Arc<Mutex<u8>>,
    origin: Origin,
    certificate: Arc<Mutex<CertificatePolicy>>,
    /// Application-owned shortcuts while the page has focus. Replaced when the
    /// application sends its resolved keymap.
    accelerators: AcceleratorPolicy,
}

impl View {
    /// Creates the environment and controller, and attaches navigation events.
    pub fn create(
        window: HWND,
        options: ViewOptions<'_>,
        scale_milli: u32,
        bounds: PhysicalRect,
        emit: &Emitter,
    ) -> Result<Self, String> {
        let ViewOptions {
            user_data,
            origin_url,
            proxy,
            devtools,
            allow_invalid_certificates,
        } = options;
        std::fs::create_dir_all(user_data).map_err(|error| {
            format!(
                "cannot create the browser profile directory ({}): {error}",
                user_data.display()
            )
        })?;
        let runtime = runtime_version();
        let environment = create_environment(user_data, proxy)?;
        let controller = create_controller(&environment, window)?;
        let webview = unsafe { controller.CoreWebView2() }
            .map_err(|error| format!("WebView2 did not expose a browser: {error}"))?;

        let suspension = Suspension::new(&webview, emit.clone());
        let mut view = Self {
            controller,
            webview,
            runtime,
            scale_milli,
            bounds,
            visible: true,
            suspension,
            tls_ports: Rc::new(RefCell::new(crate::certificate::TlsPortPolicy::default())),
            credentials: Arc::new(Mutex::new(Credentials::default())),
            auth_attempts: Arc::new(Mutex::new(0)),
            origin: Origin::parse(origin_url).ok_or("unsupported browser origin")?,
            certificate: Arc::new(Mutex::new(CertificatePolicy::default())),
            accelerators: AcceleratorPolicy::default(),
        };
        // A new tab is meant to be looked at, so it starts visible; the
        // application immediately corrects this if the tab is restored in the
        // background.
        view.apply_scale(scale_milli);
        view.apply_bounds(bounds);
        view.set_visible_now(true);
        view.configure_settings();
        if !devtools {
            view.restrict_settings();
        }
        view.tls_ports.borrow_mut().admit(origin_url);
        view.attach_tls_port_policy(&environment, emit.clone())?;
        view.attach_policy(emit.clone())?;
        view.attach_events(emit.clone())?;
        view.attach_authentication(emit.clone())?;
        view.attach_accelerator_keys(emit.clone());
        view.observe_certificates(allow_invalid_certificates, emit.clone())?;
        Ok(view)
    }

    /// Sets what the next authentication challenge is answered with.
    ///
    /// Empty credentials mean "none": the challenge is then left to the
    /// webview, which shows its own dialog.
    pub fn set_credentials(&mut self, credentials: Credentials) {
        if let Ok(mut current) = self.credentials.lock() {
            *current = credentials;
        }
        // A new secret deserves a fresh attempt budget, otherwise a user who
        // corrects a password would be refused by the counter from the previous
        // one.
        self.reset_auth_attempts();
    }

    fn reset_auth_attempts(&self) {
        if let Ok(mut attempts) = self.auth_attempts.lock() {
            *attempts = 0;
        }
    }

    /// Answers HTTP authentication challenges with the credentials the
    /// application supplied.
    ///
    /// WebView2 raises this for Basic, Digest and NTLM, and for proxy
    /// authentication. The host here is a child window inside another
    /// application, so relying on WebView2's own challenge dialog is a promise
    /// this build cannot keep; answering the event is what makes an appliance
    /// console behind a password prompt usable at all.
    fn attach_authentication(&self, emit: Emitter) -> Result<(), String> {
        let webview = self
            .webview
            .cast::<ICoreWebView2_10>()
            .map_err(|_| "Update WebView2 to support authentication policy")?;
        let credentials = Arc::clone(&self.credentials);
        let attempts = Arc::clone(&self.auth_attempts);
        let origin = self.origin.clone();

        let mut token = 0;
        let handler =
            BasicAuthenticationRequestedEventHandler::create(Box::new(move |_sender, args| {
                let Some(args) = args else { return Ok(()) };
                // Naming the scheme is the difference between "check your
                // password" and "this device wants a domain logon, which a
                // password cannot provide". Reported before the credential
                // check, because it is true either way.
                let scheme = challenge_scheme(&read_challenge(&args));
                if !matches!(scheme.as_str(), "basic" | "digest") {
                    emit.send(BrowserEvent::AuthScheme { scheme });
                    unsafe {
                        args.SetCancel(true)?;
                    }
                    return Ok(());
                }
                let stored = credentials
                    .lock()
                    .map(|current| current.clone())
                    .unwrap_or_default();
                // The app owns credential input; an embedded native dialog must
                // not bypass that policy or use ambient credentials.
                if stored.is_empty() {
                    unsafe {
                        args.SetCancel(true)?;
                    }
                    return Ok(());
                }
                let mut uri = PWSTR::null();
                let target = unsafe { args.Uri(&mut uri) }
                    .ok()
                    .map(|()| take_pwstr(uri))
                    .unwrap_or_default();
                // A challenge from another origin gets no answer: the secret
                // belongs to the console the user opened, not to whatever the
                // page decides to embed.
                if !origin.allows(&target) {
                    eprintln!(
                        "not answering an authentication challenge for {}",
                        diagnostic_origin(&target)
                    );
                    unsafe {
                        let _ = args.SetCancel(true);
                    }
                    return Ok(());
                }
                let used = attempts
                    .lock()
                    .map(|mut seen| {
                        *seen = seen.saturating_add(1);
                        *seen
                    })
                    .unwrap_or(1);
                if used > MAX_AUTH_ATTEMPTS {
                    // Answering again with the same rejected secret would loop
                    // until the navigation timed out.
                    eprintln!("credentials rejected for {}", diagnostic_origin(&target));
                    unsafe {
                        let _ = args.SetCancel(true);
                    }
                    return Ok(());
                }
                if let Ok(response) = unsafe { args.Response() } {
                    unsafe {
                        let _ = response.SetUserName(&HSTRING::from(stored.username.as_str()));
                        let _ = response.SetPassword(&HSTRING::from(stored.password.as_str()));
                    }
                }
                unsafe {
                    let _ = args.SetCancel(false);
                }
                Ok(())
            }));
        unsafe { webview.add_BasicAuthenticationRequested(&handler, &mut token) }
            .map_err(|_| "Cannot install browser authentication policy".into())
    }

    pub fn runtime(&self) -> &str {
        &self.runtime
    }

    /// Resizes the page surface. The container window is moved by the caller;
    /// this only tells the controller how much of it the page owns.
    pub fn apply_bounds(&mut self, rect: PhysicalRect) {
        let rect = rect.sanitized();
        self.bounds = rect;
        let rectangle = RECT {
            left: 0,
            top: 0,
            right: rect.width.max(0),
            bottom: rect.height.max(0),
        };
        unsafe {
            let _ = self.controller.SetBounds(rectangle);
        }
    }

    pub fn set_scale(&mut self, scale_milli: u32) {
        if self.scale_milli == scale_milli {
            return;
        }
        self.scale_milli = scale_milli;
        self.apply_scale(scale_milli);
    }

    fn apply_scale(&self, scale_milli: u32) {
        let factor = f64::from(scale_milli) / 1000.0;
        // Rasterization scale lives on the second controller revision; older
        // runtimes simply keep the system default, which is still correct, just
        // blurrier on a scaled display.
        if let Ok(controller) = self.controller.cast::<ICoreWebView2Controller3>() {
            unsafe {
                let _ = controller.SetRasterizationScale(factor);
            }
        }
    }

    /// Shows or hides the page, suspending rendering resources while hidden.
    pub fn set_visible(&mut self, visible: bool) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        self.set_visible_now(visible);
        self.set_suspended(!visible);
    }

    fn set_visible_now(&self, visible: bool) {
        unsafe {
            let _ = self.controller.SetIsVisible(visible);
        }
    }

    /// Releases or rebuilds rendering resources without tearing the page down.
    pub fn set_suspended(&mut self, suspended: bool) {
        self.suspension.desire(suspended && !self.visible);
    }

    pub fn drive_suspension(&mut self) {
        self.suspension.drive();
    }

    pub fn suspension_deadline(&self) -> Option<std::time::Instant> {
        self.suspension.deadline()
    }

    pub fn navigate(&self, url: &str) -> Result<(), String> {
        if Origin::parse(url).is_none() {
            return Err("Only HTTP and HTTPS navigation is supported".into());
        }
        // WebView2 can preconnect before NavigationStarting. Reject host-issued
        // navigation before handing the URL to the engine as well as in callbacks.
        if !self.tls_ports.borrow_mut().admit(url) {
            return Err(TLS_PORT_BLOCKED.into());
        }
        self.reset_auth_attempts();
        unsafe { self.webview.Navigate(&HSTRING::from(url)) }
            .map_err(|error| format!("cannot navigate to {}: {error}", diagnostic_origin(url)))
    }

    pub fn go_back(&self) {
        self.reset_auth_attempts();
        unsafe {
            let _ = self.webview.GoBack();
        }
    }

    pub fn go_forward(&self) {
        self.reset_auth_attempts();
        unsafe {
            let _ = self.webview.GoForward();
        }
    }

    pub fn reload(&self) {
        self.reset_auth_attempts();
        unsafe {
            let _ = self.webview.Reload();
        }
    }

    pub fn stop(&self) {
        unsafe {
            let _ = self.webview.Stop();
        }
    }

    pub fn set_zoom(&self, factor: f32) {
        let factor = factor.clamp(MIN_ZOOM, MAX_ZOOM) as f64;
        unsafe {
            let _ = self.controller.SetZoomFactor(factor);
        }
    }

    /// Steps the page search and reports whether it landed on a match.
    ///
    /// `window.find` is the only search primitive a page exposes without a
    /// find-bar UI of its own; WebView2's native `Find` API needs a newer
    /// runtime than the one this host accepts, and a missing runtime must not
    /// turn into a missing feature.
    pub fn find(
        &self,
        query: &str,
        forward: bool,
        match_case: bool,
        emit: &Emitter,
    ) -> Result<(), String> {
        if query.is_empty() {
            return self.find_stop();
        }
        // Arguments: text, case sensitive, backwards, wrap around, whole word.
        let script = format!(
            "String(window.find({}, {}, {}, true, false))",
            js_string(query),
            if match_case { "true" } else { "false" },
            if forward { "false" } else { "true" },
        );
        let done = emit.clone();
        let handler = ExecuteScriptCompletedHandler::create(Box::new(move |error, result| {
            if error.is_ok() {
                // The script returns a JS string, so the callback hands back its
                // JSON encoding: `"true"` rather than a boolean.
                done.send(BrowserEvent::FindResult {
                    found: result.contains("true"),
                });
            }
            Ok(())
        }));
        unsafe { self.webview.ExecuteScript(&HSTRING::from(script), &handler) }
            .map_err(|error| format!("cannot search the page: {error}"))
    }

    /// Writes the connection's identity and secret into the page's login form.
    ///
    /// One-shot by design: the script is built here, run once and discarded, and
    /// the only thing that comes back is a flag string. The page therefore has no
    /// channel to ask for the secret — it can only read what a user would have
    /// typed, which is exactly what a login form is for.
    pub fn fill_login(
        &self,
        token: u64,
        username: &str,
        password: &str,
        submit: bool,
        emit: &Emitter,
    ) -> Result<(), String> {
        let script = fill_login_script(username, password, submit);
        // The secret lives in this string until the engine has copied it.
        let script = zeroize::Zeroizing::new(script);
        let done = emit.clone();
        let handler = ExecuteScriptCompletedHandler::create(Box::new(move |error, result| {
            let report = if error.is_ok() {
                FillReport::parse(&result)
            } else {
                FillReport::failed("script_error")
            };
            match report.error {
                Some(code) => done.send(BrowserEvent::LoginFillFailed { token, code }),
                None => done.send(BrowserEvent::LoginFilled {
                    token,
                    filled_username: report.filled_username,
                    filled_password: report.filled_password,
                    submitted: report.submitted,
                }),
            }
            Ok(())
        }));
        unsafe {
            self.webview
                .ExecuteScript(&HSTRING::from(script.as_str()), &handler)
        }
        .map_err(|error| format!("cannot fill the page form: {error}"))
    }

    /// Clears a previous search highlight by collapsing the selection.
    pub fn find_stop(&self) -> Result<(), String> {
        let script = "window.getSelection()?.removeAllRanges()";
        unsafe {
            self.webview.ExecuteScript(
                &HSTRING::from(script),
                &ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(()))),
            )
        }
        .map_err(|error| format!("cannot clear the page search: {error}"))
    }

    pub fn focus(&self, window: HWND) {
        unsafe {
            let _ = SetFocus(Some(window));
            let _ = self
                .controller
                .MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
        }
    }

    /// Replaces the shortcuts the application owns while the page has focus.
    pub fn set_accelerators(&self, keys: Vec<nyaterm_native_protocol::browser::Accelerator>) {
        self.accelerators.replace(keys);
    }

    /// Hands the keyboard focus back to the application's window.
    ///
    /// [`Self::focus`] moves the platform focus into the page, and hiding the
    /// view afterwards does not move it out again: the container keeps the focus
    /// while invisible, so the application stops receiving keys even though it
    /// looks focused. `SetFocus` only accepts a window that belongs to the
    /// calling thread, and the application window belongs to another process, so
    /// the two input queues are attached for the duration of the call.
    pub fn blur(&self, container: HWND, parent: HWND) {
        unsafe {
            // Focus may already belong to a different pane by the time IPC
            // arrives. WebView2 can focus a descendant in another process,
            // so inspect the foreground queue before attaching input threads.
            let mut info = GUITHREADINFO {
                cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            if GetGUIThreadInfo(0, &mut info).is_ok()
                && !info.hwndFocus.0.is_null()
                && info.hwndFocus != container
                && !IsChild(container, info.hwndFocus).as_bool()
            {
                return;
            }
            let root = GetAncestor(parent, GA_ROOT);
            let target = if root.0.is_null() { parent } else { root };
            let own = GetCurrentThreadId();
            let owner = GetWindowThreadProcessId(target, None);
            let attached =
                owner != 0 && owner != own && AttachThreadInput(own, owner, true).as_bool();
            let _ = SetFocus(Some(target));
            if attached {
                let _ = AttachThreadInput(own, owner, false);
            }
        }
    }

    /// Closes the controller. WebView2 keeps browser processes alive until this
    /// runs, which is the whole reason a tab that "closed" can still show up in
    /// the task manager.
    pub fn close(&mut self) {
        self.suspension.close();
        unsafe {
            let _ = self.controller.Close();
        }
    }

    /// Settings every view gets, whatever the debug flags say.
    fn configure_settings(&self) {
        let Ok(settings) = (unsafe { self.webview.Settings() }) else {
            return;
        };
        unsafe {
            // A failed load normally paints WebView2's own "can't reach this
            // page" document. When the application retries — which it does for
            // a console that was asleep, and for a challenge it could not answer
            // yet — that document is replaced a moment later, and the user sees
            // the page reload by itself. The application draws its own failures,
            // so the built-in page only ever appears as a flicker.
            let _ = settings.SetIsBuiltInErrorPageEnabled(false);
        }
    }

    fn restrict_settings(&self) {
        let Ok(settings) = (unsafe { self.webview.Settings() }) else {
            return;
        };
        unsafe {
            let _ = settings.SetAreDevToolsEnabled(false);
        }
    }

    /// Forwards the combinations the application owns while a page has focus.
    ///
    /// A webview is a child window with its own keyboard handling, so a
    /// keystroke that reaches it never reaches the application: without this,
    /// `Ctrl+Tab` does nothing and `Ctrl+W` closes nothing, and the only way out
    /// of a page is the mouse. Only the combinations the application defines are
    /// taken — typing, IME and the page's own shortcuts must pass through.
    fn attach_accelerator_keys(&self, emit: Emitter) {
        let mut token = 0;
        let accelerators = self.accelerators.clone();
        let handler = AcceleratorKeyPressedEventHandler::create(Box::new(move |_sender, args| {
            let Some(args) = args else { return Ok(()) };
            let mut key = 0u32;
            if unsafe { args.VirtualKey(&mut key) }.is_err() {
                return Ok(());
            }
            let mut modifiers = 0;
            unsafe {
                // The key is being pressed, so the modifiers are down right now.
                if GetKeyState(VK_CONTROL.0 as i32) < 0 {
                    modifiers |= nyaterm_native_protocol::browser::modifier::CTRL;
                }
                if GetKeyState(VK_SHIFT.0 as i32) < 0 {
                    modifiers |= nyaterm_native_protocol::browser::modifier::SHIFT;
                }
                if GetKeyState(VK_MENU.0 as i32) < 0 {
                    modifiers |= nyaterm_native_protocol::browser::modifier::ALT;
                }
            }
            if !accelerators.owns(key, modifiers) {
                return Ok(());
            }
            // Taken, so the page never sees it: a console page would otherwise
            // open its own tab or swallow the keystroke entirely. This also
            // covers the release and the autorepeats of a taken combination,
            // which must not reach the page either.
            unsafe {
                let _ = args.SetHandled(true);
            }
            if !forwards_shortcut(&args) {
                return Ok(());
            }
            emit.send(BrowserEvent::AcceleratorKey { key, modifiers });
            Ok(())
        }));
        if let Err(error) = unsafe {
            self.controller
                .add_AcceleratorKeyPressed(&handler, &mut token)
        } {
            eprintln!("cannot forward application shortcuts: {error}");
        }
    }

    /// Accepts the certificates this webview would otherwise refuse.
    ///
    /// `ServerCertificateErrorDetected` is the documented hook: it fires before
    /// the navigation is committed, and answering `ALWAYS_ALLOW` turns what
    /// would be a blank error page into the login screen of a device that only
    /// ever shipped a self-signed certificate. Best effort by design — a runtime
    /// predating WebView2 1.0.1466 has no such event, and the page then fails
    /// exactly as it would have without the setting.
    pub fn trust_certificate(&mut self, origin: String, fingerprint: String) {
        let mut policy = self.certificate.lock().unwrap_or_else(|e| e.into_inner());
        if policy.approve(origin, fingerprint) {
            drop(policy);
            unsafe {
                let _ = self.webview.Reload();
            }
        }
    }

    fn observe_certificates(&self, legacy_allow: bool, emit: Emitter) -> Result<(), String> {
        let webview = self
            .webview
            .cast::<ICoreWebView2_14>()
            .map_err(|_| "Update WebView2 to support certificate policy")?;
        let origin = self.origin.clone();
        let policy = self.certificate.clone();
        let mut token = 0;
        let handler =
            ServerCertificateErrorDetectedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else {
                    return Ok(());
                };
                // Fail closed even if retrieving or decoding the presented
                // certificate fails before we can display its fingerprint.
                unsafe {
                    args.SetAction(COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_CANCEL)?;
                }
                let mut uri = PWSTR::null();
                unsafe {
                    args.RequestUri(&mut uri)?;
                }
                let target = take_pwstr(uri);
                let Some(target_origin) = Origin::parse(&target) else {
                    return Ok(());
                };
                let certificate = unsafe { args.ServerCertificate()? };
                let mut pem = PWSTR::null();
                unsafe {
                    certificate.ToPemEncoding(&mut pem)?;
                }
                let Some(fingerprint) = crate::certificate::fingerprint(&take_pwstr(pem)) else {
                    return Ok(());
                };
                let mut policy = policy.lock().unwrap_or_else(|e| e.into_inner());
                if (legacy_allow && origin.allows(&target))
                    || policy.allows(target_origin.as_str(), &fingerprint)
                {
                    unsafe {
                        args.SetAction(COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_ALWAYS_ALLOW)?;
                    }
                } else {
                    policy.reject(target_origin.as_str().into(), fingerprint.clone());
                    unsafe {
                        args.SetAction(COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_CANCEL)?;
                    }
                    emit.send(BrowserEvent::CertificateRejected {
                        origin: target_origin.as_str().into(),
                        fingerprint,
                    });
                }
                Ok(())
            }));
        unsafe { webview.add_ServerCertificateErrorDetected(&handler, &mut token) }
            .map_err(|_| "Cannot install browser certificate policy".into())
    }

    fn attach_tls_port_policy(
        &self,
        environment: &ICoreWebView2Environment,
        emit: Emitter,
    ) -> Result<(), String> {
        let install = || -> windows::core::Result<()> {
            let policy = self.tls_ports.clone();
            let environment = environment.clone();
            let handler = WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else {
                    return Ok(());
                };
                let request = unsafe { args.Request()? };
                let mut uri = PWSTR::null();
                unsafe {
                    request.Uri(&mut uri)?;
                }
                if !policy.borrow_mut().admit(&take_pwstr(uri)) {
                    let response = unsafe {
                        environment.CreateWebResourceResponse(
                            None::<&windows::Win32::System::Com::IStream>,
                            403,
                            windows::core::w!("Forbidden"),
                            windows::core::w!("Content-Length: 0"),
                        )?
                    };
                    unsafe {
                        args.SetResponse(&response)?;
                    }
                    emit.send(BrowserEvent::ActionBlocked {
                        action: TLS_PORT_BLOCKED.into(),
                    });
                }
                Ok(())
            }));
            let mut token = 0;
            unsafe {
                self.webview
                    .add_WebResourceRequested(&handler, &mut token)?;
                self.webview
                    .cast::<ICoreWebView2_22>()?
                    .AddWebResourceRequestedFilterWithRequestSourceKinds(
                        windows::core::w!("*"),
                        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
                        COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
                    )?;
            }
            Ok(())
        };
        install().map_err(|_| "Update WebView2 to enforce certificate port isolation".into())
    }

    fn attach_policy(&self, emit: Emitter) -> Result<(), String> {
        let install = || -> windows::core::Result<()> {
            let mut token = 0;
            let permission_emit = emit.clone();
            let handler = PermissionRequestedEventHandler::create(Box::new(move |_, args| {
                if let Some(args) = args {
                    unsafe {
                        args.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY)?;
                    }
                }
                permission_emit.send(BrowserEvent::ActionBlocked {
                    action: "page permission".into(),
                });
                Ok(())
            }));
            unsafe {
                self.webview.add_PermissionRequested(&handler, &mut token)?;
            }
            let popup_emit = emit.clone();
            let handler = NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
                if let Some(args) = args {
                    unsafe {
                        args.SetHandled(true)?;
                    }
                }
                popup_emit.send(BrowserEvent::ActionBlocked {
                    action: "new window".into(),
                });
                Ok(())
            }));
            unsafe {
                self.webview.add_NewWindowRequested(&handler, &mut token)?;
            }
            let download_emit = emit.clone();
            let handler = DownloadStartingEventHandler::create(Box::new(move |_, args| {
                if let Some(args) = args {
                    unsafe {
                        args.SetCancel(true)?;
                        args.SetHandled(true)?;
                    }
                }
                download_emit.send(BrowserEvent::ActionBlocked {
                    action: "download".into(),
                });
                Ok(())
            }));
            unsafe {
                self.webview
                    .cast::<ICoreWebView2_4>()?
                    .add_DownloadStarting(&handler, &mut token)?;
            }
            let handler =
                LaunchingExternalUriSchemeEventHandler::create(Box::new(move |_, args| {
                    if let Some(args) = args {
                        unsafe {
                            args.SetCancel(true)?;
                        }
                    }
                    emit.send(BrowserEvent::ActionBlocked {
                        action: "external application".into(),
                    });
                    Ok(())
                }));
            unsafe {
                self.webview
                    .cast::<ICoreWebView2_18>()?
                    .add_LaunchingExternalUriScheme(&handler, &mut token)?;
            }
            Ok(())
        };
        install().map_err(|_| {
            "WebView2 runtime is too old to enforce browser policy; update WebView2".into()
        })
    }

    fn attach_events(&mut self, emit: Emitter) -> Result<(), String> {
        let mut token = 0;
        let title_emit = emit.clone();
        let handler = DocumentTitleChangedEventHandler::create(Box::new(move |sender, _args| {
            if let Some(sender) = sender {
                let mut title = PWSTR::null();
                if unsafe { sender.DocumentTitle(&mut title) }.is_ok() {
                    title_emit.send(BrowserEvent::TitleChanged {
                        title: take_pwstr(title),
                    });
                }
            }
            Ok(())
        }));
        unsafe { self.webview.add_DocumentTitleChanged(&handler, &mut token) }
            .map_err(|error| format!("cannot observe page titles: {error}"))?;

        let mut token = 0;
        let source_emit = emit.clone();
        let handler = SourceChangedEventHandler::create(Box::new(move |sender, _args| {
            if let Some(url) = sender.as_ref().and_then(page_source) {
                source_emit.send(BrowserEvent::UrlChanged { url });
            }
            Ok(())
        }));
        unsafe { self.webview.add_SourceChanged(&handler, &mut token) }
            .map_err(|error| format!("cannot observe page addresses: {error}"))?;

        let mut token = 0;
        let starting_emit = emit.clone();
        let tls_ports = self.tls_ports.clone();
        let handler = NavigationStartingEventHandler::create(Box::new(move |_sender, args| {
            let Some(args) = args else {
                return Ok(());
            };
            let mut navigation = 0;
            unsafe {
                args.NavigationId(&mut navigation)?;
            }
            let url = Some(args.clone())
                .and_then(|args| {
                    let mut uri = PWSTR::null();
                    unsafe { args.Uri(&mut uri) }.ok().map(|()| uri)
                })
                .map(take_pwstr)
                .unwrap_or_default();
            if Origin::parse(&url).is_none() {
                unsafe {
                    args.SetCancel(true)?;
                }
                starting_emit.send(BrowserEvent::ActionBlocked {
                    action: "non-HTTP navigation".into(),
                });
                return Ok(());
            }
            if !tls_ports.borrow_mut().admit(&url) {
                unsafe {
                    args.SetCancel(true)?;
                }
                starting_emit.send(BrowserEvent::ActionBlocked {
                    action: TLS_PORT_BLOCKED.into(),
                });
                return Ok(());
            }
            starting_emit.send(BrowserEvent::LoadingStarted { url, navigation });
            Ok(())
        }));
        unsafe { self.webview.add_NavigationStarting(&handler, &mut token) }
            .map_err(|error| format!("cannot observe navigation: {error}"))?;

        let mut token = 0;
        // WebView2 can complete a 401 navigation before asking for credentials,
        // then start a new navigation for the retry. Keep the budget across
        // those events until success or an explicit host navigation.
        let finished_attempts = Arc::clone(&self.auth_attempts);
        let finished_emit = emit.clone();
        let suspension_activity = self.suspension.activity_handle();
        let handler = NavigationCompletedEventHandler::create(Box::new(move |sender, args| {
            suspension_activity.signal();
            let url = sender.as_ref().and_then(page_source).unwrap_or_default();
            let mut navigation = 0;
            let (success, error) = match args {
                Some(args) => {
                    unsafe {
                        args.NavigationId(&mut navigation)?;
                    }
                    let mut flag = BOOL(0);
                    let success = unsafe { args.IsSuccess(&mut flag) }.is_ok() && flag.as_bool();
                    // A named failure the application can explain, rather
                    // than the runtime's numeric status.
                    let error = if success {
                        None
                    } else {
                        let mut status = COREWEBVIEW2_WEB_ERROR_STATUS(0);
                        unsafe { args.WebErrorStatus(&mut status) }.ok().map(|()| {
                            nyaterm_native_protocol::browser::web_error_code(status.0).to_string()
                        })
                    };
                    (success, error)
                }
                None => (false, None),
            };
            if success && let Ok(mut attempts) = finished_attempts.lock() {
                *attempts = 0;
            }
            finished_emit.send(BrowserEvent::LoadingFinished {
                url,
                navigation,
                success,
                error,
            });
            Ok(())
        }));
        unsafe { self.webview.add_NavigationCompleted(&handler, &mut token) }
            .map_err(|error| format!("cannot observe navigation results: {error}"))?;

        let mut token = 0;
        let history_emit = emit.clone();
        let handler = HistoryChangedEventHandler::create(Box::new(move |sender, _args| {
            if let Some(sender) = sender {
                let mut back = BOOL(0);
                let mut forward = BOOL(0);
                let can_back = unsafe { sender.CanGoBack(&mut back) }.is_ok() && back.as_bool();
                let can_forward =
                    unsafe { sender.CanGoForward(&mut forward) }.is_ok() && forward.as_bool();
                history_emit.send(BrowserEvent::HistoryChanged {
                    can_back,
                    can_forward,
                });
            }
            Ok(())
        }));
        unsafe { self.webview.add_HistoryChanged(&handler, &mut token) }
            .map_err(|error| format!("cannot observe page history: {error}"))?;

        let mut token = 0;
        let failed_emit = emit;
        let handler = ProcessFailedEventHandler::create(Box::new(move |_sender, args| {
            let reason = match args {
                Some(args) => {
                    let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND(0);
                    unsafe { args.ProcessFailedKind(&mut kind) }
                        .ok()
                        // A name rather than the enum's debug form: the
                        // application localizes these, and
                        // `COREWEBVIEW2_PROCESS_FAILED_KIND(0)` is not a
                        // sentence anybody can act on.
                        .map(|()| {
                            nyaterm_native_protocol::browser::error::process_failed_code(kind.0)
                        })
                        .unwrap_or(nyaterm_native_protocol::browser::error::UNKNOWN_PROCESS_EXITED)
                }
                None => nyaterm_native_protocol::browser::error::UNKNOWN_PROCESS_EXITED,
            };
            failed_emit.send(BrowserEvent::ProcessFailed {
                reason: reason.to_string(),
            });
            Ok(())
        }));
        unsafe { self.webview.add_ProcessFailed(&handler, &mut token) }
            .map_err(|error| format!("cannot observe page failures: {error}"))?;

        Ok(())
    }
}

/// Whether one `AcceleratorKeyPressed` event should run the application action.
///
/// WebView2 raises the event for the release of an accelerator as well as for
/// the press, and again for every autorepeat while the key is held. A single
/// `Ctrl+Shift+P` therefore arrives twice, which the application sees as the
/// action running twice — a quick-switch pane that closes and reopens. Only the
/// press that is not a repeat may be forwarded; the reads cannot fail for an
/// event this interface raises, and swallowing the action would be worse than
/// forwarding it if they somehow did.
fn forwards_shortcut(args: &ICoreWebView2AcceleratorKeyPressedEventArgs) -> bool {
    let mut kind = COREWEBVIEW2_KEY_EVENT_KIND::default();
    let mut status = COREWEBVIEW2_PHYSICAL_KEY_STATUS::default();
    unsafe {
        if args.KeyEventKind(&mut kind).is_err() || args.PhysicalKeyStatus(&mut status).is_err() {
            return true;
        }
    }
    forwards_key_event(kind, status.WasKeyDown.as_bool())
}

/// The filter itself, split out so the event-kind mapping is testable.
fn forwards_key_event(kind: COREWEBVIEW2_KEY_EVENT_KIND, was_key_down: bool) -> bool {
    let press = kind == COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN
        || kind == COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN;
    press && !was_key_down
}

/// Address of the page, read through the out-parameter getter WebView2 exposes.
fn page_source(webview: &ICoreWebView2) -> Option<String> {
    let mut source = PWSTR::null();
    unsafe { webview.Source(&mut source) }.ok()?;
    Some(take_pwstr(source))
}

/// Installed runtime version, for logs and for the editor's "degraded" notice.
fn runtime_version() -> String {
    let mut version = PWSTR::null();
    match unsafe { GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), &mut version) } {
        Ok(()) => take_pwstr(version),
        Err(_) => String::new(),
    }
}

fn create_environment(
    user_data: &Path,
    proxy: Option<&str>,
) -> Result<ICoreWebView2Environment, String> {
    let options = CoreWebView2EnvironmentOptions::default();
    if let Some(proxy) = proxy {
        let proxy = nyaterm_native_protocol::browser::policy::proxy_endpoint(proxy)
            .ok_or("Invalid browser proxy endpoint")?;
        // Environment-level: every page in this helper uses the tunnel, which is
        // exactly what a per-connection proxy needs and what a shared browser
        // process could not express.
        unsafe {
            options.set_additional_browser_arguments(format!(
                "--proxy-server={proxy} --proxy-bypass-list=<-loopback>"
            ));
        }
    }
    let options: ICoreWebView2EnvironmentOptions = options.into();
    let folder = HSTRING::from(user_data.to_string_lossy().to_string());
    let (sender, receiver) = std::sync::mpsc::channel();
    CreateCoreWebView2EnvironmentCompletedHandler::wait_for_async_operation(
        Box::new(move |handler| unsafe {
            CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), &folder, &options, &handler)
                .map_err(webview2_com::Error::WindowsError)
        }),
        Box::new(move |error, environment| {
            error?;
            let environment = environment
                .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_POINTER))?;
            let _ = sender.send(environment);
            Ok(())
        }),
    )
    .map_err(describe_webview2_error)?;
    receiver
        .recv()
        .map_err(|_| "the WebView2 environment was never delivered".to_string())
}

fn create_controller(
    environment: &ICoreWebView2Environment,
    window: HWND,
) -> Result<ICoreWebView2Controller, String> {
    let (sender, receiver) = std::sync::mpsc::channel();
    let environment = environment.clone();
    CreateCoreWebView2ControllerCompletedHandler::wait_for_async_operation(
        Box::new(move |handler| unsafe {
            environment
                .CreateCoreWebView2Controller(window, &handler)
                .map_err(webview2_com::Error::WindowsError)
        }),
        Box::new(move |error, controller| {
            error?;
            let controller = controller
                .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_POINTER))?;
            let _ = sender.send(controller);
            Ok(())
        }),
    )
    .map_err(describe_webview2_error)?;
    receiver
        .recv()
        .map_err(|_| "the WebView2 controller was never delivered".to_string())
}

/// Turns the WebView2 failure into something a user can act on.
///
/// The overwhelmingly common cause is a missing Evergreen runtime on a Windows
/// 10 machine that never installed Edge, so it is named explicitly instead of
/// surfacing as a bare `HRESULT`.
fn describe_webview2_error(error: webview2_com::Error) -> String {
    let text = error.to_string();
    if text.contains("0x8007") || text.to_lowercase().contains("class not registered") {
        return format!(
            "the WebView2 runtime is missing or damaged ({text}); install the Microsoft Edge WebView2 Evergreen Runtime"
        );
    }
    format!("WebView2 could not start: {text}")
}

/// The `WWW-Authenticate` value the server sent with this challenge.
fn read_challenge(args: &ICoreWebView2BasicAuthenticationRequestedEventArgs) -> String {
    let mut challenge = PWSTR::null();
    unsafe { args.Challenge(&mut challenge) }
        .ok()
        .map(|()| take_pwstr(challenge))
        .unwrap_or_default()
}

/// The first scheme token of a `WWW-Authenticate` challenge.
///
/// `Basic realm="x"` becomes `basic`. A server may offer several schemes in one
/// header; the first is the one the browser will try, and the only one worth
/// reporting when it cannot be answered with a password.
fn challenge_scheme(challenge: &str) -> String {
    challenge
        .split(|character: char| character.is_whitespace() || character == ',')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

/// Quotes a string as a JavaScript literal.
///
/// Only the escapes that actually change meaning are emitted: the script is
/// built on the helper thread and must survive a page title containing quotes,
/// backslashes or a newline without becoming a syntax error.
fn js_string(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('"');
    for ch in text.chars() {
        match ch {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\t' => quoted.push_str("\\t"),
            ch if (ch as u32) < 0x20 => quoted.push(' '),
            ch => quoted.push(ch),
        }
    }
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod accelerator_event_tests {
    use super::forwards_key_event;
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN, COREWEBVIEW2_KEY_EVENT_KIND_KEY_UP,
        COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN, COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_UP,
    };

    #[test]
    fn one_press_forwards_once_and_its_release_forwards_nothing() {
        // The failure this guards: WebView2 raises the event for the release
        // too, so Ctrl+Shift+P ran the action twice and the pane closed and
        // reopened.
        assert!(forwards_key_event(
            COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN,
            false
        ));
        assert!(!forwards_key_event(
            COREWEBVIEW2_KEY_EVENT_KIND_KEY_UP,
            true
        ));
    }

    #[test]
    fn a_held_key_forwards_only_its_first_press() {
        assert!(forwards_key_event(
            COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN,
            false
        ));
        assert!(
            !forwards_key_event(COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN, true),
            "an autorepeat must not run the action again"
        );
    }

    #[test]
    fn alt_combinations_count_as_presses() {
        assert!(forwards_key_event(
            COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN,
            false
        ));
        assert!(!forwards_key_event(
            COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_UP,
            true
        ));
    }
}
