#![cfg(any(windows, target_os = "linux"))]
mod support;
use nyaterm_native_protocol::browser::{
    BrowserCommand, BrowserEvent, PROTOCOL_VERSION, PhysicalRect,
};
use std::path::Path;
use std::time::{Duration, Instant};
#[test]
fn mismatched_handshake_reports_fatal_and_exits() {
    let mut helper = support::Helper::spawn(
        Path::new(env!("CARGO_BIN_EXE_nyaterm-browser-helper")),
        "protocol",
    );
    helper
        .send(BrowserCommand::Initialize {
            protocol: PROTOCOL_VERSION + 1,
            url: "https://example.test/".into(),
            origin_url: "https://example.test/".into(),
            rect: PhysicalRect::new(0, 0, 640, 480),
            scale_milli: 1000,
        })
        .unwrap();
    expect_protocol_failure(&mut helper);
}

#[test]
fn duplicate_initialization_cannot_reuse_the_first_origin() {
    let mut helper = support::Helper::spawn(
        Path::new(env!("CARGO_BIN_EXE_nyaterm-browser-helper")),
        "duplicate",
    );
    let initialize = |url: &str| BrowserCommand::Initialize {
        protocol: PROTOCOL_VERSION,
        url: url.into(),
        origin_url: url.into(),
        rect: PhysicalRect::new(0, 0, 640, 480),
        scale_milli: 1000,
    };
    helper.send(initialize("http://127.0.0.1:1/")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(45);
    while !helper
        .drain_events()
        .iter()
        .any(|event| matches!(event, BrowserEvent::Ready { .. }))
    {
        assert!(
            helper.poll_exit() && Instant::now() < deadline,
            "missing Ready"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    helper.send(initialize("http://127.0.0.1:2/")).unwrap();
    expect_protocol_failure(&mut helper);
}

fn expect_protocol_failure(helper: &mut support::Helper) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut rejected = false;
    while Instant::now() < deadline {
        rejected |= helper
            .drain_events()
            .iter()
            .any(|event| matches!(event, BrowserEvent::Fatal { code, .. } if code == "protocol"));
        if rejected && !helper.poll_exit() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(rejected);
    assert!(!helper.poll_exit());
}
#[test]
fn shutdown_before_initialization_is_bounded() {
    let mut helper = support::Helper::spawn(
        Path::new(env!("CARGO_BIN_EXE_nyaterm-browser-helper")),
        "shutdown",
    );
    helper.shutdown();
    assert!(helper.is_closed());
}

#[test]
fn stdin_eof_exits_without_parent_killing_the_helper() {
    let mut helper = support::Helper::spawn(
        Path::new(env!("CARGO_BIN_EXE_nyaterm-browser-helper")),
        "stdin-eof",
    );
    helper.close_input();
    let deadline = Instant::now() + Duration::from_secs(10);
    while helper.poll_exit() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(helper.is_closed());
}
