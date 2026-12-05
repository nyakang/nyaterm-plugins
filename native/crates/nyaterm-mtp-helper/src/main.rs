mod backend;
mod server;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

fn main() {
    // Never forward panic payloads (which may contain device-controlled data).
    std::panic::set_hook(Box::new(|_| {}));
    let mut output = protocol_output();
    let (mut input, cancelled) = request_input();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        #[cfg(unix)]
        let mut backend = unix::Platform::new()?;
        #[cfg(windows)]
        let mut backend = windows::Platform::new()?;
        server::serve(&mut backend, &mut input, &mut output, &cancelled)
    }));
    if !matches!(result, Ok(Ok(()))) {
        let _ = nyaterm_native_protocol::mtp::write(
            &mut output,
            &nyaterm_native_protocol::mtp::Response::Error(
                nyaterm_native_protocol::mtp::ErrorCode::Fatal,
            ),
        );
        std::process::exit(1);
    }
}
#[cfg(unix)]
fn protocol_output() -> std::fs::File {
    use std::os::fd::{AsRawFd, FromRawFd};
    // libmtp occasionally writes diagnostics to stdout; reserve the original pipe.
    let fd = unsafe { libc::dup(libc::STDOUT_FILENO) };
    if fd < 0 {
        std::process::exit(1);
    }
    let null = std::fs::File::options()
        .write(true)
        .open("/dev/null")
        .unwrap();
    if unsafe { libc::dup2(null.as_raw_fd(), libc::STDOUT_FILENO) } < 0 {
        std::process::exit(1);
    }
    unsafe { std::fs::File::from_raw_fd(fd) }
}
#[cfg(windows)]
fn protocol_output() -> std::io::Stdout {
    std::io::stdout()
}

// A bounded reader lets cancellation interrupt a download while the backend is
// writing. All device/COM calls remain on the main helper thread.
fn request_input() -> (
    impl std::io::Read,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    use nyaterm_native_protocol::mtp::{self, Request};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };
    let (send, receive) = mpsc::sync_channel(2);
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = cancelled.clone();
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        loop {
            let request = match mtp::read::<Request>(&mut input) {
                Ok(request) => request,
                Err(_) => {
                    flag.store(true, Ordering::Release);
                    break;
                }
            };
            let cancel = matches!(request, Request::Cancel);
            if cancel {
                flag.store(true, Ordering::Release);
            }
            let mut bytes = Vec::new();
            if mtp::write(&mut bytes, &request).is_err() || send.send(bytes).is_err() || cancel {
                break;
            }
        }
    });
    struct Input {
        receiver: mpsc::Receiver<Vec<u8>>,
        current: std::io::Cursor<Vec<u8>>,
    }
    impl std::io::Read for Input {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if buffer.is_empty() {
                return Ok(0);
            }
            if self.current.position() == self.current.get_ref().len() as u64 {
                self.current = std::io::Cursor::new(match self.receiver.recv() {
                    Ok(bytes) => bytes,
                    Err(_) => return Ok(0),
                });
            }
            self.current.read(buffer)
        }
    }
    (
        Input {
            receiver: receive,
            current: std::io::Cursor::new(Vec::new()),
        },
        cancelled,
    )
}
