#![cfg(any(windows, target_os = "linux"))]
mod support;
use nyaterm_native_protocol::browser::{
    BrowserCommand, BrowserEvent, PROTOCOL_VERSION, PhysicalRect,
};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

fn read_headers(mut stream: impl Read) -> Option<String> {
    let mut bytes = [0u8; 8192];
    let mut used = 0;
    while used < bytes.len() {
        let count = stream.read(&mut bytes[used..]).ok()?;
        if count == 0 {
            break;
        }
        used += count;
        if let Some(end) = bytes[..used]
            .windows(4)
            .position(|part| part == b"\r\n\r\n")
        {
            return Some(String::from_utf8_lossy(&bytes[..end]).into_owned());
        }
    }
    None
}

#[test]
fn headers_can_span_reads_but_must_be_complete() {
    let first = &b"GET / HTTP/1.1\r\nAuthoriz"[..];
    let last = &b"ation: test\r\n\r\n"[..];
    assert!(read_headers(first).is_none());
    assert!(
        read_headers(first.chain(last))
            .unwrap()
            .ends_with("Authorization: test")
    );
    assert!(read_headers(&[b'x'; 8192][..]).is_none());
}

fn server(reply: impl Fn(&str) -> String + Send + 'static) -> (String, support::Server) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let handle = std::thread::spawn(move || {
        while !stopped.load(Ordering::Acquire) {
            if let Ok((mut stream, _)) = listener.accept() {
                stream
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                if let Some(headers) = read_headers(&mut stream) {
                    let response = reply(&headers);
                    let _ = stream.write_all(response.as_bytes());
                }
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    });
    (
        url,
        support::Server {
            stop,
            handle: Some(handle),
        },
    )
}
#[test]
fn redirect_to_a_different_port_never_receives_the_saved_password() {
    let leaked = Arc::new(AtomicBool::new(false));
    let visited = Arc::new(AtomicBool::new(false));
    let (other, _other_server) = server({
        let leaked = leaked.clone();
        let visited = visited.clone();
        move |request| {
            visited.store(true, Ordering::Release);
            if request.to_ascii_lowercase().contains("authorization:") {
                leaked.store(true, Ordering::Release);
            }
            "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"other\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
        }
    });
    let authenticated = Arc::new(AtomicBool::new(false));
    let (url, _initial_server) = server({
        let authenticated = authenticated.clone();
        move |request| {
            if request.contains("YWRtaW46IHNlY3JldCA=") {
                authenticated.store(true, Ordering::Release);
                format!(
                    "HTTP/1.1 302 Found\r\nLocation: {other}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
            } else {
                "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"initial\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
            }
        }
    });
    let mut helper = support::Helper::spawn(
        Path::new(env!("CARGO_BIN_EXE_nyaterm-browser-helper")),
        "auth-origin",
    );
    helper
        .send(BrowserCommand::SetCredentials {
            username: "admin".into(),
            password: " secret ".into(),
        })
        .unwrap();
    helper
        .send(BrowserCommand::Initialize {
            protocol: PROTOCOL_VERSION,
            origin_url: url.clone(),
            url,
            rect: PhysicalRect::new(0, 0, 640, 480),
            scale_milli: 1000,
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut finished = false;
    while Instant::now() < deadline && !finished {
        for event in helper.drain_events() {
            assert!(
                !matches!(event, BrowserEvent::Fatal { .. }),
                "helper startup failed"
            );
            if visited.load(Ordering::Acquire)
                && matches!(event, BrowserEvent::LoadingFinished { .. })
            {
                finished = true;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    helper.shutdown();
    assert!(
        authenticated.load(Ordering::Acquire),
        "initial origin must receive the exact password including spaces"
    );
    assert!(visited.load(Ordering::Acquire));
    assert!(finished);
    assert!(!leaked.load(Ordering::Acquire));
}

#[test]
fn rejected_password_has_a_bounded_retry_budget() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (url, _server) = server({
        let attempts = attempts.clone();
        move |request| {
            if request.to_ascii_lowercase().contains("authorization:") {
                attempts.fetch_add(1, Ordering::SeqCst);
            }
            "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"reject\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
        }
    });
    let mut helper = support::Helper::spawn(
        Path::new(env!("CARGO_BIN_EXE_nyaterm-browser-helper")),
        "wrong-password",
    );
    helper
        .send(BrowserCommand::SetCredentials {
            username: "admin".into(),
            password: "wrong".into(),
        })
        .unwrap();
    helper
        .send(BrowserCommand::Initialize {
            protocol: PROTOCOL_VERSION,
            origin_url: url.clone(),
            url: url.clone(),
            rect: PhysicalRect::new(0, 0, 640, 480),
            scale_milli: 1000,
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    // WebView2 can finish the initial 401 before asking for credentials.
    // Track the target through retries and keep observing after completion
    // so shutting down the helper cannot hide an extra authenticated request.
    let mut navigation = None;
    let mut finished = false;
    let mut last_count = 0;
    let mut last_activity = Instant::now();
    let mut settled = false;
    while Instant::now() < deadline {
        for event in helper.drain_events() {
            match event {
                BrowserEvent::Fatal { .. } => panic!("helper startup failed"),
                BrowserEvent::LoadingStarted {
                    url: target,
                    navigation: id,
                } if target == url => {
                    navigation = Some(id);
                    finished = false;
                }
                BrowserEvent::LoadingFinished { navigation: id, .. } if Some(id) == navigation => {
                    finished = true;
                }
                _ => continue,
            }
            last_activity = Instant::now();
        }
        assert!(!helper.is_closed(), "helper exited during authentication");
        let count = attempts.load(Ordering::SeqCst);
        if count > 2 {
            break;
        }
        if count != last_count {
            last_count = count;
            last_activity = Instant::now();
        }
        if finished && count > 0 && last_activity.elapsed() >= Duration::from_millis(750) {
            settled = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    helper.shutdown();
    let count = attempts.load(Ordering::SeqCst);
    assert!(
        (1..=2).contains(&count),
        "expected 1–2 authenticated requests, got {count}"
    );
    assert!(
        settled,
        "authentication did not settle: navigation={navigation:?}, finished={finished}, attempts={count}"
    );
}
