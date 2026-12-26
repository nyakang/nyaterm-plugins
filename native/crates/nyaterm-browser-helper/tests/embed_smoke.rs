//! End-to-end probe: a real WebView2 host loading a real page.
//!
//! Unit tests can prove the protocol and the supervisor, but not that a
//! webview actually attaches to a window and paints. This test starts a tiny
//! HTTP server on loopback, runs the helper against it, and waits for the three
//! events that can only come from a live engine: `Ready`, a successful
//! navigation, and the document title the page itself declares.
//!
//! It needs a desktop session and the WebView2 Evergreen runtime, both of which
//! the Windows CI image has. When either is missing the test reports why instead
//! of failing somewhere inside COM.

#![cfg(any(windows, target_os = "linux"))]

use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use nyaterm_native_protocol::browser::{
    BrowserCommand, BrowserEvent, PROTOCOL_VERSION, PhysicalRect,
};
mod support;
use support::Helper as BrowserHelper;

const PAGE_TITLE: &str = "NyaTerm Browser Probe";

/// Serves loopback requests until the server guard is dropped, including reloads
/// and the runtime's optional favicon requests.
fn serve_pages() -> (String, support::Server) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
    let address = listener.local_addr().expect("local address");
    listener.set_nonblocking(true).unwrap();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped = stop.clone();
    let handle = thread::spawn(move || {
        while !stopped.load(std::sync::atomic::Ordering::Acquire) {
            serve_one(&listener);
            thread::sleep(Duration::from_millis(10));
        }
    });
    (
        format!("http://{address}/"),
        support::Server {
            stop,
            handle: Some(handle),
        },
    )
}

fn serve_one(listener: &TcpListener) {
    let Ok((mut stream, _)) = listener.accept() else {
        return;
    };
    {
        stream
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut request = [0u8; 4096];
        let _ = stream.read(&mut request);
        let content = if request.starts_with(b"GET /login ") {
            r#"<form><input id="user"><input id="secret" type="password"></form>
            <script>
              document.getElementById("secret").onchange = function () {
                if (document.getElementById("user").value === "__NYA_PASSWORD__" &&
                    this.value === 'sample__NYA_SUBMIT__"\\猫') {
                  document.title = "values verified";
                }
              };
            </script>"#
        } else if request.starts_with(b"GET /error ") {
            r#"<script>document.querySelectorAll = () => { throw new Error(); };</script>"#
        } else {
            "<h1>browser helper probe</h1>"
        };
        let body = format!(
            "<!doctype html><html><head><meta charset=\"utf-8\"><title>{PAGE_TITLE}</title></head>\
             <body>{content}</body></html>"
        );
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    }
}

fn helper_executable() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_nyaterm-browser-helper"))
}

fn spawn_helper(profile: &str) -> BrowserHelper {
    BrowserHelper::spawn(helper_executable(), profile)
}

#[derive(Default)]
struct Observed {
    ready: Option<(u32, String)>,
    loaded: Option<(String, bool, Option<String>)>,
    title: Option<String>,
    fatal: Option<String>,
}

impl Observed {
    fn absorb(&mut self, event: BrowserEvent) {
        match event {
            BrowserEvent::Ready {
                protocol, runtime, ..
            } => self.ready = Some((protocol, runtime)),
            BrowserEvent::LoadingFinished {
                url,
                success,
                error,
                ..
            } => self.loaded = Some((url, success, error)),
            BrowserEvent::TitleChanged { title } => self.title = Some(title),
            BrowserEvent::Fatal { code, message } => {
                self.fatal = Some(format!("{code}: {message}"))
            }
            _ => {}
        }
    }

    fn settled(&self) -> bool {
        self.fatal.is_some() || (self.ready.is_some() && self.loaded.is_some())
    }

    fn title_matches(&self) -> bool {
        self.title.as_deref() == Some(PAGE_TITLE)
    }
}

