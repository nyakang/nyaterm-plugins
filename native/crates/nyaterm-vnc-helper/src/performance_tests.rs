use std::io::{self, Write};
use std::sync::{Arc, atomic::AtomicBool, mpsc};
use std::time::Duration;

use nyaterm_remote_desktop::{VncControlMessage, VncInputEvent, VncSessionConfig};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, duplex};
use tokio::time::timeout;
use vnc::event_memory::PixelBudgetMetrics;
use vnc::{PixelFormat, VncClient, VncConnector, VncEncoding, VncEvent, VncSecurityPolicy};

use crate::output;
use crate::{
    Outbound, SessionOutput, ValidatedVncInputBatch, WorkerCommand, WorkerMailbox,
    handle_vnc_event, pump_output, run_connected, run_worker, vnc_limits,
};

const DEADLINE: Duration = Duration::from_secs(2);

fn config() -> VncSessionConfig {
    VncSessionConfig {
        username: String::new(),
        relay: None,
        name: String::new(),
        host: "127.0.0.1".into(),
        port: 1,
        password: None,
        security: Default::default(),
        display: Default::default(),
        clipboard: Default::default(),
        reconnect: Default::default(),
        shared: true,
        view_only: false,
    }
}

async fn handshake<S: AsyncRead + AsyncWrite + Unpin>(server: &mut S) {
    server.write_all(b"RFB 003.008\n").await.unwrap();
    let mut version = [0; 12];
    server.read_exact(&mut version).await.unwrap();
    server.write_all(&[1, 1]).await.unwrap();
    assert_eq!(server.read_u8().await.unwrap(), 1);
    server.write_u32(0).await.unwrap();
    assert_eq!(server.read_u8().await.unwrap(), 1);
    server.write_u16(80).await.unwrap();
    server.write_u16(60).await.unwrap();
    server
        .write_all(&Vec::<u8>::from(PixelFormat::rgba()))
        .await
        .unwrap();
    server.write_u32(0).await.unwrap();
    let mut format = [0; 20];
    server.read_exact(&mut format).await.unwrap();
    assert_eq!(format[0], 0);
    assert_eq!(server.read_u8().await.unwrap(), 2);
    server.read_u8().await.unwrap();
    let count = server.read_u16().await.unwrap();
    let mut encodings = vec![0; usize::from(count) * 4];
    server.read_exact(&mut encodings).await.unwrap();
    let mut refresh = [0; 10];
    server.read_exact(&mut refresh).await.unwrap();
    assert_eq!(refresh[0], 3);
}

async fn connected() -> (VncClient, DuplexStream) {
    let (stream, mut server) = duplex(4096);
    let connector = VncConnector::new(stream)
        .set_auth_method(async { Ok(String::new()) })
        .set_security_policy(VncSecurityPolicy::NoneOnly)
        .set_pixel_format(PixelFormat::rgba())
        .set_limits(vnc_limits())
        .add_encoding(VncEncoding::Raw)
        .add_encoding(VncEncoding::DesktopSizePseudo)
        .add_encoding(VncEncoding::ContinuousUpdatesPseudo)
        .allow_shared(true)
        .build()
        .unwrap();
    let (client, ()) = tokio::join!(connector.try_start(), handshake(&mut server));
    (client.unwrap().finish().unwrap(), server)
}

fn rectangle(width: u16, height: u16, encoding: i32) -> Vec<u8> {
    let mut bytes = vec![0, 0, 0, 1, 0, 0, 0, 0];
    bytes.extend(width.to_be_bytes());
    bytes.extend(height.to_be_bytes());
    bytes.extend(encoding.to_be_bytes());
    bytes
}

