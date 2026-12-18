// Each integration binary compiles this shared fixture and uses only its own subset.
#![allow(dead_code)]

use nyaterm_native_protocol::browser::{
    BrowserCommand, BrowserEvent, FrameError, read_frame, write_frame,
};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub struct Helper {
    child: Child,
    input: Mutex<Option<ChildStdin>>,
    events: mpsc::Receiver<BrowserEvent>,
    reader: Option<JoinHandle<()>>,
    profile: std::path::PathBuf,
}
impl Helper {
    pub fn spawn(path: &Path, profile: &str) -> Self {
        Self::spawn_parent(path, profile, 0)
    }
    pub fn spawn_parent(path: &Path, profile: &str, parent: u64) -> Self {
        Self::spawn_with(path, profile, parent, &[])
    }
    pub fn spawn_with(path: &Path, profile: &str, parent: u64, extra: &[&str]) -> Self {
        let profile = std::env::temp_dir().join(format!(
            "nyaterm-browser-test-{profile}-{}",
            std::process::id()
        ));
        let mut child = Command::new(path)
            .arg("--parent-hwnd")
            .arg(parent.to_string())
            .arg("--user-data-dir")
            .arg(&profile)
            .args(extra)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let input = Mutex::new(child.stdin.take());
        let (tx, events) = mpsc::sync_channel(256);
        let reader = Some(std::thread::spawn(move || {
            while let Ok(event) = read_frame(&mut stdout) {
                if tx.try_send(event).is_err() {
                    break;
                }
            }
        }));
        Self {
            child,
            input,
            events,
            reader,
            profile,
        }
    }
    pub fn send(&self, command: BrowserCommand) -> Result<(), FrameError> {
        write_frame(
            self.input.lock().unwrap().as_mut().expect("open input"),
            &command,
        )
    }
    pub fn close_input(&self) {
        self.input.lock().unwrap().take();
    }
    pub fn drain_events(&self) -> Vec<BrowserEvent> {
        self.events.try_iter().collect()
    }
    pub fn poll_exit(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }
    pub fn is_closed(&mut self) -> bool {
        !self.poll_exit()
    }
    pub fn shutdown(&mut self) {
        if self.input.lock().unwrap().is_some() {
            let _ = self.send(BrowserCommand::Shutdown);
        }
        let deadline = Instant::now() + Duration::from_millis(750);
        while self.poll_exit() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            reader.join().unwrap();
        }
    }
}
impl Drop for Helper {
    fn drop(&mut self) {
        self.shutdown();
        let _ = std::fs::remove_dir_all(&self.profile);
    }
}
pub struct Server {
    pub stop: Arc<AtomicBool>,
    pub handle: Option<JoinHandle<()>>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            handle.join().unwrap();
        }
    }
}