#[test]
fn a_browser_helper_loads_a_page_and_reports_its_title() {
    let (url, server) = serve_pages();
    let mut helper = spawn_helper("load");
    helper
        .send(BrowserCommand::Initialize {
            protocol: PROTOCOL_VERSION,
            origin_url: url.clone(),
            url: url.clone(),
            rect: PhysicalRect::new(0, 0, 1024, 720),
            scale_milli: 1000,
        })
        .expect("send Initialize");

    let deadline = Instant::now() + Duration::from_secs(45);
    let mut observed = Observed::default();
    while Instant::now() < deadline {
        for event in helper.drain_events() {
            observed.absorb(event);
        }
        if observed.settled() && observed.title_matches() {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }

    helper.shutdown();
    drop(server);

    if let Some(fatal) = observed.fatal.as_deref() {
        panic!("the helper refused to start a webview: {fatal}");
    }
    let (protocol, runtime) = observed.ready.as_ref().unwrap_or_else(|| {
        panic!("no Ready event within the deadline; is the WebView2 runtime installed?")
    });
    assert_eq!(*protocol, PROTOCOL_VERSION);
    assert!(!runtime.is_empty(), "the runtime version is reported");
    let (loaded_url, success, error) = observed
        .loaded
        .as_ref()
        .expect("a navigation result")
        .clone();
    assert_eq!(loaded_url, url);
    assert!(success, "navigation failed: {error:?}");
    assert!(
        observed.title_matches(),
        "expected the page title, got {:?}",
        observed.title
    );
    assert!(
        helper.is_closed() || !helper.poll_exit(),
        "the helper must be gone after shutdown"
    );
}

#[test]
fn hiding_a_view_suspends_it_and_resuming_keeps_the_page() {
    let (url, server) = serve_pages();
    let mut helper = spawn_helper("suspend");
    helper
        .send(BrowserCommand::Initialize {
            protocol: PROTOCOL_VERSION,
            origin_url: url.clone(),
            url: url.clone(),
            rect: PhysicalRect::new(0, 0, 800, 600),
            scale_milli: 1000,
        })
        .expect("send Initialize");

    let deadline = Instant::now() + Duration::from_secs(45);
    // Ready announces the controller before the initial Navigate call. Suspending
    // at that point races the first navigation and can leave Reload targeting
    // about:blank, which the helper's HTTP-only policy correctly refuses.
    let mut observed = Observed::default();
    while Instant::now() < deadline {
        for event in helper.drain_events() {
            observed.absorb(event);
        }
        if observed.fatal.is_some() || (observed.settled() && observed.title_matches()) {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        observed.fatal.is_none(),
        "helper failed: {:?}",
        observed.fatal
    );
    assert!(observed.ready.is_some(), "the helper never became ready");
    let (loaded_url, success, error) = observed.loaded.expect("initial page navigation completed");
    assert_eq!(loaded_url, url);
    assert!(success, "initial navigation failed: {error:?}");
    assert_eq!(observed.title.as_deref(), Some(PAGE_TITLE));

    helper
        .send(BrowserCommand::SetVisible { visible: false })
        .expect("hide the view");
    #[cfg(windows)]
    let suspended = wait_for(&mut helper, Duration::from_secs(10), |event| {
        matches!(event, BrowserEvent::Suspended { suspended: true })
    });
    #[cfg(windows)]
    assert!(suspended, "hiding a view must suspend it");

    helper
        .send(BrowserCommand::SetVisible { visible: true })
        .expect("show the view");
    #[cfg(windows)]
    let resumed = wait_for(&mut helper, Duration::from_secs(10), |event| {
        matches!(event, BrowserEvent::Suspended { suspended: false })
    });
    #[cfg(windows)]
    assert!(resumed, "showing a view must resume it");

    // Exercise show overtaking the asynchronous suspension callback as well.
    for _ in 0..4 {
        helper
            .send(BrowserCommand::SetVisible { visible: false })
            .unwrap();
        helper
            .send(BrowserCommand::SetVisible { visible: true })
            .unwrap();
    }
    // Search executes JavaScript in the retained document, so it proves the
    // resumed page is usable before an explicit reload could hide a failure.
    helper
        .send(BrowserCommand::Find {
            query: "browser helper probe".into(),
            forward: true,
            match_case: true,
        })
        .expect("search the retained page");
    assert!(
        wait_for(&mut helper, Duration::from_secs(10), |event| {
            matches!(event, BrowserEvent::FindResult { found: true })
        }),
        "the resumed document must remain usable without reloading"
    );

    // An explicit reload must also navigate successfully after resume.
    helper
        .send(BrowserCommand::Reload)
        .expect("reload after resume");
    let reloaded = wait_for(
        &mut helper,
        Duration::from_secs(20),
        |event| matches!(event, BrowserEvent::LoadingFinished { url: loaded_url, success: true, .. } if loaded_url == &url),
    );
    assert!(reloaded, "the page must still load after being resumed");

    helper.shutdown();
    drop(server);
}

fn wait_for(
    helper: &mut BrowserHelper,
    timeout: Duration,
    predicate: impl Fn(&BrowserEvent) -> bool,
) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        for event in helper.drain_events() {
            // Policy probes can explicitly expect a rejected action.
            if predicate(&event) {
                return true;
            }
            match &event {
                BrowserEvent::Fatal { code, message } => {
                    panic!("helper failed during the suspend probe: {code}: {message}");
                }
                BrowserEvent::ActionBlocked { action } => {
                    panic!("suspend probe action was blocked: {action}");
                }
                BrowserEvent::LoadingFinished {
                    success: false,
                    error,
                    ..
                } => panic!("suspend probe navigation failed: {error:?}"),
                _ => {}
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    false
}

#[test]
fn tls_navigation_to_another_port_is_blocked_before_network_access() {
    let (url, _server) = serve_pages();
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    target.set_nonblocking(true).unwrap();
    let mut helper = spawn_helper("tls-port");
    helper
        .send(BrowserCommand::Initialize {
            protocol: PROTOCOL_VERSION,
            origin_url: "https://127.0.0.1/".into(),
            url,
            rect: PhysicalRect::new(0, 0, 800, 600),
            scale_milli: 1000,
        })
        .unwrap();
    assert!(wait_for(
        &mut helper,
        Duration::from_secs(45),
        |event| matches!(event, BrowserEvent::LoadingFinished { success: true, .. })
    ));
    helper
        .send(BrowserCommand::Navigate {
            url: format!("https://{}/", target.local_addr().unwrap()),
        })
        .unwrap();
    assert!(wait_for(
        &mut helper,
        Duration::from_secs(10),
        |event| matches!(event, BrowserEvent::ActionBlocked { action } if action.contains("TLS port"))
    ));
    assert_eq!(
        target.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    helper.shutdown();
}

#[test]
fn login_fill_replies_to_each_request_and_preserves_literal_credentials() {
    let (url, _server) = serve_pages();
    let mut helper = spawn_helper("fill");
    let fill = |token| BrowserCommand::FillLogin {
        token,
        username: "__NYA_PASSWORD__".into(),
        password: "sample__NYA_SUBMIT__\"\\猫".into(),
        submit: false,
    };
    let wait = Duration::from_secs(30);
    let failed = |helper: &mut BrowserHelper, token, expected: &str| {
        helper.send(fill(token)).unwrap();
        assert!(wait_for(helper, wait, |event| matches!(event,
            BrowserEvent::LoginFillFailed { token: reply, code } if *reply == token && code == expected)));
    };
    failed(&mut helper, 1, "script_error");
    helper
        .send(BrowserCommand::Initialize {
            protocol: PROTOCOL_VERSION,
            origin_url: url.clone(),
            url: url.clone(),
            rect: PhysicalRect::new(0, 0, 1024, 720),
            scale_milli: 1000,
        })
        .unwrap();
    let loaded =
        |event: &BrowserEvent| matches!(event, BrowserEvent::LoadingFinished { success: true, .. });
    assert!(wait_for(&mut helper, wait, loaded));
    failed(&mut helper, 2, "no_login_form");
    helper
        .send(BrowserCommand::Navigate {
            url: format!("{url}error"),
        })
        .unwrap();
    assert!(wait_for(&mut helper, wait, loaded));
    failed(&mut helper, 3, "script_error");
    helper
        .send(BrowserCommand::Navigate {
            url: format!("{url}login"),
        })
        .unwrap();
    assert!(wait_for(&mut helper, wait, loaded));
    helper.send(fill(4)).unwrap();
    let deadline = Instant::now() + wait;
    let mut verified = false;
    let mut replied = false;
    while Instant::now() < deadline && !(verified && replied) {
        for event in helper.drain_events() {
            match event {
                BrowserEvent::TitleChanged { title } => verified |= title == "values verified",
                BrowserEvent::LoginFilled {
                    token: 4,
                    filled_username: true,
                    filled_password: true,
                    submitted: false,
                } => replied = true,
                BrowserEvent::LoginFillFailed { .. } => panic!("login fill failed"),
                _ => {}
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    helper.shutdown();
    assert!(
        verified && replied,
        "verified={verified}, replied={replied}"
    );
}
