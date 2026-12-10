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
                let mut bytes = [0u8; 8192];
                if let Ok(count) = stream.read(&mut bytes) {
                    let response = reply(&String::from_utf8_lossy(&bytes[..count]));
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
            url,
            rect: PhysicalRect::new(0, 0, 640, 480),
            scale_milli: 1000,
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut finished = false;
    while Instant::now() < deadline && !finished {
        finished = helper
            .drain_events()
            .iter()
            .any(|event| matches!(event, BrowserEvent::LoadingFinished { .. }));
        std::thread::sleep(Duration::from_millis(20));
    }
    helper.shutdown();
    assert!(finished);
    assert!((1..=2).contains(&attempts.load(Ordering::SeqCst)));
}