async fn request(server: &mut DuplexStream) -> [u8; 10] {
    let mut bytes = [0; 10];
    timeout(DEADLINE, server.read_exact(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    bytes
}

#[tokio::test]
async fn blocked_frame_output_preserves_keyboard_full_refresh_and_close() {
    let (client, mut server) = connected().await;
    let (sender, receiver) = output::channel_with_limit(1);
    let mailbox = Arc::new(WorkerMailbox::new());
    let input = mailbox.clone();
    let task = tokio::spawn(async move {
        let mut output = SessionOutput::new("test".into(), sender);
        run_connected(&mut output, client, &config(), input).await
    });
    let mut frame = rectangle(1, 1, 0);
    frame.extend([1, 2, 3, 255]);
    server.write_all(&frame).await.unwrap();
    // The initial reset occupies the only output slot; the frame cannot enqueue.
    tokio::time::sleep(Duration::from_millis(30)).await;
    mailbox
        .enqueue_input(ValidatedVncInputBatch(vec![VncInputEvent::Key {
            keysym: 0x61,
            pressed: true,
        }]))
        .unwrap();
    let mut key = [0; 8];
    timeout(DEADLINE, server.read_exact(&mut key))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(key, [4, 1, 0, 0, 0, 0, 0, 0x61]);
    mailbox
        .enqueue_reliable(WorkerCommand::FullRefresh)
        .unwrap();
    assert_eq!(&request(&mut server).await[..2], &[3, 0]);
    mailbox.close();
    timeout(DEADLINE, task).await.unwrap().unwrap().unwrap();
    assert!(matches!(
        receiver.try_recv(),
        Ok(Outbound::Control(VncControlMessage::DesktopReset { .. }))
    ));
}

#[tokio::test]
async fn worker_close_cancels_even_the_initial_state_waiting_for_output() {
    let (sender, _receiver) = output::channel_with_limit(1);
    sender
        .send(Outbound::Control(VncControlMessage::Pong { sequence: 1 }))
        .await
        .unwrap();
    let mailbox = Arc::new(WorkerMailbox::new());
    let close_mailbox = mailbox.clone();
    let task = tokio::spawn(async move {
        let mut output = SessionOutput::new("test".into(), sender);
        run_worker(&mut output, &config(), &AtomicBool::new(false), mailbox).await;
    });
    tokio::task::yield_now().await;
    close_mailbox.close();
    timeout(DEADLINE, task).await.unwrap().unwrap();
}

#[tokio::test]
async fn continuous_updates_stop_polling_resize_and_fall_back_after_end() {
    let (client, mut server) = connected().await;
    let (sender, _receiver) = output::channel();
    let mailbox = Arc::new(WorkerMailbox::new());
    let input = mailbox.clone();
    let task = tokio::spawn(async move {
        let mut output = SessionOutput::new("test".into(), sender);
        run_connected(&mut output, client, &config(), input).await
    });
    server.write_u8(150).await.unwrap();
    assert_eq!(
        request(&mut server).await,
        [150, 1, 0, 0, 0, 0, 0, 80, 0, 60]
    );
    server.write_all(&[0, 0, 0, 0]).await.unwrap();
    assert!(
        timeout(Duration::from_millis(40), server.read_u8())
            .await
            .is_err()
    );
    mailbox
        .enqueue_reliable(WorkerCommand::FullRefresh)
        .unwrap();
    assert_eq!(&request(&mut server).await[..2], &[3, 0]);
    server.write_all(&rectangle(100, 90, -223)).await.unwrap();
    assert_eq!(
        request(&mut server).await,
        [150, 1, 0, 0, 0, 0, 0, 100, 0, 90]
    );
    assert!(
        timeout(Duration::from_millis(40), server.read_u8())
            .await
            .is_err()
    );
    server.write_u8(150).await.unwrap();
    assert_eq!(
        request(&mut server).await,
        [3, 1, 0, 0, 0, 0, 0, 100, 0, 90]
    );
    server.write_all(&[0, 0, 0, 0]).await.unwrap();
    assert_eq!(&request(&mut server).await[..2], &[3, 1]);
    mailbox.close();
    timeout(DEADLINE, task).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn server_without_continuous_confirmation_keeps_incremental_polling() {
    let (client, mut server) = connected().await;
    let (sender, _receiver) = output::channel();
    let mailbox = Arc::new(WorkerMailbox::new());
    let input = mailbox.clone();
    let task = tokio::spawn(async move {
        let mut output = SessionOutput::new("test".into(), sender);
        run_connected(&mut output, client, &config(), input).await
    });
    server.write_all(&[0, 0, 0, 0]).await.unwrap();
    assert_eq!(&request(&mut server).await[..2], &[3, 1]);
    mailbox.close();
    timeout(DEADLINE, task).await.unwrap().unwrap().unwrap();
}

struct StalledFlush {
    metrics: PixelBudgetMetrics,
    entered: Option<tokio::sync::oneshot::Sender<()>>,
    release: mpsc::Receiver<()>,
    bytes: Vec<u8>,
}

impl Write for StalledFlush {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        assert_eq!(self.metrics.snapshot().current_bytes, 4);
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(entered) = self.entered.take() {
            assert_eq!(self.metrics.snapshot().current_bytes, 4);
            entered.send(()).unwrap();
            self.release.recv_timeout(DEADLINE).unwrap();
        }
        Ok(())
    }
}

#[tokio::test]
async fn decoded_pixels_remain_charged_through_queue_write_and_stdout_flush() {
    let (client, mut server) = connected().await;
    assert!(matches!(
        client.recv_event().await.unwrap(),
        VncEvent::SetResolution(_)
    ));
    let mut frame = rectangle(1, 1, 0);
    frame.extend([1, 2, 3, 255]);
    server.write_all(&frame).await.unwrap();
    let (event, lease) = client.recv_event_with_lease().await.unwrap().into_parts();
    let metrics = lease.as_ref().unwrap().metrics();
    let (sender, receiver) = output::channel();
    let mut output = SessionOutput::new("test".into(), sender);
    output.epoch = 1;
    handle_vnc_event(&mut output, event, lease).await.unwrap();
    let flushed_metrics = metrics.clone();
    let flushing = tokio::spawn(async move {
        output.flushed().await.unwrap();
        assert_eq!(flushed_metrics.snapshot().current_bytes, 0);
    });
    assert_eq!(metrics.snapshot().current_bytes, 4);
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, released) = mpsc::channel();
    let writer_metrics = metrics.clone();
    let writer = std::thread::spawn(move || {
        let mut sink = StalledFlush {
            metrics: writer_metrics,
            entered: Some(entered),
            release: released,
            bytes: Vec::new(),
        };
        pump_output(receiver, &mut sink).unwrap();
        sink.bytes
    });
    timeout(DEADLINE, waiting).await.unwrap().unwrap();
    assert_eq!(metrics.snapshot().current_bytes, 4);
    assert!(!flushing.is_finished());
    release.send(()).unwrap();
    timeout(DEADLINE, flushing).await.unwrap().unwrap();
    let bytes = writer.join().unwrap();
    assert!(!bytes.is_empty());
    assert_eq!(metrics.snapshot().current_bytes, 0);
    assert_eq!(metrics.snapshot().peak_bytes, 4);
    client.close().await.unwrap();
}

#[tokio::test]
async fn cancelling_a_blocked_frame_send_releases_its_pixel_credit() {
    let (client, mut server) = connected().await;
    client.recv_event().await.unwrap();
    let mut frame = rectangle(1, 1, 0);
    frame.extend([1, 2, 3, 255]);
    server.write_all(&frame).await.unwrap();
    let (event, lease) = client.recv_event_with_lease().await.unwrap().into_parts();
    let metrics = lease.as_ref().unwrap().metrics();
    assert!(matches!(
        client.recv_event().await.unwrap(),
        VncEvent::FramebufferUpdateComplete
    ));
    let (sender, _receiver) = output::channel_with_limit(1);
    sender
        .send(Outbound::Control(VncControlMessage::Pong { sequence: 1 }))
        .await
        .unwrap();
    let mut output = SessionOutput::new("test".into(), sender);
    output.epoch = 1;
    {
        let send = handle_vnc_event(&mut output, event, lease);
        tokio::pin!(send);
        assert!(
            timeout(Duration::from_millis(20), send.as_mut())
                .await
                .is_err()
        );
        assert_eq!(metrics.snapshot().current_bytes, 4);
    }
    assert_eq!(metrics.snapshot().current_bytes, 0);
    client.close().await.unwrap();
}
