use nyaterm_native_protocol::mtp::{self, MTP_PROTOCOL_VERSION, Request, Response};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
fn helper() -> std::process::Child {
    Command::new(env!("CARGO_BIN_EXE_nyaterm-mtp-helper"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}
fn exited(child: &mut std::process::Child) -> std::process::ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("helper did not close");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
#[test]
fn handshake_and_ordinary_disconnect_need_no_usb_device() {
    let mut child = helper();
    let mut input = child.stdin.take().unwrap();
    let mut output = child.stdout.take().unwrap();
    mtp::write(
        &mut input,
        &Request::Hello {
            version: MTP_PROTOCOL_VERSION,
        },
    )
    .unwrap();
    assert!(matches!(
        mtp::read::<Response>(&mut output).unwrap(),
        Response::Hello {
            version: MTP_PROTOCOL_VERSION
        }
    ));
    mtp::write(&mut input, &Request::Close).unwrap();
    assert!(matches!(
        mtp::read::<Response>(&mut output).unwrap(),
        Response::Done
    ));
    assert!(exited(&mut child).success());
}
#[test]
fn incompatible_handshake_exits_with_a_fatal_packet() {
    let mut child = helper();
    mtp::write(
        child.stdin.as_mut().unwrap(),
        &Request::Hello { version: 0 },
    )
    .unwrap();
    assert!(matches!(
        mtp::read::<Response>(child.stdout.as_mut().unwrap()).unwrap(),
        Response::Error(_)
    ));
    assert!(!exited(&mut child).success());
}
#[test]
fn helper_waiting_for_input_can_be_reaped() {
    let mut child = helper();
    child.kill().unwrap();
    assert!(!exited(&mut child).success());
}
