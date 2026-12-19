use std::io::Write;
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nyaterm_remote_desktop::{
    PixelFormat, RemoteFrameEvent, VNC_PROTOCOL_VERSION, VncClipboardConfig, VncControlMessage,
    VncDisplayConfig, VncError, VncErrorKind, VncInputEvent, VncReconnectConfig, VncSecurityConfig,
    VncServerCapabilities, VncSessionConfig, VncSessionState, decode_vnc_control,
    encode_frame_packet, encode_vnc_control, read_packet, write_packet,
};

fn helper_command() -> Command {
    Command::new(env!("CARGO_BIN_EXE_nyaterm-vnc-helper"))
}

fn spawn_helper() -> Child {
    helper_command()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

fn send(stdin: &mut impl Write, message: &VncControlMessage) {
    write_packet(stdin, &encode_vnc_control(message).unwrap()).unwrap();
}

fn recv(stdout: &mut impl std::io::Read) -> VncControlMessage {
    decode_vnc_control(&read_packet(stdout).unwrap().unwrap()).unwrap()
}

fn client_hello() -> VncControlMessage {
    VncControlMessage::ClientHello {
        version: VNC_PROTOCOL_VERSION,
    }
}

fn assert_server_hello(message: VncControlMessage) {
    assert!(matches!(
        message,
        VncControlMessage::ServerHello {
            version: VNC_PROTOCOL_VERSION,
            capabilities: VncServerCapabilities {
                committed_unicode_keysyms: true,
            },
        }
    ));
}

fn handshake(stdin: &mut impl Write, stdout: &mut impl std::io::Read) {
    send(stdin, &client_hello());
    assert_server_hello(recv(stdout));
}

fn assert_helper_rejects(messages: Vec<VncControlMessage>) {
    let mut child = helper_command()
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for message in messages {
        send(&mut stdin, &message);
    }
    drop(stdin);
    assert!(!child.wait().unwrap().success());
}

fn assert_helper_rejects_frame(after_hello: bool) {
    let mut child = helper_command()
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    if after_hello {
        send(&mut stdin, &client_hello());
    }
    let frame = RemoteFrameEvent::Bitmap {
        epoch: 1,
        full: true,
        x: 0,
        y: 0,
        width: 1,
        height: 1,
        stride: 4,
        format: PixelFormat::Rgba8,
        pixels: vec![0; 4].into(),
    };
    write_packet(
        &mut stdin,
        &encode_frame_packet("test-session", &frame).unwrap(),
    )
    .unwrap();
    drop(stdin);
    assert!(!child.wait().unwrap().success());
}

/// A port with nothing listening on it: bind, read the port, then release it.
fn closed_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn config(port: u16) -> VncSessionConfig {
    VncSessionConfig {
        username: String::new(),
        relay: None,
        name: "lifecycle".to_string(),
        host: "127.0.0.1".to_string(),
        port,
        password: None,
        security: VncSecurityConfig::default(),
        display: VncDisplayConfig::default(),
        clipboard: VncClipboardConfig::default(),
        // Fail on the first attempt instead of walking the reconnect ladder.
        reconnect: VncReconnectConfig {
            enabled: false,
            max_attempts: 0,
        },
        shared: true,
        view_only: false,
    }
}

fn non_client_hello_messages() -> Vec<VncControlMessage> {
    vec![
        VncControlMessage::ServerHello {
            version: VNC_PROTOCOL_VERSION,
            capabilities: VncServerCapabilities::default(),
        },
        VncControlMessage::Connect {
            session_id: "test-session".to_string(),
            config: config(closed_port()),
        },
        VncControlMessage::DesktopReset {
            session_id: "test-session".to_string(),
            epoch: 1,
            width: 800,
            height: 600,
        },
        VncControlMessage::State {
            session_id: "test-session".to_string(),
            state: VncSessionState::Connecting,
            message: None,
        },
        VncControlMessage::Input {
            session_id: "test-session".to_string(),
            events: vec![VncInputEvent::ReleaseAllInputs],
        },
        VncControlMessage::Clipboard {
            session_id: "test-session".to_string(),
            text: "clipboard".to_string(),
        },
        VncControlMessage::Error {
            session_id: "test-session".to_string(),
            error: VncError::new(VncErrorKind::Protocol, "wrong direction"),
            fatal: true,
        },
        VncControlMessage::RequestFullFrame {
            session_id: "test-session".to_string(),
        },
        VncControlMessage::Disconnect {
            session_id: "test-session".to_string(),
        },
    ]
}

fn helper_only_messages() -> Vec<VncControlMessage> {
    vec![
        VncControlMessage::FrameUpdateComplete {
            session_id: "s".into(),
            epoch: 1,
            sequence: 1,
        },
        VncControlMessage::ServerHello {
            version: VNC_PROTOCOL_VERSION,
            capabilities: VncServerCapabilities::default(),
        },
        VncControlMessage::DesktopReset {
            session_id: "test-session".to_string(),
            epoch: 1,
            width: 800,
            height: 600,
        },
        VncControlMessage::State {
            session_id: "test-session".to_string(),
            state: VncSessionState::Connecting,
            message: None,
        },
        VncControlMessage::Error {
            session_id: "test-session".to_string(),
            error: VncError::new(VncErrorKind::Protocol, "wrong direction"),
            fatal: true,
        },
    ]
}

fn foreign_session_messages() -> Vec<VncControlMessage> {
    vec![
        VncControlMessage::Input {
            session_id: "foreign-session".to_string(),
            events: vec![VncInputEvent::ReleaseAllInputs],
        },
        VncControlMessage::Clipboard {
            session_id: "foreign-session".to_string(),
            text: "clipboard".to_string(),
        },
        VncControlMessage::RequestFullFrame {
            session_id: "foreign-session".to_string(),
        },
        VncControlMessage::Disconnect {
            session_id: "foreign-session".to_string(),
        },
    ]
}

#[test]
fn helper_handshake_disconnects_and_reaps_cleanly() {
    let mut child = spawn_helper();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();

    handshake(&mut stdin, &mut stdout);

    send(
        &mut stdin,
        &VncControlMessage::Disconnect {
            session_id: "test-session".to_string(),
        },
    );
    assert!(matches!(
        recv(&mut stdout),
        VncControlMessage::State {
            state: VncSessionState::Disconnecting,
            ..
        }
    ));
    assert!(matches!(
        recv(&mut stdout),
        VncControlMessage::State {
            state: VncSessionState::Disconnected,
            ..
        }
    ));
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn pipelined_client_hello_and_connect_still_emit_server_hello_first() {
    let mut child = spawn_helper();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();

    send(&mut stdin, &client_hello());
    send(
        &mut stdin,
        &VncControlMessage::Connect {
            session_id: "pipelined".to_string(),
            config: config(closed_port()),
        },
    );

    assert_server_hello(recv(&mut stdout));
    send(
        &mut stdin,
        &VncControlMessage::Disconnect {
            session_id: "pipelined".to_string(),
        },
    );
    drop(stdin);
    let _ = child.wait().unwrap();
}

#[test]
fn every_non_client_hello_message_and_frame_fail_before_hello() {
    for message in non_client_hello_messages() {
        assert_helper_rejects(vec![message]);
    }
    assert_helper_rejects_frame(false);
}

#[test]
fn repeated_hello_wrong_version_and_helper_only_messages_fail_closed() {
    assert_helper_rejects(vec![VncControlMessage::ClientHello {
        version: VNC_PROTOCOL_VERSION + 1,
    }]);
    assert_helper_rejects(vec![client_hello(), client_hello()]);
    for message in helper_only_messages() {
        assert_helper_rejects(vec![client_hello(), message]);
    }
    assert_helper_rejects_frame(true);
}

#[test]
fn every_session_scoped_message_with_a_foreign_id_fails_closed() {
    for message in foreign_session_messages() {
        assert_helper_rejects(vec![
            client_hello(),
            VncControlMessage::Connect {
                session_id: "active-session".to_string(),
                config: config(closed_port()),
            },
            message,
        ]);
    }
}

#[test]
fn unreachable_server_reports_a_fatal_transport_error_and_still_disconnects() {
    let mut child = spawn_helper();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();

    handshake(&mut stdin, &mut stdout);

    send(
        &mut stdin,
        &VncControlMessage::Connect {
            session_id: "unreachable".to_string(),
            config: config(closed_port()),
        },
    );
    assert!(matches!(
        recv(&mut stdout),
        VncControlMessage::State {
            state: VncSessionState::Connecting,
            ..
        }
    ));
    let VncControlMessage::Error {
        session_id,
        error,
        fatal,
    } = recv(&mut stdout)
    else {
        panic!("expected a fatal connection error");
    };
    assert_eq!(session_id, "unreachable");
    assert_eq!(error.kind, VncErrorKind::Transport);
    assert!(fatal);

    // A dead worker must not wedge the control channel.
    send(
        &mut stdin,
        &VncControlMessage::Disconnect {
            session_id: "unreachable".to_string(),
        },
    );
    assert!(matches!(
        recv(&mut stdout),
        VncControlMessage::State {
            state: VncSessionState::Disconnecting,
            ..
        }
    ));
    assert!(matches!(
        recv(&mut stdout),
        VncControlMessage::State {
            state: VncSessionState::Disconnected,
            ..
        }
    ));
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn a_second_connect_is_rejected_without_replacing_the_session() {
    let mut child = spawn_helper();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();

    handshake(&mut stdin, &mut stdout);
    let port = closed_port();
    send(
        &mut stdin,
        &VncControlMessage::Connect {
            session_id: "first".to_string(),
            config: config(port),
        },
    );
    send(
        &mut stdin,
        &VncControlMessage::Connect {
            session_id: "second".to_string(),
            config: config(port),
        },
    );

    // The rejection names the second session and is fatal for it.
    let mut rejected = None;
    for _ in 0..6 {
        if let VncControlMessage::Error {
            session_id,
            error,
            fatal,
        } = recv(&mut stdout)
            && session_id == "second"
        {
            rejected = Some((error, fatal));
            break;
        }
    }
    let (error, fatal) = rejected.expect("the second connect should be rejected");
    assert_eq!(error.kind, VncErrorKind::Protocol);
    assert!(fatal);
    assert!(error.message.contains("already owns"));

    drop(stdin);
    child.wait().unwrap();
}

#[test]
fn helper_crash_and_hang_processes_can_always_be_reaped() {
    let crash = helper_command()
        .env("NYATERM_VNC_HELPER_TEST_MODE", "crash")
        .status()
        .unwrap();
    assert_eq!(crash.code(), Some(91));

    let mut hung = helper_command()
        .env("NYATERM_VNC_HELPER_TEST_MODE", "hang")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_millis(100);
    while Instant::now() < deadline {
        assert!(hung.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(10));
    }
    hung.kill().unwrap();
    let status = hung.wait().unwrap();
    assert!(!status.success());
}

#[test]
fn heartbeat_responds_on_a_static_session_and_preserves_sequence() {
    let mut child = spawn_helper();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    send(&mut stdin, &client_hello());
    assert_server_hello(recv(&mut stdout));
    for sequence in [1, 7, u64::MAX] {
        send(&mut stdin, &VncControlMessage::Ping { sequence });
        assert!(
            matches!(recv(&mut stdout), VncControlMessage::Pong { sequence: received } if received == sequence)
        );
    }
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn older_and_newer_helpers_are_explicitly_incompatible_with_version_thirteen() {
    assert_eq!(VNC_PROTOCOL_VERSION, 13);
    for version in [9, 10, VNC_PROTOCOL_VERSION + 1] {
        assert_helper_rejects(vec![VncControlMessage::ClientHello { version }]);
    }
    assert_helper_rejects(vec![VncControlMessage::Ping { sequence: 1 }]);
    assert_helper_rejects(vec![
        client_hello(),
        VncControlMessage::Pong { sequence: 1 },
    ]);
}

#[test]
fn mismatched_client_receives_actual_helper_version_before_exit() {
    for version in [VNC_PROTOCOL_VERSION - 1, VNC_PROTOCOL_VERSION + 1] {
        let mut child = spawn_helper();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        send(&mut stdin, &VncControlMessage::ClientHello { version });
        assert_server_hello(recv(&mut stdout));
        drop(stdin);
        assert!(!child.wait().unwrap().success());
    }
}

#[test]
fn stalled_stdout_heartbeats_do_not_block_input_or_disconnect() {
    use std::io::Read;
    use std::sync::mpsc;

    struct ReapOnDrop(Child);
    impl Drop for ReapOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (ready_tx, ready_rx) = mpsc::channel();
    let (key_tx, key_rx) = mpsc::channel();
    let (closed_tx, closed_rx) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.write_all(b"RFB 003.008\n").unwrap();
        stream.read_exact(&mut [0; 12]).unwrap();
        stream.write_all(&[1, 1]).unwrap();
        stream.read_exact(&mut [0; 1]).unwrap();
        stream.write_all(&0u32.to_be_bytes()).unwrap();
        let mut shared = [0];
        stream.read_exact(&mut shared).unwrap();
        assert_eq!(shared[0], 1);
        stream.write_all(&1024u16.to_be_bytes()).unwrap();
        stream.write_all(&1024u16.to_be_bytes()).unwrap();
        stream
            .write_all(&Vec::<u8>::from(vnc::PixelFormat::rgba()))
            .unwrap();
        stream.write_all(&0u32.to_be_bytes()).unwrap();
        stream.read_exact(&mut [0; 20]).unwrap();
        let mut encodings_header = [0; 4];
        stream.read_exact(&mut encodings_header).unwrap();
        let count = u16::from_be_bytes([encodings_header[2], encodings_header[3]]);
        stream
            .read_exact(&mut vec![0; usize::from(count) * 4])
            .unwrap();
        stream.read_exact(&mut [0; 10]).unwrap();
        // Each 20-byte Tight fill expands to 4 MiB. The first exceeds pipe
        // capacity, and the remaining frames fill the decoded-pixel budget.
        for _ in 0..32 {
            stream
                .write_all(&[
                    0, 0, 0, 1, 0, 0, 0, 0, 4, 0, 4, 0, 0, 0, 0, 7, 0x80, 1, 2, 3,
                ])
                .unwrap();
        }
        ready_tx.send(()).unwrap();
        let mut saw_key = false;
        loop {
            let mut kind = [0];
            if stream.read(&mut kind).unwrap() == 0 {
                break;
            }
            match kind[0] {
                3 => stream.read_exact(&mut [0; 9]).unwrap(),
                4 => {
                    let mut key = [0; 7];
                    stream.read_exact(&mut key).unwrap();
                    if key == [1, 0, 0, 0, 0, 0, 0x61] {
                        saw_key = true;
                        key_tx.send(()).unwrap();
                    }
                }
                other => panic!("unexpected client message type {other}"),
            }
        }
        assert!(saw_key);
        closed_tx.send(()).unwrap();
    });
    let mut child = ReapOnDrop(spawn_helper());
    let mut stdin = child.0.stdin.take().unwrap();
    let mut stdout = child.0.stdout.take().unwrap();
    handshake(&mut stdin, &mut stdout);
    send(
        &mut stdin,
        &VncControlMessage::Connect {
            session_id: "stalled".into(),
            config: config(port),
        },
    );
    ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    // Stop reading stdout while Pongs are produced. Stdin must keep parsing.
    for sequence in 0..1000 {
        send(&mut stdin, &VncControlMessage::Ping { sequence });
    }
    send(
        &mut stdin,
        &VncControlMessage::Input {
            session_id: "stalled".into(),
            events: vec![VncInputEvent::Key {
                keysym: 0x61,
                pressed: true,
            }],
        },
    );
    key_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    send(
        &mut stdin,
        &VncControlMessage::Disconnect {
            session_id: "stalled".into(),
        },
    );
    closed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    drop(stdin);
    let drain = std::thread::spawn(move || io_copy_to_sink(&mut stdout));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(
            Instant::now() < deadline,
            "helper did not exit after output resumed"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    drain.join().unwrap();
    server.join().unwrap();
}

fn io_copy_to_sink(reader: &mut impl std::io::Read) {
    std::io::copy(reader, &mut std::io::sink()).unwrap();
}
