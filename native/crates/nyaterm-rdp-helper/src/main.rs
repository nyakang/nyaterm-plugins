use std::io;
use std::io::{BufWriter, Write as _};
use std::num::NonZeroU32;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{
    Arc, Condvar, Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread;
use std::time::{Duration, Instant};

use ironrdp_cfg::AudioMode as IronAudioMode;
use ironrdp_client::config::{ClipboardType, ConfigBuilder, Destination, DriveRedirection};
#[cfg(test)]
use ironrdp_client::output_channel::output_channel;
use ironrdp_client::output_channel::{
    OutputEventReceiver, OutputPixelLease, output_channel_with_pixel_budget,
};
use ironrdp_client::rdp::{
    AutoReconnectDecision, DesktopUpdate, RdpClient, RdpInputEvent as IronInput, RdpInputSender,
    RdpOutputEvent, RdpdrBackendFactory,
};
use ironrdp_input::{
    Database as InputDatabase, MouseButton, MousePosition, Operation, Scancode, WheelRotations,
};
use ironrdp_pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags};
use ironrdp_pdu::rdp::capability_sets::MajorPlatformType;
use ironrdp_pdu::rdp::client_info::PerformanceFlags;
use nyaterm_remote_desktop::{
    CursorPosition, CursorShape, CursorVisibility, FRAME_PAYLOAD_LIMIT, PROTOCOL_VERSION, Packet,
    PixelFormat, RDP_ALL_DRIVES, RDP_FRAMEBUFFER_LIMITS, RdpAudioMode, RdpCapability,
    RdpCertificateRequest, RdpCertificateResponse, RdpControlMessage, RdpDisplayConfig, RdpError,
    RdpErrorKind, RdpFrameEvent, RdpInputEvent, RdpRedirectRequest, RdpRedirectResponse,
    RdpRedirectionConfig, RdpServerCapabilities, RdpSessionConfig, RdpSessionState,
    RemoteCursorEvent, RemotePoint, RemotePointerButton, RemotePointerEvent, RemoteWheelAxis,
    decode_control, encode_control, encode_cursor_packet, encode_frame_packet_owned,
    parse_rdp_drive_letters, read_packet, validate_committed_text, validate_framebuffer_dimensions,
    write_packet_into,
};
use sha2::{Digest, Sha256};
use smallvec::SmallVec;
use tokio::sync::mpsc as tokio_mpsc;
use uuid::Uuid;
use x509_cert::der::Decode as _;

mod client_name;
mod clipboard;
mod connection_diagnostics;
mod output;
use output::{OutputReceiver, OutputSender};

use client_name::resolve_client_name;
use clipboard::ClipboardBridge;

const CONNECTION_TIMEOUT: Duration = Duration::from_secs(30);
const CLIPBOARD_TIMEOUT_CHECK_INTERVAL: Duration = Duration::from_millis(750);
const STDOUT_BUFFER_BYTES: usize = 256 * 1024;

enum Outbound {
    Control(Box<RdpControlMessage>),
    Packet(Packet),
    BudgetedPacket {
        packet: Packet,
        lease: Option<OutputPixelLease>,
    },
}

impl Outbound {
    fn control(message: RdpControlMessage) -> Self {
        Self::Control(Box::new(message))
    }
}

/// COM apartment for the Windows RDPDR backend, which discovers printers and
/// logical drives through COM while the IronRDP session connects.
#[cfg(windows)]
struct OleApartment(bool);

#[cfg(windows)]
impl OleApartment {
    fn start() -> Self {
        Self(unsafe { windows::Win32::System::Ole::OleInitialize(None) }.is_ok())
    }
}

#[cfg(windows)]
impl Drop for OleApartment {
    fn drop(&mut self) {
        if self.0 {
            unsafe { windows::Win32::System::Ole::OleUninitialize() };
        }
    }
}

#[derive(Default)]
struct CertificateResponseState {
    pending: Option<String>,
    response: Option<RdpCertificateResponse>,
    cancelled: bool,
}

#[derive(Default)]
struct CertificateGate {
    response: Mutex<CertificateResponseState>,
    changed: Condvar,
    waiting: AtomicBool,
    redirection_enabled: AtomicBool,
    redirect_waiting: AtomicBool,
    redirect: Mutex<
        Option<(
            RdpRedirectRequest,
            tokio::sync::oneshot::Sender<RdpRedirectResponse>,
        )>,
    >,
}

impl CertificateGate {
    fn respond_certificate(&self, request_id: &str, response: RdpCertificateResponse) -> bool {
        let mut state = self
            .response
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if state.cancelled
            || state.pending.as_deref() != Some(request_id)
            || state.response.is_some()
        {
            return false;
        }
        state.response = Some(response);
        self.changed.notify_all();
        true
    }

    fn cancel(&self) {
        self.response
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .cancelled = true;
        self.changed.notify_all();
        self.cancel_redirect();
    }

    fn respond_redirect(
        &self,
        request: &RdpRedirectRequest,
        response: RdpRedirectResponse,
    ) -> bool {
        let state = self
            .response
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if state.cancelled {
            return false;
        }
        let mut pending = self
            .redirect
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !pending
            .as_ref()
            .is_some_and(|(expected, _)| expected == request)
        {
            return false;
        }
        let (_, sender) = pending.take().expect("matched pending redirect");
        sender.send(response).is_ok()
    }

    fn cancel_redirect(&self) {
        self.redirect
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        self.redirect_waiting.store(false, Ordering::Release);
    }
}

struct CertificateWaitGuard(Arc<CertificateGate>);

impl Drop for CertificateWaitGuard {
    fn drop(&mut self) {
        let mut state = self
            .0
            .response
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.pending = None;
        state.response = None;
        self.0.waiting.store(false, Ordering::Release);
    }
}

struct RedirectWaitGuard(Arc<CertificateGate>);

impl Drop for RedirectWaitGuard {
    fn drop(&mut self) {
        self.0.cancel_redirect();
    }
}

fn validate_control_phase(message: &RdpControlMessage, hello_received: bool) -> anyhow::Result<()> {
    if !hello_received {
        if matches!(message, RdpControlMessage::ClientHello { .. }) {
            return Ok(());
        }
        anyhow::bail!("RDP IPC expected ClientHello before any other message");
    }

    match message {
        RdpControlMessage::ClientHello { .. } => {
            anyhow::bail!("duplicate RDP IPC ClientHello")
        }
        RdpControlMessage::Pong { .. }
        | RdpControlMessage::ServerHello { .. }
        | RdpControlMessage::DesktopReset { .. }
        | RdpControlMessage::FrameUpdateComplete { .. }
        | RdpControlMessage::State { .. }
        | RdpControlMessage::ManagedClipboardEvent { .. }
        | RdpControlMessage::ClipboardTransfer { .. }
        | RdpControlMessage::RedirectRequest(_)
        | RdpControlMessage::CertificateRequest(_)
        | RdpControlMessage::Capability { .. }
        | RdpControlMessage::Error { .. } => {
            anyhow::bail!("RDP IPC helper-only message received from application")
        }
        RdpControlMessage::Ping { .. }
        | RdpControlMessage::Connect { .. }
        | RdpControlMessage::Input { .. }
        | RdpControlMessage::SecureAttention { .. }
        | RdpControlMessage::Resize { .. }
        | RdpControlMessage::ManagedClipboard { .. }
        | RdpControlMessage::Clipboard { .. }
        | RdpControlMessage::ClipboardTransferCancel { .. }
        | RdpControlMessage::RedirectResponse { .. }
        | RdpControlMessage::CertificateResponse { .. }
        | RdpControlMessage::RequestFullFrame { .. }
        | RdpControlMessage::Disconnect { .. } => Ok(()),
    }
}

fn validate_active_session_id(
    active_session_id: Option<&str>,
    received: &str,
) -> anyhow::Result<()> {
    if let Some(active) = active_session_id
        && active != received
    {
        anyhow::bail!(
            "RDP IPC session id mismatch: active session is '{active}', received '{received}'"
        );
    }
    Ok(())
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    connection_diagnostics::install();
    let provider_error = install_crypto_provider()
        .err()
        .map(|error| error.to_string());
    match std::env::var("NYATERM_RDP_HELPER_TEST_MODE").as_deref() {
        Ok("crash") => std::process::exit(91),
        Ok("hang") => loop {
            std::thread::sleep(Duration::from_secs(1));
        },
        _ => {}
    }
    if let Err(error) = run(provider_error).await {
        eprintln!("RDP helper stopped: {error}");
        std::process::exit(1);
    }
}

fn install_crypto_provider() -> anyhow::Result<()> {
    if rustls::crypto::CryptoProvider::get_default().is_some() {
        return Ok(());
    }
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("failed to install the rustls aws-lc-rs CryptoProvider"))
}

/// Keep remote request diagnostics independent of local file clipboard polling.
/// The interval belongs to the control loop, so it also runs in text-only mode
/// while the application sends no new control messages.
async fn receive_control(
    control_rx: &mut tokio_mpsc::UnboundedReceiver<io::Result<RdpControlMessage>>,
    clipboard_tick: &mut tokio::time::Interval,
    clipboard: Option<&ClipboardBridge>,
) -> Option<io::Result<RdpControlMessage>> {
    loop {
        tokio::select! {
            message = control_rx.recv() => return message,
            _ = clipboard_tick.tick() => {
                if let Some(clipboard) = clipboard {
                    clipboard.check_remote_fetch_timeout();
                }
            }
        }
    }
}

async fn run(provider_error: Option<String>) -> anyhow::Result<()> {
    let (output_tx, output_rx) = output::channel_with_limits(64, 1);
    let writer = spawn_stdout_writer(output_rx)?;
    let (control_tx, mut control_rx) =
        tokio_mpsc::unbounded_channel::<io::Result<RdpControlMessage>>();
    let reader = spawn_stdin_reader(control_tx)?;
    let certificate_gate = Arc::new(CertificateGate::default());
    let mut iron_input = None;
    let mut client_task = None;
    let mut output_task = None;
    let mut input_state = InputDatabase::default();
    let mut clipboard_bridge = None;
    let mut hello_received = false;
    let mut frame_update_complete = false;
    let mut managed_clipboard = false;
    let mut active_session_id: Option<String> = None;
    let mut clipboard_tick = tokio::time::interval(CLIPBOARD_TIMEOUT_CHECK_INTERVAL);
    clipboard_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    while let Some(message) = receive_control(
        &mut control_rx,
        &mut clipboard_tick,
        clipboard_bridge.as_deref(),
    )
    .await
    {
        let message = message?;
        validate_control_phase(&message, hello_received)?;
        match message {
            RdpControlMessage::Ping { sequence } => {
                send_control(&output_tx, RdpControlMessage::Pong { sequence })?;
            }
            RdpControlMessage::ClientHello {
                managed_clipboard: requested_clipboard,
                version,
                frame_update_complete: requested_boundaries,
                server_redirection: requested_redirection,
            } => {
                send_control(
                    &output_tx,
                    RdpControlMessage::ServerHello {
                        version: PROTOCOL_VERSION,
                        capabilities: RdpServerCapabilities {
                            managed_clipboard: true,
                            committed_unicode_text: true,
                            secure_attention: true,
                            frame_update_complete: true,
                            server_redirection: true,
                        },
                    },
                )?;
                if version != PROTOCOL_VERSION {
                    // Flush the actual version so older applications can explain
                    // the incompatibility before either side processes Connect.
                    drop(output_tx);
                    writer
                        .join()
                        .map_err(|_| anyhow::anyhow!("RDP stdout writer panicked"))??;
                    anyhow::bail!(
                        "RDP IPC protocol version {version} does not match {PROTOCOL_VERSION}"
                    );
                }
                hello_received = true;
                frame_update_complete = requested_boundaries;
                managed_clipboard = requested_clipboard;
                certificate_gate
                    .redirection_enabled
                    .store(requested_redirection, Ordering::Release);
            }
            RdpControlMessage::Connect {
                session_id,
                mut config,
            } => {
                if !managed_clipboard && config.redirection.clipboard {
                    config.redirection.clipboard = false;
                    send_error(
                        &output_tx,
                        &session_id,
                        RdpErrorKind::Clipboard,
                        "Clipboard disabled: update the application for managed clipboard support",
                        false,
                    )?;
                }
                if config.backend != nyaterm_remote_desktop::RdpBackend::Builtin {
                    send_error(
                        &output_tx,
                        &session_id,
                        RdpErrorKind::Unsupported,
                        "The IronRDP helper only supports the built-in backend",
                        true,
                    )?;
                    continue;
                }
                if let Some(error) = provider_error.as_deref() {
                    send_error(&output_tx, &session_id, RdpErrorKind::Protocol, error, true)?;
                    return Ok(());
                }
                if client_task.is_some() {
                    send_error(
                        &output_tx,
                        &session_id,
                        RdpErrorKind::Protocol,
                        "helper already owns an RDP session",
                        true,
                    )?;
                    continue;
                }
                send_control(
                    &output_tx,
                    RdpControlMessage::State {
                        session_id: session_id.clone(),
                        state: RdpSessionState::Connecting,
                        message: None,
                    },
                )?;
                let connection_gate = certificate_gate.clone();
                let (iron_config, bridge, rdpdr) = build_config(
                    &session_id,
                    &config,
                    output_tx.clone(),
                    connection_gate.clone(),
                )?;
                let (rdp_output_tx, rdp_output_rx) = output_channel_with_pixel_budget(
                    64,
                    NonZeroU32::new(64 * 1024 * 1024).expect("pixel budget is nonzero"),
                );
                let pixel_metrics = rdp_output_tx.clone();
                let rdpdr_attached = rdpdr.is_some();
                let mut client =
                    RdpClient::new(iron_config, rdp_output_tx).with_desktop_update_boundaries();
                if let Some(factory) = rdpdr {
                    client = client.with_rdpdr_backend_factory(factory);
                }
                let input_sender = client.input_sender();
                if let Some(bridge) = bridge.as_deref() {
                    bridge.set_input_sender(input_sender.clone());
                }
                iron_input = Some(input_sender.clone());
                clipboard_bridge = bridge;
                let client_session_id = session_id.clone();
                let client_output_tx = output_tx.clone();
                client_task = Some(
                    thread::Builder::new()
                        .name("nyaterm-ironrdp".to_string())
                        .spawn(move || {
                            let result = catch_unwind(AssertUnwindSafe(|| {
                                #[cfg(windows)]
                                let _ole = rdpdr_attached.then(OleApartment::start);
                                #[cfg(not(windows))]
                                let _ = rdpdr_attached;
                                let runtime = tokio::runtime::Builder::new_current_thread()
                                    .enable_all()
                                    .build()
                                    .expect("failed to create IronRDP runtime");
                                runtime.block_on(client.run());
                                if ipc_metrics_enabled() {
                                    let metrics = pixel_metrics.pixel_budget_snapshot();
                                    eprintln!(
                                        "RDP decoded output current_bytes={} peak_bytes={} blocked_waits={}",
                                        metrics.current_bytes, metrics.peak_bytes, metrics.blocked_waits,
                                    );
                                }
                            }));
                            if let Err(payload) = result {
                                report_ironrdp_panic(
                                    &client_output_tx,
                                    &client_session_id,
                                    payload,
                                );
                            }
                        })?,
                );
                let connected_session_id = session_id.clone();
                output_task = Some(tokio::spawn(forward_output(
                    session_id,
                    rdp_output_rx,
                    output_tx.clone(),
                    input_sender,
                    connection_gate,
                    CONNECTION_TIMEOUT,
                    frame_update_complete,
                )));
                active_session_id = Some(connected_session_id);
            }
            RdpControlMessage::Input { session_id, events } => {
                validate_active_session_id(active_session_id.as_deref(), &session_id)?;
                let Some(sender) = iron_input.as_ref() else {
                    send_error(
                        &output_tx,
                        &session_id,
                        RdpErrorKind::Protocol,
                        "RDP session is not connected",
                        false,
                    )?;
                    continue;
                };
                validate_input_events(&events)?;
                for event in events {
                    convert_and_send_input(sender, event, &mut input_state).await?;
                }
            }
            RdpControlMessage::SecureAttention { session_id } => {
                validate_active_session_id(active_session_id.as_deref(), &session_id)?;
                let Some(sender) = iron_input.as_ref() else {
                    send_error(
                        &output_tx,
                        &session_id,
                        RdpErrorKind::Protocol,
                        "RDP session is not connected",
                        false,
                    )?;
                    continue;
                };
                send_reliable_iron_input(
                    sender,
                    IronInput::FastPath(secure_attention_input(&input_state)),
                )
                .await?;
            }
            RdpControlMessage::Resize {
                session_id,
                metrics,
            } => {
                validate_active_session_id(active_session_id.as_deref(), &session_id)?;
                let Some(sender) = iron_input.as_ref() else {
                    send_error(
                        &output_tx,
                        &session_id,
                        RdpErrorKind::Protocol,
                        "RDP session is not connected",
                        false,
                    )?;
                    continue;
                };
                let width = u16::try_from(metrics.width).unwrap_or(u16::MAX);
                let height = u16::try_from(metrics.height).unwrap_or(u16::MAX);
                send_iron_input(
                    sender,
                    IronInput::Resize {
                        width,
                        height,
                        scale_factor: metrics.desktop_scale_factor,
                        physical_size: metrics.physical_size_mm,
                    },
                )?;
            }
            RdpControlMessage::RequestFullFrame { session_id } => {
                validate_active_session_id(active_session_id.as_deref(), &session_id)?;
                if let Some(sender) = iron_input.as_ref() {
                    forward_full_frame_request(sender)?;
                } else {
                    send_error(
                        &output_tx,
                        &session_id,
                        RdpErrorKind::Protocol,
                        "RDP session is not connected",
                        false,
                    )?;
                }
            }
            RdpControlMessage::RedirectResponse { request, response } => {
                validate_active_session_id(active_session_id.as_deref(), &request.session_id)?;
                if !certificate_gate.redirection_enabled.load(Ordering::Acquire) {
                    anyhow::bail!("unnegotiated RDP redirect response");
                }
                certificate_gate.respond_redirect(&request, response);
            }
            RdpControlMessage::CertificateResponse {
                request_id,
                response,
            } => {
                certificate_gate.respond_certificate(&request_id, response);
            }
            RdpControlMessage::ManagedClipboard {
                session_id,
                command,
            } => {
                validate_active_session_id(active_session_id.as_deref(), &session_id)?;
                anyhow::ensure!(managed_clipboard, "Managed clipboard was not negotiated");
                if let Some(bridge) = clipboard_bridge.as_ref() {
                    let result = bridge.enqueue(command);
                    if let Err(error) = result {
                        send_error(
                            &output_tx,
                            &session_id,
                            RdpErrorKind::Clipboard,
                            &error.to_string(),
                            false,
                        )?;
                    }
                }
            }
            RdpControlMessage::Clipboard {
                session_id,
                text: _,
                generation: _,
            } => {
                validate_active_session_id(active_session_id.as_deref(), &session_id)?;
                // With clipboard redirection off there is no CLIPRDR channel to
                // feed. The application already stops sending events for this
                // session; ignore any in-flight event instead of failing it.
                let Some(bridge) = clipboard_bridge.as_ref() else {
                    continue;
                };
                let _ = bridge; // Legacy payloads cannot bypass managed authorization.
            }
            RdpControlMessage::ClipboardTransferCancel {
                session_id,
                transfer_id,
            } => {
                validate_active_session_id(active_session_id.as_deref(), &session_id)?;
                if let Some(bridge) = clipboard_bridge.as_ref() {
                    bridge.cancel_transfer(&transfer_id);
                }
            }
            RdpControlMessage::Disconnect { session_id } => {
                certificate_gate.cancel();
                validate_active_session_id(active_session_id.as_deref(), &session_id)?;
                if let Some(bridge) = clipboard_bridge.take() {
                    bridge.stop();
                }
                send_control(
                    &output_tx,
                    RdpControlMessage::State {
                        session_id: session_id.clone(),
                        state: RdpSessionState::Disconnecting,
                        message: None,
                    },
                )?;
                if let Some(sender) = iron_input.as_ref() {
                    // Bypasses the bounded input queue on purpose: a full queue must
                    // not be able to stop a disconnect from being requested.
                    sender.request_graceful_close();
                }
                if let Some(task) = client_task.take() {
                    let deadline = std::time::Instant::now() + Duration::from_millis(700);
                    while !task.is_finished() && std::time::Instant::now() < deadline {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    if task.is_finished() {
                        let _ = task.join();
                    }
                }
                if let Some(sender) = iron_input.take() {
                    sender.request_close();
                }
                if let Some(mut task) = output_task.take()
                    && tokio::time::timeout(Duration::from_millis(50), &mut task)
                        .await
                        .is_err()
                {
                    task.abort();
                    let _ = task.await;
                }
                send_control(
                    &output_tx,
                    RdpControlMessage::State {
                        session_id,
                        state: RdpSessionState::Disconnected,
                        message: None,
                    },
                )?;
                break;
            }
            RdpControlMessage::Pong { .. }
            | RdpControlMessage::ServerHello { .. }
            | RdpControlMessage::DesktopReset { .. }
            | RdpControlMessage::FrameUpdateComplete { .. }
            | RdpControlMessage::State { .. }
            | RdpControlMessage::ManagedClipboardEvent { .. }
            | RdpControlMessage::ClipboardTransfer { .. }
            | RdpControlMessage::RedirectRequest(_)
            | RdpControlMessage::CertificateRequest(_)
            | RdpControlMessage::Capability { .. }
            | RdpControlMessage::Error { .. } => {
                anyhow::bail!("RDP IPC helper-only message received from application");
            }
        }
    }

    certificate_gate.cancel();
    if let Some(bridge) = clipboard_bridge {
        bridge.stop();
    }
    if let Some(sender) = iron_input {
        sender.request_close();
    }
    if let Some(task) = output_task {
        task.abort();
        let _ = task.await;
    }
    drop(output_tx);
    let _ = reader.join();
    writer
        .join()
        .map_err(|_| anyhow::anyhow!("RDP stdout writer panicked"))??;
    Ok(())
}

/// Pump outbound packets to stdout.
///
/// Everything already queued is coalesced into buffered writes. Submission
/// boundaries flush immediately, even if more pixels are already queued, so the
/// application can present a complete update while the producer stays busy.
fn spawn_stdout_writer(
    output_rx: OutputReceiver,
) -> io::Result<thread::JoinHandle<io::Result<()>>> {
    thread::Builder::new()
        .name("nyaterm-rdp-stdout".to_string())
        .spawn(move || {
            let mut stdout = BufWriter::with_capacity(STDOUT_BUFFER_BYTES, io::stdout().lock());
            let mut pending_leases = Vec::new();
            let result = (|| {
                while let Ok(outbound) = output_rx.recv() {
                    write_outbound(&mut stdout, outbound, &mut pending_leases)?;
                    while let Ok(outbound) = output_rx.try_recv() {
                        write_outbound(&mut stdout, outbound, &mut pending_leases)?;
                    }
                    stdout.flush()?;
                    pending_leases.clear();
                }
                stdout.flush()
            })();
            // BufWriter may attempt one final flush while dropping after an I/O error.
            // Keep every lease until that writer and its bounded scratch are gone.
            drop(stdout);
            drop(pending_leases);
            result
        })
}

fn write_outbound(
    writer: &mut impl io::Write,
    outbound: Outbound,
    pending_leases: &mut Vec<OutputPixelLease>,
) -> io::Result<()> {
    let started = ipc_metrics_enabled().then(Instant::now);
    let complete = matches!(
        &outbound,
        Outbound::Control(message) if matches!(**message, RdpControlMessage::FrameUpdateComplete { .. })
    );
    let heartbeat = matches!(
        &outbound,
        Outbound::Control(message) if matches!(**message, RdpControlMessage::Pong { .. })
    );
    let packet = match outbound {
        Outbound::Control(message) => encode_control(&message)?,
        Outbound::Packet(packet) => packet,
        Outbound::BudgetedPacket { packet, lease } => {
            // The caller retains leases through the flush, including partial-write errors.
            pending_leases.extend(lease);
            packet
        }
    };
    write_packet_into(writer, &packet)?;
    if complete || heartbeat {
        writer.flush()?;
        pending_leases.clear();
    }
    if let Some(started) = started {
        eprintln!(
            "RDP IPC bytes={} write_flush_us={} complete={}",
            packet.encoded_len()?,
            started.elapsed().as_micros(),
            u8::from(complete),
        );
    }
    Ok(())
}

fn ipc_metrics_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("NYATERM_RDP_METRICS").as_deref() == Ok("1"))
}

async fn send_desktop_packet(
    output_tx: &OutputSender,
    packet: Packet,
    lease: Option<OutputPixelLease>,
) -> io::Result<()> {
    let started = ipc_metrics_enabled().then(Instant::now);
    output_tx
        .send_async(Outbound::BudgetedPacket { packet, lease })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "RDP stdout writer stopped"))?;
    if let Some(started) = started {
        eprintln!("RDP output queue wait_us={}", started.elapsed().as_micros());
    }
    Ok(())
}

fn spawn_stdin_reader(
    control_tx: tokio_mpsc::UnboundedSender<io::Result<RdpControlMessage>>,
) -> io::Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("nyaterm-rdp-stdin".to_string())
        .spawn(move || {
            let mut stdin = io::stdin().lock();
            loop {
                match read_packet(&mut stdin)
                    .and_then(|packet| packet.map(|packet| decode_control(&packet)).transpose())
                {
                    Ok(Some(message)) => {
                        let disconnect = matches!(message, RdpControlMessage::Disconnect { .. });
                        if control_tx.send(Ok(message)).is_err() || disconnect {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        let _ = control_tx.send(Err(error));
                        break;
                    }
                }
            }
        })
}

type BuiltRdpConfig = (
    ironrdp_client::config::Config,
    Option<Arc<ClipboardBridge>>,
    Option<Box<dyn RdpdrBackendFactory + Send>>,
);

/// Whether the Client Info PDU asks the server to log the user in.
///
/// xrdp only copies the password out of the Info Packet when `INFO_AUTOLOGON`
/// is set; with the flag clear it discards whatever credentials the client sent
/// and falls back to its own logon window. From the outside that looks exactly
/// like "connected but never logged in" — the saved password was transmitted,
/// read as part of the packet, and then ignored. Windows servers use the flag
/// the same way (mstsc sets it whenever it has credentials to send), so this is
/// protocol behaviour, not an xrdp quirk.
///
/// An empty password must not set it: the server would then log on with nothing
/// instead of offering the logon screen the user can type into, which is how a
/// passwordless account and a "no authentication" connection both stay usable.
fn autologon_requested(config: &RdpSessionConfig) -> bool {
    config
        .password
        .as_ref()
        .is_some_and(|password| !password.expose_secret().is_empty())
}

fn build_config(
    session_id: &str,
    config: &RdpSessionConfig,
    output_tx: OutputSender,
    certificate_gate: Arc<CertificateGate>,
) -> anyhow::Result<BuiltRdpConfig> {
    let destination = Destination::from_parts(config.host.clone(), config.port);
    let certificate_identity = Arc::new(Mutex::new(destination.clone()));
    let verifier_identity = certificate_identity.clone();
    let redirect_gate = certificate_gate.clone();
    let certificate_output_tx = output_tx.clone();
    // IronRDP calls this only when the platform trust store rejects the chain, which
    // for RDP is the common case (self-signed host certificates). A chain the store
    // already trusts is accepted without a prompt.
    let verifier: ironrdp_tls::CertificateValidationCallback =
        Arc::new(move |der, endpoint, validation_error| {
            // Trust records and user prompts belong to the configured server. Upstream
            // may now follow redirects; never label another endpoint as this host.
            let identity = verifier_identity
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            if endpoint != identity.to_string() {
                return false;
            }
            let host = identity.name().to_owned();
            let port = identity.port();
            let request_id = Uuid::new_v4().to_string();
            let fingerprint = Sha256::digest(der)
                .iter()
                .map(|byte| format!("{byte:02X}"))
                .collect::<Vec<_>>()
                .join(":");
            let parsed = x509_cert::Certificate::from_der(der).ok();
            let request = RdpCertificateRequest {
                request_id: request_id.clone(),
                host: host.clone(),
                port,
                sha256_fingerprint: fingerprint,
                subject: parsed
                    .as_ref()
                    .map(|cert| cert.tbs_certificate.subject.to_string()),
                issuer: parsed
                    .as_ref()
                    .map(|cert| cert.tbs_certificate.issuer.to_string()),
                valid_from: parsed
                    .as_ref()
                    .map(|cert| cert.tbs_certificate.validity.not_before.to_string()),
                valid_to: parsed
                    .as_ref()
                    .map(|cert| cert.tbs_certificate.validity.not_after.to_string()),
            };
            let _ = validation_error;
            {
                let mut state = certificate_gate
                    .response
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if state.cancelled {
                    return false;
                }
                state.pending = Some(request_id.clone());
                state.response = None;
                certificate_gate.waiting.store(true, Ordering::Release);
            }
            let _guard = CertificateWaitGuard(certificate_gate.clone());
            let deadline = std::time::Instant::now() + Duration::from_secs(120);
            let mut message = Outbound::control(RdpControlMessage::CertificateRequest(request));
            loop {
                if std::time::Instant::now() >= deadline
                    || certificate_gate
                        .response
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .cancelled
                {
                    return false;
                }
                match certificate_output_tx.try_send(message) {
                    Ok(()) => break,
                    Err(mpsc::TrySendError::Disconnected(_)) => return false,
                    Err(mpsc::TrySendError::Full(returned)) => {
                        message = returned;
                        // TLS invokes this synchronous callback outside the IPC dispatcher.
                        // Bound backpressure here so shutdown can still release the verifier.
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            }
            let mut slot = certificate_gate
                .response
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let accepted = loop {
                if slot.cancelled {
                    break false;
                }
                let now = std::time::Instant::now();
                if now >= deadline {
                    break false;
                }
                if let Some(response) = slot.response.take() {
                    break !matches!(response, RdpCertificateResponse::Reject);
                }
                let waited = certificate_gate.changed.wait_timeout(slot, deadline - now);
                slot = match waited {
                    Ok((slot, _)) => slot,
                    Err(poisoned) => poisoned.into_inner().0,
                };
            };
            drop(slot);
            accepted
        });
    let platform = if cfg!(target_os = "windows") {
        MajorPlatformType::WINDOWS
    } else if cfg!(target_os = "macos") {
        MajorPlatformType::OSX
    } else {
        MajorPlatformType::UNIX
    };
    let color_depth = if config.display.color_depth == 16 {
        16
    } else {
        32
    };
    // The custom static channel is the only CLIPRDR backend. With the switch
    // off, neither the channel nor its native clipboard watcher is created.
    let clipboard = config
        .redirection
        .clipboard
        .then(|| ClipboardBridge::new(session_id.to_string(), output_tx.clone(), true));
    let rdpdr = rdpdr_selection(&config.redirection);
    let audio_mode = match config.redirection.audio {
        // Matches IMsRdpClientSecuredSettings::AudioRedirectionMode in the
        // Microsoft COM docs: 0 redirects playback to this computer, 1 leaves
        // it on the remote computer, 2 disables sound redirection. IronRDP's
        // AudioMode uses the same audiomode numbering.
        RdpAudioMode::Local => IronAudioMode::RedirectToClient,
        RdpAudioMode::Remote => IronAudioMode::PlayOnServer,
        RdpAudioMode::NoAudio => IronAudioMode::Disabled,
    };
    if rdpdr.is_none() && device_redirection_requested(&config.redirection) {
        eprintln!("RDP device redirection unavailable on this platform; continuing without RDPDR");
    }
    // CredSSP is a negotiation choice, not a function of whether a password is
    // already in memory. Deriving it from `password.is_some()` silently downgraded
    // every first connection without a saved secret to TLS-only; a host that
    // requires NLA rejected that negotiation before the user could log in.
    // Callers that explicitly want the server-side login screen must turn NLA
    // off themselves.
    let use_credssp = config.use_nla;
    let autologon = autologon_requested(config);
    let gfx_effective =
        graphics_pipeline_effective(config.display.graphics_pipeline, config.display.color_depth);
    // One line per connection, always: it is the only record that this process
    // negotiated a session at all, and it carries no host, account, or password.
    // Options are what separate "the graphics pipeline was never asked for" from
    // "the server refused it" when a log is all you have.
    eprintln!(
        "RDP session options width={} height={} scale={} depth={} gfx_requested={} gfx_effective={} perf=0x{:X} nla={} autologon={} console={} clipboard={} drives={} printers={} ports={} smartcard={} microphone={} audio={:?}",
        config.display.width,
        config.display.height,
        config.display.desktop_scale_factor,
        color_depth,
        u8::from(config.display.graphics_pipeline),
        u8::from(gfx_effective),
        performance_flags_bits(&config.display),
        u8::from(use_credssp),
        u8::from(autologon),
        u8::from(config.administrative_session),
        u8::from(config.redirection.clipboard),
        u8::from(rdpdr.as_ref().is_some_and(|selection| selection.drives)),
        u8::from(rdpdr.as_ref().is_some_and(|selection| selection.printers)),
        u8::from(rdpdr.as_ref().is_some_and(|selection| selection.ports)),
        u8::from(rdpdr.as_ref().is_some_and(|selection| selection.smartcards)),
        u8::from(config.redirection.microphone),
        config.redirection.audio,
    );
    let mut builder = ConfigBuilder::new()
        .with_destination(destination)
        .with_username(config.username.clone())
        .with_domain(config.domain.clone())
        .with_password(
            config
                .password
                .as_ref()
                .map(|password| password.expose_secret().to_owned())
                .unwrap_or_default(),
        )
        .with_client_build(10_001)
        .with_client_dir("C:\\Windows\\System32\\mstscax.dll")
        .with_client_name(resolve_client_name())
        .with_platform(platform)
        .with_desktop_width(u16::try_from(config.display.width).unwrap_or(1920))
        .with_desktop_height(u16::try_from(config.display.height).unwrap_or(1080))
        .with_color_depth(color_depth)
        // Missing saved settings preserve IronRDP's previous default (0x86).
        .with_performance_flags(PerformanceFlags::from_bits_truncate(
            performance_flags_bits(&config.display),
        ))
        .with_graphics_pipeline(gfx_effective)
        // `none` authentication must not submit a password or enter CredSSP.
        .with_credssp(use_credssp)
        .with_tls(!use_credssp)
        // Prefer the modern rustls profile and retry only a TLS handshake
        // compatibility failure with the platform TLS provider. This keeps
        // NLA/CredSSP enabled while matching old Schannel implementations.
        .with_tls_compatibility(ironrdp_client::config::TlsCompatibility::Auto)
        // Without INFO_AUTOLOGON the Info Packet credentials are advisory: the
        // server shows its own logon screen and the saved password goes unused.
        .with_autologon(autologon)
        // Request administrative logon; the server controls session assignment.
        .with_administrative_session(config.administrative_session)
        .with_codecs(Vec::new())
        .with_pointer_software_rendering(false)
        .with_certificate_validation(ironrdp_tls::CertificateValidation::Strict)
        .with_certificate_validation_callback(verifier)
        // The custom static channel is the sole CLIPRDR backend on every platform.
        .with_clipboard(if clipboard.is_some() {
            ClipboardType::Enable
        } else {
            ClipboardType::Disable
        })
        .with_audio_mode(audio_mode)
        .with_audio_capture(config.redirection.microphone)
        .with_rdpdr(rdpdr.is_some())
        .with_drive_redirection(
            if rdpdr.as_ref().is_some_and(|selection| selection.drives) {
                // No watcher is attached, so never announce DynamicDrives.
                drive_redirection(&config.redirection.drive_letters)
            } else {
                DriveRedirection::default()
            },
        )
        .with_ports(rdpdr.as_ref().is_some_and(|selection| selection.ports))
        .with_printers(rdpdr.as_ref().is_some_and(|selection| selection.printers))
        .with_smartcard(rdpdr.as_ref().is_some_and(|selection| selection.smartcards));
    if let Some(clipboard_factory) = clipboard.clone() {
        builder = builder.with_static_channel(move |_| Some(clipboard_factory.cliprdr_client()));
    }
    // Zero means the caller had no panel-derived scale to ask for, which is what
    // a fixed-size connection and every pre-existing saved connection send.
    // Negotiating the scale together with the size is what keeps the desktop from
    // being re-negotiated a moment after the session is up.
    if (100..=500).contains(&config.display.desktop_scale_factor) {
        builder = builder.with_desktop_scale_factor(config.display.desktop_scale_factor);
    }
    if let Some(relay) = &config.relay {
        relay.validate().map_err(anyhow::Error::msg)?;
        builder = builder.with_direct_tcp_proxy(
            relay.address,
            relay.token.expose_secret().as_bytes().to_vec(),
        );
    }
    if redirect_gate.redirection_enabled.load(Ordering::Acquire) {
        let redirect_session_id = session_id.to_owned();
        let relay_required = config.relay.is_some();
        let redirect_output = output_tx.clone();
        builder = builder.with_redirection_handler(Arc::new(move |target| {
            let gate = redirect_gate.clone();
            let identity = certificate_identity.clone();
            let output = redirect_output.clone();
            let request = RdpRedirectRequest {
                session_id: redirect_session_id.clone(),
                request_id: Uuid::new_v4().to_string(),
                generation: 1,
                hop: target.hop,
                host: target.host,
                port: target.port,
                connect_hosts: target.connect_hosts,
            };
            Box::pin(async move {
                request
                    .validate()
                    .map_err(|error| ironrdp_connector::reason_err!("Redirect", "{error}"))?;
                let (sender, receiver) = tokio::sync::oneshot::channel();
                {
                    let state = gate
                        .response
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    if state.cancelled {
                        return Err(ironrdp_connector::reason_err!(
                            "Redirect",
                            "redirect preparation cancelled"
                        ));
                    }
                    *gate
                        .redirect
                        .lock()
                        .unwrap_or_else(|error| error.into_inner()) =
                        Some((request.clone(), sender));
                    gate.redirect_waiting.store(true, Ordering::Release);
                }
                let _guard = RedirectWaitGuard(gate.clone());
                let send_request = request.clone();
                let response = tokio::time::timeout(Duration::from_secs(120), async move {
                    let mut message =
                        Outbound::control(RdpControlMessage::RedirectRequest(send_request));
                    loop {
                        if gate
                            .response
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .cancelled
                        {
                            return Err("redirect preparation cancelled");
                        }
                        match output.try_send(message) {
                            Ok(()) => break,
                            Err(mpsc::TrySendError::Disconnected(_)) => {
                                return Err("redirect output channel closed");
                            }
                            Err(mpsc::TrySendError::Full(returned)) => {
                                message = returned;
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                        }
                    }
                    receiver.await.map_err(|_| "redirect preparation cancelled")
                })
                .await
                .map_err(|_| {
                    ironrdp_connector::reason_err!("Redirect", "redirect preparation timed out")
                })?
                .map_err(|error| ironrdp_connector::reason_err!("Redirect", "{error}"))?;
                let route = match response {
                    RdpRedirectResponse::Ready { relay: Some(relay) } => {
                        relay.validate().map_err(|error| {
                            ironrdp_connector::reason_err!("Redirect", "{error}")
                        })?;
                        ironrdp_client::config::RedirectionRoute::Relay {
                            address: relay.address,
                            authentication: relay.token.expose_secret().as_bytes().to_vec(),
                        }
                    }
                    RdpRedirectResponse::Ready { relay: None } if !relay_required => {
                        ironrdp_client::config::RedirectionRoute::Direct
                    }
                    RdpRedirectResponse::Ready { relay: None } => {
                        return Err(ironrdp_connector::reason_err!(
                            "Redirect",
                            "redirected connection requires a relay"
                        ));
                    }
                    RdpRedirectResponse::Rejected { message } => {
                        return Err(ironrdp_connector::reason_err!("Redirect", "{message}"));
                    }
                };
                *identity.lock().unwrap_or_else(|error| error.into_inner()) =
                    Destination::from_parts(request.host, request.port);
                Ok(route)
            })
        }));
    }
    let config = builder.build()?;
    Ok((config, clipboard, rdpdr.map(|selection| selection.factory)))
}

/// RDPDR devices actually available on this client.
///
/// The channel is only attached with a backend factory: IronRDP otherwise
/// registers a no-op device channel. Keep the advertised device bits and the
/// factory in one value so a platform that cannot provide a device never
/// advertises it to the server.
struct RdpdrSelection {
    factory: Box<dyn RdpdrBackendFactory + Send>,
    drives: bool,
    printers: bool,
    ports: bool,
    smartcards: bool,
}

fn device_redirection_requested(redirection: &RdpRedirectionConfig) -> bool {
    redirection.drives || redirection.printers || redirection.ports || redirection.smartcards
}

/// Translate the editor's drive picker into IronRDP's `drivestoredirect`
/// policy. `"*"` keeps the historical all-drives behavior; an explicit letter
/// set is advertised as `C:\;D:\`, and an empty string advertises no drives.
/// Derives the RDP share name announced for a configured local directory.
/// Falls back to a stable name when the path has no usable final component.
fn drive_name_for_path(path: &str, fallback: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty() && !name.contains('\0'))
        .unwrap_or(fallback)
        .to_owned()
}

fn drive_redirection(spec: &str) -> DriveRedirection {
    if spec.trim() == RDP_ALL_DRIVES {
        return DriveRedirection::all().with_dynamic(false);
    }
    let value = parse_rdp_drive_letters(spec)
        .into_iter()
        .map(|letter| format!("{letter}:\\"))
        .collect::<Vec<_>>()
        .join(";");
    DriveRedirection::parse(&value).with_dynamic(false)
}

fn rdpdr_selection(redirection: &RdpRedirectionConfig) -> Option<RdpdrSelection> {
    #[cfg(windows)]
    {
        use ironrdp_rdpdr_native::{
            FIRST_NAMED_DRIVE_DEVICE_ID, LogicalDriveSelection, RedirectedDrive,
            WindowsPortRedirection, WindowsPrinterRedirection, WindowsPrinterSelection,
            WindowsRdpdrBackendFactory,
        };

        if !device_redirection_requested(redirection) {
            return None;
        }
        // The custom directory is an independent named drive. Validate it in
        // isolation so a bad path only drops that share, not drive redirection
        // as a whole (the letter picks must still work).
        let mut initial_drives = Vec::new();
        if redirection.drives && !redirection.custom_drive_path.trim().is_empty() {
            let path = redirection.custom_drive_path.trim();
            match RedirectedDrive::new(
                FIRST_NAMED_DRIVE_DEVICE_ID,
                drive_name_for_path(path, "Custom"),
                path,
                false,
            ) {
                Ok(drive) => initial_drives.push(drive),
                Err(error) => tracing::warn!(%error, path, "ignoring invalid custom RDP drive"),
            }
        }
        let mut factory = WindowsRdpdrBackendFactory::from_drives(initial_drives).ok()?;
        if redirection.drives {
            // Announce exactly the letters selected in the connection editor.
            // `"*"` expands to all 26 letters, preserving the old "every local
            // drive" behavior; an empty string announces none. Do not probe
            // volumes here: this runs before COM init on the IPC thread, and
            // probing could omit the very drive the user selected.
            factory = factory
                .with_logical_drives(LogicalDriveSelection::from_letters(
                    false,
                    parse_rdp_drive_letters(&redirection.drive_letters),
                ))
                .ok()?;
        }
        let printers = if redirection.printers {
            WindowsPrinterRedirection::new(WindowsPrinterSelection::All)
        } else {
            WindowsPrinterRedirection::disabled()
        };
        let factory = factory
            .with_smartcard(redirection.smartcards)
            .with_printer_redirection(printers)
            .with_port_redirection(WindowsPortRedirection::from_enabled(redirection.ports));
        Some(RdpdrSelection {
            factory: Box::new(factory),
            drives: redirection.drives,
            printers: redirection.printers,
            ports: redirection.ports,
            smartcards: redirection.smartcards,
        })
    }
    #[cfg(not(windows))]
    {
        use ironrdp_rdpdr_native::backend::NixRdpdrBackendFactory;

        // Linux/macOS have no drive letters: the single configured directory
        // (defaulting to home) is exposed as one share.
        if !redirection.drives {
            return None;
        }
        let configured = redirection.custom_drive_path.trim();
        let (root, name) = if configured.is_empty() {
            (dirs::home_dir()?.to_str()?.to_owned(), "HOME".to_owned())
        } else {
            (
                configured.to_owned(),
                drive_name_for_path(configured, "HOME"),
            )
        };
        let factory = NixRdpdrBackendFactory::new(root).with_drive(1, name);
        Some(RdpdrSelection {
            factory: Box::new(factory),
            drives: true,
            printers: false,
            ports: false,
            smartcards: false,
        })
    }
}

fn graphics_pipeline_effective(requested: bool, color_depth: u8) -> bool {
    requested && color_depth == 32
}

/// [MS-RDPBCGR] 2.2.1.11.1 performance flags, as a raw bit pattern.
///
/// Kept as a plain `u32` so the mapping can be tested without an IronRDP value.
/// The four `disable_*` settings are inverted on purpose: they match the names
/// mRemoteNG uses, where enabling the switch means the effect is turned off.
fn performance_flags_bits(display: &RdpDisplayConfig) -> u32 {
    const DISABLE_WALLPAPER: u32 = 0x0000_0001;
    const DISABLE_FULL_WINDOW_DRAG: u32 = 0x0000_0002;
    const DISABLE_MENU_ANIMATIONS: u32 = 0x0000_0004;
    const DISABLE_THEMING: u32 = 0x0000_0008;
    const DISABLE_CURSOR_SHADOW: u32 = 0x0000_0020;
    const DISABLE_CURSOR_BLINKING: u32 = 0x0000_0040;
    const ENABLE_FONT_SMOOTHING: u32 = 0x0000_0080;
    const ENABLE_DESKTOP_COMPOSITION: u32 = 0x0000_0100;

    let mut flags = 0;
    if !display.display_wallpaper {
        flags |= DISABLE_WALLPAPER;
    }
    if display.disable_full_window_drag {
        flags |= DISABLE_FULL_WINDOW_DRAG;
    }
    if display.disable_menu_animations {
        flags |= DISABLE_MENU_ANIMATIONS;
    }
    if !display.display_themes {
        flags |= DISABLE_THEMING;
    }
    if display.disable_cursor_shadow {
        flags |= DISABLE_CURSOR_SHADOW;
    }
    if display.disable_cursor_blinking {
        flags |= DISABLE_CURSOR_BLINKING;
    }
    if display.enable_font_smoothing {
        flags |= ENABLE_FONT_SMOOTHING;
    }
    if display.enable_desktop_composition {
        flags |= ENABLE_DESKTOP_COMPOSITION;
    }
    flags
}

struct DesktopPayload {
    framebuffer_width: u32,
    framebuffer_height: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    // Return budget only after the associated allocation drops.
    pixel_lease: Option<OutputPixelLease>,
}

#[derive(Debug)]
struct PreparedDesktopUpdate {
    reset: Option<(u64, u32, u32)>,
    frame: RdpFrameEvent,
    pixel_lease: Option<OutputPixelLease>,
}

#[derive(Default)]
struct DesktopOutputState {
    epoch: u64,
    extent: Option<(u32, u32)>,
    sequence: u64,
    pending: bool,
}

impl DesktopOutputState {
    fn connection_reset(&mut self) {
        self.extent = None;
        self.sequence = 0;
        self.pending = false;
    }

    fn complete(&mut self) -> Result<Option<(u64, u64)>, &'static str> {
        if !self.pending {
            return Ok(None);
        }
        let sequence = self
            .sequence
            .checked_add(1)
            .ok_or("desktop submission sequence exhausted")?;
        self.sequence = sequence;
        self.pending = false;
        Ok(Some((self.epoch, sequence)))
    }

    fn prepare(&mut self, payload: DesktopPayload) -> Result<PreparedDesktopUpdate, &'static str> {
        validate_framebuffer_dimensions(
            payload.framebuffer_width,
            payload.framebuffer_height,
            RDP_FRAMEBUFFER_LIMITS,
        )
        .map_err(|_| "framebuffer dimensions are outside the supported range")?;
        if payload.width == 0
            || payload.height == 0
            || payload
                .x
                .checked_add(payload.width)
                .is_none_or(|right| right > payload.framebuffer_width)
            || payload
                .y
                .checked_add(payload.height)
                .is_none_or(|bottom| bottom > payload.framebuffer_height)
        {
            return Err("desktop update region is outside the framebuffer");
        }
        let stride = payload
            .width
            .checked_mul(4)
            .ok_or("desktop update stride overflowed")?;
        let expected_len = usize::try_from(stride)
            .ok()
            .and_then(|stride| {
                usize::try_from(payload.height)
                    .ok()
                    .and_then(|height| stride.checked_mul(height))
            })
            .ok_or("desktop update payload length overflowed")?;
        if payload.pixels.len() != expected_len {
            return Err("desktop update pixel payload has an invalid length");
        }

        let extent = (payload.framebuffer_width, payload.framebuffer_height);
        let reset = if self.extent == Some(extent) {
            None
        } else {
            self.epoch = self.epoch.checked_add(1).ok_or("desktop epoch exhausted")?;
            self.extent = Some(extent);
            self.sequence = 0;
            Some((self.epoch, extent.0, extent.1))
        };
        self.pending = true;
        let full = payload.x == 0
            && payload.y == 0
            && payload.width == payload.framebuffer_width
            && payload.height == payload.framebuffer_height;
        Ok(PreparedDesktopUpdate {
            pixel_lease: payload.pixel_lease,
            reset,
            frame: RdpFrameEvent::Bitmap {
                epoch: self.epoch,
                full,
                x: payload.x,
                y: payload.y,
                width: payload.width,
                height: payload.height,
                stride,
                format: PixelFormat::Bgra8,
                pixels: payload.pixels.into(),
            },
        })
    }
}

fn desktop_update_payload(update: DesktopUpdate) -> Result<DesktopPayload, &'static str> {
    let (buffer, framebuffer_width, framebuffer_height, region, pixel_lease) =
        update.into_parts_with_lease();
    if pixel_lease.is_some() && buffer.len().saturating_mul(4) > 4 * 1024 * 1024 {
        return Err("budgeted desktop stripe exceeds conversion scratch limit");
    }
    let width = region
        .right
        .checked_sub(region.left)
        .and_then(|width| width.checked_add(1))
        .ok_or("desktop update width overflowed")?;
    let height = region
        .bottom
        .checked_sub(region.top)
        .and_then(|height| height.checked_add(1))
        .ok_or("desktop update height overflowed")?;
    Ok(DesktopPayload {
        pixel_lease,
        framebuffer_width: u32::from(framebuffer_width.get()),
        framebuffer_height: u32::from(framebuffer_height.get()),
        x: u32::from(region.left),
        y: u32::from(region.top),
        width: u32::from(width),
        height: u32::from(height),
        pixels: rgb_u32_to_bgra(buffer),
    })
}

fn full_image_payload(
    buffer: Vec<u32>,
    width: u16,
    height: u16,
) -> Result<DesktopPayload, &'static str> {
    Ok(DesktopPayload {
        pixel_lease: None,
        framebuffer_width: u32::from(width),
        framebuffer_height: u32::from(height),
        x: 0,
        y: 0,
        width: u32::from(width),
        height: u32::from(height),
        pixels: rgb_u32_to_bgra(buffer),
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "forwards one complete desktop state transition"
)]
async fn forward_desktop_update(
    session_id: &str,
    output_tx: &OutputSender,
    input_tx: &RdpInputSender,
    desktop: &mut DesktopOutputState,
    connected: &mut bool,
    cursor_shape: &CursorShape,
    cursor_position: CursorPosition,
    cursor_visible: bool,
    payload: Result<DesktopPayload, &'static str>,
) -> Result<(), ()> {
    let prepared = payload.and_then(|payload| desktop.prepare(payload));
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(reason) => {
            let _ = output_tx.send(Outbound::control(RdpControlMessage::Error {
                session_id: session_id.to_string(),
                error: RdpError::new(RdpErrorKind::Protocol, reason),
                fatal: true,
            }));
            input_tx.request_close();
            return Err(());
        }
    };

    if let Some((epoch, width, height)) = prepared.reset {
        output_tx
            .send(Outbound::control(RdpControlMessage::DesktopReset {
                session_id: session_id.to_string(),
                epoch,
                width,
                height,
            }))
            .map_err(|_| ())?;
        if !*connected {
            *connected = true;
            output_tx
                .send(Outbound::control(RdpControlMessage::State {
                    session_id: session_id.to_string(),
                    state: RdpSessionState::Connected,
                    message: None,
                }))
                .map_err(|_| ())?;
        }
        send_cursor(
            output_tx,
            session_id,
            &RemoteCursorEvent::Shape(cursor_shape.clone()),
        )?;
        send_cursor(
            output_tx,
            session_id,
            &RemoteCursorEvent::Position(cursor_position),
        )?;
        send_cursor(
            output_tx,
            session_id,
            &RemoteCursorEvent::Visibility(CursorVisibility {
                visible: cursor_visible,
            }),
        )?;
    }

    send_desktop_frame_with_lease(
        session_id,
        prepared.frame,
        output_tx,
        FRAME_PAYLOAD_LIMIT,
        prepared.pixel_lease,
    )
    .await
    .map_err(|error| {
        let kind = if error.kind() == io::ErrorKind::OutOfMemory {
            RdpErrorKind::ResourceExhausted
        } else {
            RdpErrorKind::Protocol
        };
        let _ = output_tx.send(Outbound::control(RdpControlMessage::Error {
            session_id: session_id.to_string(),
            error: RdpError::new(kind, error.to_string()),
            fatal: true,
        }));
        input_tx.request_close();
    })
}

#[cfg(test)]
async fn send_desktop_frame(
    session_id: &str,
    frame: RdpFrameEvent,
    output_tx: &OutputSender,
    payload_limit: usize,
) -> io::Result<()> {
    send_desktop_frame_with_lease(session_id, frame, output_tx, payload_limit, None).await
}

async fn send_desktop_frame_with_lease(
    session_id: &str,
    frame: RdpFrameEvent,
    output_tx: &OutputSender,
    payload_limit: usize,
    pixel_lease: Option<OutputPixelLease>,
) -> io::Result<()> {
    let RdpFrameEvent::Bitmap {
        epoch,
        full,
        x,
        y,
        width,
        height,
        stride,
        format,
        pixels,
    } = frame
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected desktop bitmap",
        ));
    };
    // Session length, epoch, flags/format, five geometry fields, and pixel length.
    let prefix_bytes = 2 + session_id.len() + 8 + 1 + 1 + 5 * 4 + 4;
    let pixel_limit = payload_limit.checked_sub(prefix_bytes).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "desktop packet prefix exceeds limit",
        )
    })?;
    if pixels.len() <= pixel_limit {
        let packet = encode_frame_packet_owned(
            session_id,
            RdpFrameEvent::Bitmap {
                epoch,
                full,
                x,
                y,
                width,
                height,
                stride,
                format,
                pixels,
            },
        )?;
        return send_desktop_packet(output_tx, packet, pixel_lease).await;
    }
    let row_bytes = width as usize * 4;
    if row_bytes == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty desktop row",
        ));
    }
    let rows_per_packet = pixel_limit / row_bytes;
    if rows_per_packet == 0 || stride as usize != row_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "desktop row exceeds packet limit",
        ));
    }
    let mut row = 0;
    while row < height as usize {
        let rows = rows_per_packet.min(height as usize - row);
        let source = &pixels[row * row_bytes..(row + rows) * row_bytes];
        let mut chunk = Vec::new();
        chunk.try_reserve_exact(source.len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::OutOfMemory,
                "desktop stripe allocation failed",
            )
        })?;
        chunk.extend_from_slice(source);
        let packet = encode_frame_packet_owned(
            session_id,
            RdpFrameEvent::Bitmap {
                epoch,
                full: false,
                x,
                y: y + row as u32,
                width,
                height: rows as u32,
                stride,
                format,
                pixels: chunk.into(),
            },
        )?;
        send_desktop_packet(output_tx, packet, pixel_lease.clone()).await?;
        row += rows;
    }
    Ok(())
}

fn forward_desktop_complete(
    session_id: &str,
    output_tx: &OutputSender,
    input_tx: &RdpInputSender,
    desktop: &mut DesktopOutputState,
    frame_update_complete: bool,
) -> Result<(), ()> {
    match desktop.complete() {
        Ok(Some((epoch, sequence))) if frame_update_complete => output_tx
            .send(Outbound::control(RdpControlMessage::FrameUpdateComplete {
                session_id: session_id.to_string(),
                epoch,
                sequence,
            }))
            .map_err(|_| ()),
        Ok(_) => Ok(()),
        Err(reason) => {
            let _ = output_tx.send(Outbound::control(RdpControlMessage::Error {
                session_id: session_id.to_string(),
                error: RdpError::new(RdpErrorKind::Protocol, reason),
                fatal: true,
            }));
            input_tx.request_close();
            Err(())
        }
    }
}

async fn forward_output(
    session_id: String,
    mut receiver: OutputEventReceiver,
    output_tx: OutputSender,
    input_tx: RdpInputSender,
    certificate_gate: Arc<CertificateGate>,
    connection_timeout: Duration,
    frame_update_complete: bool,
) {
    let mut desktop = DesktopOutputState::default();
    let mut connected = false;
    let mut activated = false;
    let mut cursor_shape = CursorShape {
        shape_id: 0,
        width: 0,
        height: 0,
        hotspot: RemotePoint { x: 0, y: 0 },
        pixels: Default::default(),
    };
    let mut cursor_position = CursorPosition::default();
    let mut cursor_visible = true;
    let connection_deadline = tokio::time::sleep(connection_timeout);
    tokio::pin!(connection_deadline);
    loop {
        let event = if connected {
            receiver.recv().await
        } else {
            tokio::select! {
                event = receiver.recv() => event,
                () = &mut connection_deadline => {
                    if certificate_gate.waiting.load(Ordering::Acquire) || certificate_gate.redirect_waiting.load(Ordering::Acquire) {
                        connection_deadline
                            .as_mut()
                            .reset(tokio::time::Instant::now() + connection_timeout);
                        continue;
                    }
                    tracing::debug!(target: "nyaterm_rdp_phase", "Connection timeout");
                    let message = if activated {
                        format!(
                            "RDP session activated, but the first desktop frame did not arrive within {} seconds",
                            connection_timeout.as_secs()
                        )
                    } else {
                        format!(
                            "RDP security negotiation did not complete within {} seconds",
                            connection_timeout.as_secs()
                        )
                    };
                    let _ = output_tx.send(Outbound::control(RdpControlMessage::Error {
                        session_id: session_id.clone(),
                        error: RdpError::new(RdpErrorKind::Timeout, message),
                        fatal: true,
                    }));
                    // The negotiation stalled, so nothing is draining the bounded input
                    // queue; cancel outright rather than queueing a shutdown request.
                    input_tx.request_close();
                    return;
                }
            }
        };
        let Some(event) = event else {
            return;
        };
        let terminal = matches!(
            &event,
            RdpOutputEvent::ConnectionFailure(_) | RdpOutputEvent::Terminated(_)
        );
        let result: Result<(), ()> = match event {
            RdpOutputEvent::ServerRedirected { .. } => {
                tracing::debug!(target: "nyaterm_rdp_phase", "Redirect approved");
                connected = false;
                activated = false;
                connection_deadline
                    .as_mut()
                    .reset(tokio::time::Instant::now() + connection_timeout);
                output_tx
                    .send(Outbound::control(RdpControlMessage::State {
                        session_id: session_id.clone(),
                        state: RdpSessionState::Connecting,
                        message: None,
                    }))
                    .map_err(|_| ())
            }
            RdpOutputEvent::Connected | RdpOutputEvent::AutoReconnected => {
                tracing::debug!(target: "nyaterm_rdp_phase", "Waiting for first frame");
                activated = true;
                // A new activation may have exactly the previous dimensions.
                // Its next desktop update still starts a new framebuffer epoch.
                desktop.connection_reset();
                Ok(())
            }
            RdpOutputEvent::DesktopUpdate(update) => {
                forward_desktop_update(
                    &session_id,
                    &output_tx,
                    &input_tx,
                    &mut desktop,
                    &mut connected,
                    &cursor_shape,
                    cursor_position,
                    cursor_visible,
                    desktop_update_payload(update),
                )
                .await
            }
            // Keep the complete-image path so a future IronRDP configuration regression does
            // not silently discard every frame. The normal path uses `DesktopUpdate` above.
            RdpOutputEvent::DesktopUpdateComplete => forward_desktop_complete(
                &session_id,
                &output_tx,
                &input_tx,
                &mut desktop,
                frame_update_complete,
            ),
            RdpOutputEvent::Image {
                buffer,
                width,
                height,
            } => forward_desktop_update(
                &session_id,
                &output_tx,
                &input_tx,
                &mut desktop,
                &mut connected,
                &cursor_shape,
                cursor_position,
                cursor_visible,
                full_image_payload(buffer, width.get(), height.get()),
            )
            .await
            .and_then(|()| {
                forward_desktop_complete(
                    &session_id,
                    &output_tx,
                    &input_tx,
                    &mut desktop,
                    frame_update_complete,
                )
            }),
            // The session could not resize in place and IronRDP is about to reconnect
            // with the new size. Report the capability so the UI stops offering dynamic
            // resize; the reconnect surfaces through the ordinary state events. The
            // reason is not carried over the IPC protocol, which has no field for it.
            RdpOutputEvent::DisplayResizeFallback(_reason) => output_tx
                .send(Outbound::control(RdpControlMessage::Capability {
                    session_id: session_id.clone(),
                    capability: RdpCapability::DynamicResizeUnavailable,
                }))
                .map_err(|_| ()),
            RdpOutputEvent::PointerDefault => (|| {
                if cursor_shape.width != 0 || cursor_shape.height != 0 {
                    cursor_shape.shape_id = cursor_shape.shape_id.wrapping_add(1);
                    cursor_shape.width = 0;
                    cursor_shape.height = 0;
                    cursor_shape.hotspot = RemotePoint { x: 0, y: 0 };
                    cursor_shape.pixels = Default::default();
                    send_cursor(
                        &output_tx,
                        &session_id,
                        &RemoteCursorEvent::Shape(cursor_shape.clone()),
                    )?;
                }
                if !cursor_visible {
                    cursor_visible = true;
                    send_cursor(
                        &output_tx,
                        &session_id,
                        &RemoteCursorEvent::Visibility(CursorVisibility { visible: true }),
                    )?;
                }
                Ok(())
            })(),
            RdpOutputEvent::PointerHidden => (|| {
                if cursor_visible {
                    cursor_visible = false;
                    send_cursor(
                        &output_tx,
                        &session_id,
                        &RemoteCursorEvent::Visibility(CursorVisibility { visible: false }),
                    )?;
                }
                Ok(())
            })(),
            RdpOutputEvent::PointerPosition { x, y } => (|| {
                let position = CursorPosition {
                    x: u32::from(x),
                    y: u32::from(y),
                };
                if cursor_position != position {
                    cursor_position = position;
                    send_cursor(
                        &output_tx,
                        &session_id,
                        &RemoteCursorEvent::Position(position),
                    )?;
                }
                Ok(())
            })(),
            RdpOutputEvent::PointerBitmap(pointer) => (|| {
                let pixels = rgba_to_bgra(pointer.bitmap_data.clone());
                let width = u32::from(pointer.width);
                let height = u32::from(pointer.height);
                let hotspot = RemotePoint {
                    x: u32::from(pointer.hotspot_x),
                    y: u32::from(pointer.hotspot_y),
                };
                if cursor_shape.width != width
                    || cursor_shape.height != height
                    || cursor_shape.hotspot != hotspot
                    || cursor_shape.pixels != pixels
                {
                    cursor_shape.shape_id = cursor_shape.shape_id.wrapping_add(1);
                    cursor_shape.width = width;
                    cursor_shape.height = height;
                    cursor_shape.hotspot = hotspot;
                    cursor_shape.pixels = pixels.into();
                    send_cursor(
                        &output_tx,
                        &session_id,
                        &RemoteCursorEvent::Shape(cursor_shape.clone()),
                    )?;
                }
                if !cursor_visible {
                    cursor_visible = true;
                    send_cursor(
                        &output_tx,
                        &session_id,
                        &RemoteCursorEvent::Visibility(CursorVisibility { visible: true }),
                    )?;
                }
                Ok(())
            })(),
            RdpOutputEvent::ConnectionFailure(error) => output_tx
                .send(Outbound::control(RdpControlMessage::Error {
                    session_id: session_id.clone(),
                    // A refusal during the connection sequence is the server's decision, so
                    // it is reported as a negotiation failure and left to manual retry.
                    error: classify_failure(&error, RdpErrorKind::Negotiation),
                    fatal: true,
                }))
                .map_err(|_| ()),
            RdpOutputEvent::Terminated(Ok(reason)) if connected => output_tx
                .send(Outbound::control(RdpControlMessage::Error {
                    session_id: session_id.clone(),
                    // The reason alone: the application prefixes every RDP error with its
                    // category, which already says the session was terminated.
                    error: RdpError::new(RdpErrorKind::Session, reason.description()),
                    fatal: true,
                }))
                .map_err(|_| ()),
            RdpOutputEvent::Terminated(Ok(reason)) => output_tx
                .send(Outbound::control(RdpControlMessage::State {
                    session_id: session_id.clone(),
                    state: RdpSessionState::Disconnected,
                    message: Some(reason.description()),
                }))
                .map_err(|_| ()),
            RdpOutputEvent::Terminated(Err(error)) => output_tx
                .send(Outbound::control(RdpControlMessage::Error {
                    session_id: session_id.clone(),
                    error: classify_failure(&error, RdpErrorKind::Session),
                    fatal: true,
                }))
                .map_err(|_| ()),
            // Auto-reconnect is not enabled for this client (no maximum attempts is
            // configured), so this should not arrive. The decision channel still has to
            // be answered, or the session waits on it.
            RdpOutputEvent::AutoReconnecting { response, .. } => {
                let _ = response.send(AutoReconnectDecision::Stop);
                Ok(())
            }
            // Everything else IronRDP reports is either informational or for a feature
            // NyaTerm does not drive: connection/logon milestones (the helper derives
            // its own state from desktop updates and Terminated), monitor layout, RAIL and
            // RemoteApp, and the server-side redraw requests, whose effect arrives as
            // ordinary region updates.
            _ => Ok(()),
        };
        if result.is_err() {
            break;
        }
        if terminal {
            break;
        }
    }
}

/// Queues ordinary input on IronRDP's bounded input queue.
///
/// A full queue means the session is not draining input fast enough, which is not a
/// disconnect, so the complete event is dropped rather than failing the session. A
/// closed queue is fatal. The return value is true only when the event was queued.
fn send_iron_input(sender: &RdpInputSender, event: IronInput) -> anyhow::Result<bool> {
    match sender.try_send(event) {
        Ok(()) => Ok(true),
        Err(tokio_mpsc::error::TrySendError::Full(_)) => Ok(false),
        Err(tokio_mpsc::error::TrySendError::Closed(_)) => {
            Err(anyhow::anyhow!("IronRDP input channel closed"))
        }
    }
}

fn forward_full_frame_request(sender: &RdpInputSender) -> anyhow::Result<bool> {
    send_iron_input(sender, IronInput::RequestFullFrame)
}

/// Reliably queues control input without blocking the helper's async runtime thread.
///
/// IronRDP exposes only non-blocking bounded-queue operations, so yield between
/// capacity probes. A closed queue means the session can no longer receive the
/// control input and is therefore fatal.
async fn send_reliable_iron_input(
    sender: &RdpInputSender,
    mut event: IronInput,
) -> anyhow::Result<()> {
    loop {
        match sender.try_send(event) {
            Ok(()) => return Ok(()),
            Err(tokio_mpsc::error::TrySendError::Full(returned)) => {
                event = returned;
                tokio::task::yield_now().await;
            }
            Err(tokio_mpsc::error::TrySendError::Closed(_)) => {
                return Err(anyhow::anyhow!("IronRDP input channel closed"));
            }
        }
    }
}

fn validate_input_events(events: &[RdpInputEvent]) -> anyhow::Result<()> {
    for event in events {
        if let RdpInputEvent::Unicode { text } = event {
            validate_committed_text(text)
                .map_err(|error| anyhow::anyhow!("invalid RDP committed text: {error}"))?;
        }
    }
    Ok(())
}

async fn convert_and_send_input(
    sender: &RdpInputSender,
    event: RdpInputEvent,
    state: &mut InputDatabase,
) -> anyhow::Result<()> {
    let reliable = !matches!(
        event,
        RdpInputEvent::Pointer(RemotePointerEvent::Move { .. })
    );
    let Some(batch) = convert_input(event, state) else {
        return Ok(());
    };
    let input = IronInput::FastPath(batch);
    if reliable {
        send_reliable_iron_input(sender, input).await?;
    } else {
        let _ = send_iron_input(sender, input)?;
    }
    Ok(())
}

fn secure_attention_input(state: &InputDatabase) -> SmallVec<[FastPathInputEvent; 2]> {
    const CTRL: u8 = 0x1d;
    const ALT: u8 = 0x38;
    const DELETE: u8 = 0x53;

    let ctrl_held = state.is_key_pressed(Scancode::from_u8(false, CTRL))
        || state.is_key_pressed(Scancode::from_u8(true, CTRL));
    let alt_held = state.is_key_pressed(Scancode::from_u8(false, ALT))
        || state.is_key_pressed(Scancode::from_u8(true, ALT));
    let mut events = SmallVec::new();
    if !ctrl_held {
        events.push(FastPathInputEvent::KeyboardEvent(
            KeyboardFlags::empty(),
            CTRL,
        ));
    }
    if !alt_held {
        events.push(FastPathInputEvent::KeyboardEvent(
            KeyboardFlags::empty(),
            ALT,
        ));
    }
    events.push(FastPathInputEvent::KeyboardEvent(
        KeyboardFlags::EXTENDED,
        DELETE,
    ));
    events.push(FastPathInputEvent::KeyboardEvent(
        KeyboardFlags::EXTENDED | KeyboardFlags::RELEASE,
        DELETE,
    ));
    if !alt_held {
        events.push(FastPathInputEvent::KeyboardEvent(
            KeyboardFlags::RELEASE,
            ALT,
        ));
    }
    if !ctrl_held {
        events.push(FastPathInputEvent::KeyboardEvent(
            KeyboardFlags::RELEASE,
            CTRL,
        ));
    }
    events
}

fn send_cursor(
    output_tx: &OutputSender,
    session_id: &str,
    cursor: &RemoteCursorEvent,
) -> Result<(), ()> {
    match encode_cursor_packet(session_id, cursor) {
        Ok(packet) => output_tx.send(Outbound::Packet(packet)).map_err(|_| ()),
        Err(_) => Ok(()),
    }
}

fn rgba_to_bgra(mut pixels: Vec<u8>) -> Vec<u8> {
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    pixels
}

fn rgb_u32_to_bgra(pixels: Vec<u32>) -> Vec<u8> {
    // Collect fixed-size pixels so the conversion can be vectorized. Flattening
    // the byte arrays preserves their allocation and little-endian BGRA order.
    pixels
        .into_iter()
        .map(|pixel| ((pixel & 0x00ff_ffff) | 0xff00_0000).to_le_bytes())
        .collect::<Vec<_>>()
        .into_flattened()
}

fn convert_input(
    event: RdpInputEvent,
    state: &mut InputDatabase,
) -> Option<SmallVec<[FastPathInputEvent; 2]>> {
    let operations = match event {
        RdpInputEvent::KeyDown {
            scan_code,
            extended,
            ..
        } => {
            let code = u8::try_from(scan_code).ok()?;
            vec![Operation::KeyPressed(Scancode::from_u8(extended, code))]
        }
        RdpInputEvent::KeyUp {
            scan_code,
            extended,
            ..
        } => {
            let code = u8::try_from(scan_code).ok()?;
            vec![Operation::KeyReleased(Scancode::from_u8(extended, code))]
        }
        RdpInputEvent::Unicode { text } => {
            let mut operations = Vec::with_capacity(text.chars().count() * 2);
            for character in text.chars() {
                operations.push(Operation::UnicodeKeyPressed(character));
                operations.push(Operation::UnicodeKeyReleased(character));
            }
            operations
        }
        RdpInputEvent::Pointer(pointer) => {
            let (position, operation) = match pointer {
                RemotePointerEvent::Move { position } => (position, None),
                RemotePointerEvent::Button {
                    position,
                    button,
                    pressed,
                } => {
                    let button = match button {
                        RemotePointerButton::Left => MouseButton::Left,
                        RemotePointerButton::Middle => MouseButton::Middle,
                        RemotePointerButton::Right => MouseButton::Right,
                        RemotePointerButton::X1 => MouseButton::X1,
                        RemotePointerButton::X2 => MouseButton::X2,
                    };
                    let operation = if pressed {
                        Operation::MouseButtonPressed(button)
                    } else {
                        Operation::MouseButtonReleased(button)
                    };
                    (position, Some(operation))
                }
                RemotePointerEvent::Wheel {
                    position,
                    axis,
                    rotation_units,
                } => (
                    position,
                    Some(Operation::WheelRotations(WheelRotations {
                        is_vertical: matches!(axis, RemoteWheelAxis::Vertical),
                        rotation_units,
                    })),
                ),
            };
            let mut operations = vec![Operation::MouseMove(MousePosition {
                x: u16::try_from(position.x).unwrap_or(u16::MAX),
                y: u16::try_from(position.y).unwrap_or(u16::MAX),
            })];
            operations.extend(operation);
            operations
        }
        RdpInputEvent::ReleaseAllInputs => return Some(state.release_all()),
    };
    let result = state.apply(operations);
    (!result.is_empty()).then_some(result)
}

fn classify_error(message: String, fallback: RdpErrorKind) -> RdpError {
    let lower = message.to_ascii_lowercase();
    let kind = if lower.contains("certificate rejected") {
        RdpErrorKind::CertificateRejected
    } else if lower.contains("hybrid_required_by_server")
        || lower.contains("requires enhanced rdp security")
        || lower.contains("enhanced rdp security with credssp")
    {
        // "Enhanced RDP Security with CredSSP" is a server-side negotiation
        // rejection: no credentials were checked yet. Match it before the
        // generic CredSSP keyword so it is not reported as a bad password.
        RdpErrorKind::Negotiation
    } else if lower.contains("authentication")
        || lower.contains("credssp")
        || lower.contains("logon")
        || lower.contains("0xc000006d")
    {
        RdpErrorKind::Authentication
    } else if lower.contains("timed out") || lower.contains("timeout") {
        RdpErrorKind::Timeout
    } else if lower.contains("refused") {
        RdpErrorKind::ConnectionRefused
    } else if lower.contains("negotiat") || lower.contains("nla") || lower.contains("x224") {
        RdpErrorKind::Negotiation
    } else if lower.contains("tls") || lower.contains("rustls") || lower.contains("handshake") {
        RdpErrorKind::Tls
    } else if lower.contains("clipboard") || lower.contains("cliprdr") {
        RdpErrorKind::Clipboard
    } else if lower.contains("transport")
        || lower.contains("connection reset")
        || lower.contains("broken pipe")
        || lower.contains("unexpected eof")
    {
        RdpErrorKind::Transport
    } else {
        fallback
    };
    RdpError::new(kind, message)
}

/// Classifies an error that ended the session or prevented it from starting.
///
/// The reconnect policy turns on this one decision, so it must not rest on message text
/// alone: IronRDP renders a transport failure as `[read frame] custom error`, and the
/// Windows socket code for an aborted connection ("An existing connection was forcibly
/// closed by the remote host") matches none of [`classify_error`]'s keywords. Only a chain
/// that reaches an I/O failure says the connection was actually lost, so only that is
/// allowed to produce a reconnectable kind; `non_transport` is what the caller reports for
/// everything else, which the application deliberately does not retry.
fn classify_failure(
    error: &(dyn std::error::Error + 'static),
    non_transport: RdpErrorKind,
) -> RdpError {
    let message = error_chain(error);
    if is_transport_failure(error) {
        refine_transport_kind(classify_error(message, RdpErrorKind::Transport))
    } else {
        classify_error(message, non_transport)
    }
}

/// Keeps a confirmed transport failure inside the connection-level kinds.
///
/// [`classify_error`] matches `logon`, `x224` and `cliprdr` before it reaches its
/// transport keywords, and the application never reconnects for the kinds those produce.
/// Once the chain has been shown to reach an I/O failure, a sharper label is welcome but
/// a kind that closes the session for good is not: it would turn a lost connection into a
/// desktop that silently stays down.
fn refine_transport_kind(error: RdpError) -> RdpError {
    match error.kind {
        RdpErrorKind::Timeout | RdpErrorKind::ConnectionRefused | RdpErrorKind::Tls => error,
        _ => RdpError::new(RdpErrorKind::Transport, error.message),
    }
}

/// True when the error chain reaches an I/O failure, which is the transport dying rather
/// than the server or the protocol.
///
/// A decode failure also surfaces through the frame reader as an `io::Error`, and
/// reconnecting would fail on the same bytes, so it is excluded. This mirrors IronRDP's
/// own `is_transport_read_error`, which is private.
fn is_transport_failure(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(error) = current {
        if let Some(io_error) = error.downcast_ref::<io::Error>() {
            return !io_error
                .get_ref()
                .is_some_and(|cause| cause.is::<ironrdp_core::DecodeError>());
        }
        current = error.source();
    }
    false
}

/// Renders an error with its whole cause chain.
///
/// IronRDP's `Display` stops at the outermost context, so the cause -- the text that
/// actually says what went wrong -- is otherwise lost before it reaches the application.
fn error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut chain = error.to_string();
    let mut current = error.source();
    while let Some(cause) = current {
        chain.push_str(", caused by: ");
        chain.push_str(&cause.to_string());
        current = cause.source();
    }
    chain
}

fn send_control(output_tx: &OutputSender, message: RdpControlMessage) -> anyhow::Result<()> {
    output_tx
        .send(Outbound::control(message))
        .map_err(|_| anyhow::anyhow!("RDP stdout writer stopped"))
}

fn send_error(
    output_tx: &OutputSender,
    session_id: &str,
    kind: RdpErrorKind,
    message: &str,
    fatal: bool,
) -> anyhow::Result<()> {
    send_control(
        output_tx,
        RdpControlMessage::Error {
            session_id: session_id.to_string(),
            error: RdpError::new(kind, message),
            fatal,
        },
    )
}

fn report_ironrdp_panic(
    output_tx: &OutputSender,
    session_id: &str,
    payload: Box<dyn std::any::Any + Send>,
) {
    let detail = if let Some(message) = payload.downcast_ref::<&str>() {
        *message
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.as_str()
    } else {
        "non-string panic payload"
    };
    let detail = detail.replace(['\r', '\n'], " ");
    let detail = detail.chars().take(512).collect::<String>();
    let _ = output_tx.send(Outbound::control(RdpControlMessage::Error {
        session_id: session_id.to_string(),
        error: RdpError::new(
            RdpErrorKind::HelperCrashed,
            format!("IronRDP runtime panicked: {detail}"),
        ),
        fatal: true,
    }));
}

#[cfg(test)]
mod tests {
    use crate::output;
    use nyaterm_remote_desktop::RdpCertificateResponse;
    use std::io;
    use std::num::NonZeroU16;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, mpsc};
    use std::time::{Duration, Instant};

    use super::{
        CertificateGate, DesktopOutputState, DesktopPayload, Outbound, build_config,
        classify_error, classify_failure, convert_and_send_input, convert_input,
        desktop_update_payload, device_redirection_requested, drive_name_for_path,
        drive_redirection, error_chain, forward_desktop_complete, forward_full_frame_request,
        forward_output, install_crypto_provider, is_transport_failure, output_channel,
        performance_flags_bits, rdpdr_selection, report_ironrdp_panic, rgb_u32_to_bgra,
        secure_attention_input, send_desktop_frame, send_iron_input, send_reliable_iron_input,
        validate_active_session_id, validate_input_events, write_outbound,
    };
    use crate::client_name::resolve_client_name;
    use ironrdp_cfg::PropertySetExt;
    use ironrdp_client::rdp::{
        DesktopUpdate, RdpInputEvent as IronInput, RdpInputSender, RdpOutputEvent,
    };
    use ironrdp_input::{Database as InputDatabase, Operation, Scancode};
    use ironrdp_pdu::geometry::InclusiveRectangle;
    use ironrdp_pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags};
    use ironrdp_pdu::input::mouse::PointerFlags;
    use ironrdp_pdu::input::mouse_x::PointerXFlags;
    use nyaterm_remote_desktop::{
        Framebuffer, PixelFormat, RDP_FRAMEBUFFER_LIMITS, RdpAudioMode, RdpCertificatePolicy,
        RdpClipboardConfig, RdpControlMessage, RdpDisplayConfig, RdpErrorKind, RdpFrameEvent,
        RdpInputEvent, RdpReconnectConfig, RdpRedirectionConfig, RdpSessionConfig, RemotePoint,
        RemotePointerButton, RemotePointerEvent, RemoteWheelAxis, decode_frame_packet_owned,
    };

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prepared_redirect_certificate_is_attributed_to_target_not_broker() {
        // oracle: CONTRACT.rdp-redirection.md, target identity and independent trust.
        let gate = Arc::new(CertificateGate::default());
        gate.redirection_enabled.store(true, Ordering::Release);
        let (output, receiver) = output::channel(4);
        let (config, _, _) =
            build_config("session", &helper_config(), output, gate.clone()).unwrap();
        let worker = tokio::spawn(async move {
            ironrdp_client::__test_prepare_server_redirection(
                &config,
                &ironrdp_pdu::rdp::server_redirection::ServerRedirectionPdu {
                    target_fqdn: Some("target.example".into()),
                    target_net_address: Some("192.0.2.2".into()),
                    ..Default::default()
                },
                1,
            )
            .await
        });
        let Outbound::Control(message) = receiver.recv_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!("expected redirect request")
        };
        let RdpControlMessage::RedirectRequest(request) = *message else {
            panic!("expected redirect request")
        };
        assert_eq!(request.host, "target.example");
        assert!(gate.respond_redirect(
            &request,
            nyaterm_remote_desktop::RdpRedirectResponse::Ready { relay: None }
        ));
        let (prepared, _) = worker.await.unwrap().unwrap();
        let callback = prepared.certificate_validation_callback().unwrap().clone();
        assert!(!callback(b"certificate", "other.example:3389", "untrusted"));
        let certificate = std::thread::spawn(move || {
            callback(b"certificate", "target.example:3389", "untrusted")
        });
        let Outbound::Control(message) = receiver.recv_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!("expected certificate request")
        };
        let RdpControlMessage::CertificateRequest(request) = *message else {
            panic!("expected certificate request")
        };
        assert_eq!(request.host, "target.example");
        assert_eq!(request.port, 3389);
        assert!(gate.respond_certificate(&request.request_id, RdpCertificateResponse::TrustOnce));
        assert!(certificate.join().unwrap());
    }

    #[tokio::test]
    async fn cancelled_gate_does_not_register_a_new_redirect() {
        // oracle: CONTRACT.rdp-redirection.md, closing invalidates pending work.
        let gate = Arc::new(CertificateGate::default());
        gate.redirection_enabled.store(true, Ordering::Release);
        let (output, receiver) = output::channel(1);
        let (config, _, _) =
            build_config("session", &helper_config(), output, gate.clone()).unwrap();
        gate.cancel();
        let outcome = ironrdp_client::__test_prepare_server_redirection(
            &config,
            &ironrdp_pdu::rdp::server_redirection::ServerRedirectionPdu {
                target_fqdn: Some("target.example".into()),
                ..Default::default()
            },
            1,
        )
        .await;
        assert!(outcome.is_err());
        assert!(receiver.try_recv().is_err());
        assert!(gate.redirect.lock().unwrap().is_none());
    }

    #[test]
    fn cancelling_certificate_delivery_releases_a_full_output_queue() {
        // oracle: CONTRACT.rdp-redirection.md, cancellation bounds the entire certificate request.
        let gate = Arc::new(CertificateGate::default());
        let (output, _receiver) = output::channel(1);
        output
            .send(Outbound::control(RdpControlMessage::Pong { sequence: 1 }))
            .unwrap();
        let (config, _, _) =
            build_config("session", &helper_config(), output, gate.clone()).unwrap();
        let callback = config.certificate_validation_callback().unwrap().clone();
        let endpoint = config.destination().to_string();
        let (finished, completion) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            finished
                .send(callback(b"certificate", &endpoint, "untrusted"))
                .unwrap();
        });
        let started_deadline = Instant::now() + Duration::from_secs(2);
        while !gate.waiting.load(Ordering::Acquire) {
            assert!(
                Instant::now() < started_deadline,
                "certificate request never started"
            );
            std::thread::yield_now();
        }
        gate.cancel();
        assert!(!completion.recv_timeout(Duration::from_secs(2)).unwrap());
        worker.join().unwrap();
        assert!(gate.response.lock().unwrap().pending.is_none());
    }

    #[test]
    fn stale_certificate_reply_cannot_replace_an_accepted_reply() {
        let gate = CertificateGate::default();
        gate.response.lock().unwrap().pending = Some("current".into());
        assert!(!gate.respond_certificate("old", RdpCertificateResponse::Reject));
        assert!(gate.respond_certificate("current", RdpCertificateResponse::TrustOnce));
        assert!(!gate.respond_certificate("current", RdpCertificateResponse::Reject));
        assert_eq!(
            gate.response.lock().unwrap().response,
            Some(RdpCertificateResponse::TrustOnce)
        );
    }

    #[test]
    fn cancelling_certificate_prompt_wakes_waiter_and_rejects_late_reply() {
        let gate = Arc::new(CertificateGate::default());
        let (output, receiver) = output::channel(1);
        let (config, _, _) =
            build_config("session", &helper_config(), output, gate.clone()).unwrap();
        let callback = config.certificate_validation_callback().unwrap().clone();
        let endpoint = config.destination().to_string();
        let worker = std::thread::spawn(move || callback(b"certificate", &endpoint, "untrusted"));
        let Outbound::Control(message) = receiver.recv_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!("expected certificate request")
        };
        let RdpControlMessage::CertificateRequest(request) = *message else {
            panic!("expected certificate request")
        };
        gate.cancel();
        assert!(!worker.join().unwrap());
        assert!(!gate.respond_certificate(&request.request_id, RdpCertificateResponse::TrustOnce));
    }

    #[tokio::test]
    async fn redirect_response_requires_exact_request_and_cancellation_releases_waiter() {
        let gate = Arc::new(CertificateGate::default());
        let request = nyaterm_remote_desktop::RdpRedirectRequest {
            session_id: "session".into(),
            request_id: "request".into(),
            generation: 1,
            hop: 1,
            host: "target".into(),
            port: 3389,
            connect_hosts: Vec::new(),
        };
        let (sender, receiver) = tokio::sync::oneshot::channel();
        *gate.redirect.lock().unwrap() = Some((request.clone(), sender));
        let mut stale = request.clone();
        stale.hop = 2;
        assert!(!gate.respond_redirect(
            &stale,
            nyaterm_remote_desktop::RdpRedirectResponse::Ready { relay: None }
        ));
        assert!(gate.redirect.lock().unwrap().is_some());
        gate.cancel();
        assert!(receiver.await.is_err());
        assert!(!gate.respond_redirect(
            &request,
            nyaterm_remote_desktop::RdpRedirectResponse::Ready { relay: None }
        ));
    }

    #[test]
    fn rgb_pixels_convert_to_bgra_bytes_with_an_opaque_alpha() {
        assert_eq!(
            rgb_u32_to_bgra(vec![0x0012_3456, 0x00ab_cdef]),
            vec![0x56, 0x34, 0x12, 0xff, 0xef, 0xcd, 0xab, 0xff]
        );
    }

    #[test]
    fn active_session_id_rejects_foreign_messages() {
        validate_active_session_id(None, "before-connect")
            .expect("pre-connect handling keeps its existing semantics");
        validate_active_session_id(Some("session-a"), "session-a").expect("matching session id");
        let error = validate_active_session_id(Some("session-a"), "session-b")
            .expect_err("foreign session id must fail closed");
        assert!(error.to_string().contains("session id mismatch"));
    }

    pub(super) fn helper_config() -> RdpSessionConfig {
        RdpSessionConfig {
            relay: None,
            backend: Default::default(),
            windows_authentication: None,
            name: "test".to_string(),
            host: "server.example".to_string(),
            port: 3389,
            username: "user".to_string(),
            domain: String::new(),
            password: None,
            use_nla: false,
            administrative_session: false,
            certificate_policy: RdpCertificatePolicy::Prompt,
            display: RdpDisplayConfig::default(),
            clipboard: RdpClipboardConfig::default(),
            reconnect: RdpReconnectConfig::default(),
            redirection: Default::default(),
        }
    }

    #[test]
    fn default_redirection_enables_only_the_clipboard() {
        let (output_tx, _output_rx) = output::channel(1);
        let (config, clipboard, rdpdr) = build_config(
            "session",
            &helper_config(),
            output_tx,
            Arc::new(CertificateGate::default()),
        )
        .unwrap();
        assert!(clipboard.is_some());
        assert!(matches!(
            config.channels().clipboard,
            ironrdp_client::config::ClipboardType::Enable
        ));
        assert!(rdpdr.is_none());
        assert!(!config.channels().sound);
        assert!(!config.channels().audio_capture);
        assert_eq!(
            config.properties().audio_mode().unwrap(),
            Some(ironrdp_cfg::AudioMode::Disabled)
        );
    }

    #[test]
    fn redirection_switches_reach_the_ironrdp_config() {
        let mut source = helper_config();
        source.redirection = RdpRedirectionConfig {
            drives: true,
            drive_letters: "DC".to_string(),
            custom_drive_path: String::new(),
            printers: true,
            ports: true,
            smartcards: true,
            microphone: true,
            webauthn: false,
            clipboard: false,
            audio: RdpAudioMode::Local,
        };
        let (output_tx, _output_rx) = output::channel(1);
        let (config, clipboard, rdpdr) = build_config(
            "session",
            &source,
            output_tx,
            Arc::new(CertificateGate::default()),
        )
        .unwrap();
        assert!(clipboard.is_none());
        assert!(matches!(
            config.channels().clipboard,
            ironrdp_client::config::ClipboardType::Disable
        ));
        assert!(config.channels().sound);
        assert!(config.channels().audio_capture);
        assert_eq!(
            config.properties().audio_mode().unwrap(),
            Some(ironrdp_cfg::AudioMode::RedirectToClient)
        );
        assert!(rdpdr.is_some());
        // The picker result is advertised with mstsc's drivestoredirect syntax.
        assert_eq!(config.channels().rdpdr.drives.to_string(), "C:\\;D:\\");
        let selection = rdpdr_selection(&source.redirection).expect("device switches");
        assert!(selection.drives);
        // Unix only exposes the home-directory share; Windows mirrors every switch.
        assert_eq!(selection.printers, cfg!(windows));
        assert_eq!(selection.ports, cfg!(windows));
        assert_eq!(selection.smartcards, cfg!(windows));
        assert!(config.channels().rdpdr.enabled);
    }

    #[test]
    fn remote_audio_leaves_playback_on_the_server() {
        let mut source = helper_config();
        source.redirection.audio = RdpAudioMode::Remote;
        let (output_tx, _output_rx) = output::channel(1);
        let (config, _, _) = build_config(
            "session",
            &source,
            output_tx,
            Arc::new(CertificateGate::default()),
        )
        .unwrap();
        assert!(!config.channels().sound);
        assert_eq!(
            config.properties().audio_mode().unwrap(),
            Some(ironrdp_cfg::AudioMode::PlayOnServer)
        );
    }

    #[test]
    fn rdpdr_selection_follows_the_device_switches() {
        let none = RdpRedirectionConfig::default();
        assert!(!device_redirection_requested(&none));
        assert!(rdpdr_selection(&none).is_none());

        let smartcard_only = RdpRedirectionConfig {
            smartcards: true,
            ..RdpRedirectionConfig::default()
        };
        assert!(device_redirection_requested(&smartcard_only));
        let selected = rdpdr_selection(&smartcard_only);
        assert_eq!(selected.is_some(), cfg!(windows));
    }

    #[test]
    fn drive_redirection_preserves_wildcard_and_explicit_selection() {
        assert_eq!(drive_redirection("*").to_string(), "*");
        assert_eq!(drive_redirection("").to_string(), "");
        assert_eq!(drive_redirection("CD").to_string(), "C:\\;D:\\");
        assert_eq!(drive_redirection("d").to_string(), "D:\\");
    }

    #[test]
    fn custom_drive_name_uses_the_configured_directory() {
        #[cfg(windows)]
        assert_eq!(
            drive_name_for_path(r"C:\Users\name\Documents", "Custom"),
            "Documents"
        );
        assert_eq!(drive_name_for_path("/home/name/data", "HOME"), "data");
        assert_eq!(drive_name_for_path("", "HOME"), "HOME");
        assert_eq!(drive_name_for_path("/", "HOME"), "HOME");
    }

    #[test]
    fn custom_directory_does_not_change_the_letter_capability() {
        // Only drive letters are expressible in `drivestoredirect`; the custom
        // directory is announced as an independent named RDPDR share.
        let mut redirection = RdpRedirectionConfig {
            drives: true,
            drive_letters: "C".into(),
            custom_drive_path: r"C:\Users\name\Documents".into(),
            ..RdpRedirectionConfig::default()
        };
        assert_eq!(
            drive_redirection(&redirection.drive_letters).to_string(),
            "C:\\"
        );
        redirection.custom_drive_path.clear();
        assert_eq!(
            drive_redirection(&redirection.drive_letters).to_string(),
            "C:\\"
        );
    }

    #[test]
    fn helper_reports_the_resolved_system_client_name() {
        let (output_tx, _output_rx) = output::channel(1);
        let (config, _, _) = build_config(
            "session",
            &helper_config(),
            output_tx,
            Arc::new(CertificateGate::default()),
        )
        .unwrap();
        assert!(config.connector().client_name == resolve_client_name());
    }

    #[test]
    fn helper_keeps_graphics_pipeline_opted_out_by_default() {
        let (output_tx, _output_rx) = output::channel(1);
        let (config, _, _) = build_config(
            "session",
            &helper_config(),
            output_tx,
            Arc::new(CertificateGate::default()),
        )
        .unwrap();
        assert!(!config.connector().support_dyn_vc_gfx_protocol);
    }

    #[test]
    fn helper_preserves_authentication_and_certificate_policy_after_upgrade() {
        for (use_nla, password) in [false, true].into_iter().flat_map(|use_nla| {
            [None, Some(""), Some("test-password")].map(|password| (use_nla, password))
        }) {
            let mut source = helper_config();
            source.use_nla = use_nla;
            source.password = password.map(Into::into);
            let (output_tx, _output_rx) = output::channel(1);
            let (config, _, _) = build_config(
                "session",
                &source,
                output_tx,
                Arc::new(CertificateGate::default()),
            )
            .unwrap();
            assert_eq!(config.connector().enable_credssp, use_nla);
            assert_eq!(config.connector().enable_tls, !use_nla);
            // A password is only usable by the server when the Info Packet says
            // so; an empty or absent one leaves the logon screen in charge.
            assert_eq!(
                config.connector().autologon,
                matches!(password, Some(password) if !password.is_empty()),
                "autologon must follow the presence of a usable password \
                 (use_nla={use_nla}, password={password:?})"
            );
            assert_eq!(
                config.certificate_validation(),
                ironrdp_tls::CertificateValidation::Strict
            );
            assert_eq!(
                config.tls_compatibility(),
                ironrdp_client::config::TlsCompatibility::Auto
            );
            assert!(config.certificate_validation_callback().is_some());
            assert!(matches!(
                config.channels().clipboard,
                ironrdp_client::config::ClipboardType::Enable
            ));
        }
    }

    #[test]
    fn certificate_exception_is_scoped_to_the_configured_endpoint() {
        let (output_tx, output_rx) = output::channel(1);
        let gate = Arc::new(CertificateGate::default());
        let (config, _, _) =
            build_config("session", &helper_config(), output_tx, gate.clone()).unwrap();
        let callback = config.certificate_validation_callback().unwrap().clone();
        let (result_tx, result_rx) = mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            let accepted = callback(b"test-certificate", "other.example:3389", "untrusted");
            result_tx.send(accepted).unwrap();
            accepted
        });
        // If a regression prompts for the foreign server, release the callback before
        // failing so that the test never leaves a certificate-waiting thread behind.
        let completed = result_rx.recv_timeout(Duration::from_secs(5));
        let unexpected = output_rx.try_recv();
        if let Ok(Outbound::Control(message)) = &unexpected
            && let RdpControlMessage::CertificateRequest(request) = message.as_ref()
        {
            assert!(gate.respond_certificate(
                &request.request_id,
                nyaterm_remote_desktop::RdpCertificateResponse::Reject
            ));
            gate.changed.notify_all();
        }
        assert!(!worker.join().unwrap());
        assert!(!completed.unwrap());
        assert!(
            unexpected.is_err(),
            "a foreign endpoint must not create a prompt for the saved host"
        );

        let callback = config.certificate_validation_callback().unwrap().clone();
        let worker = std::thread::spawn(move || {
            callback(b"test-certificate", "server.example:3389", "untrusted")
        });
        let Outbound::Control(message) = output_rx.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!("expected a control message");
        };
        let RdpControlMessage::CertificateRequest(request) = *message else {
            panic!("expected a certificate prompt for the configured host");
        };
        assert_eq!(request.host, "server.example");
        assert_eq!(request.port, 3389);
        assert!(gate.respond_certificate(
            &request.request_id,
            nyaterm_remote_desktop::RdpCertificateResponse::Reject
        ));
        gate.changed.notify_all();
        assert!(!worker.join().unwrap());
    }

    #[test]
    fn rustls_crypto_provider_installation_is_idempotent() {
        install_crypto_provider().expect("first install");
        install_crypto_provider().expect("second install");
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
    }

    #[test]
    fn helper_error_classification_preserves_retry_boundaries() {
        assert_eq!(
            classify_error("TLS handshake failed".to_string(), RdpErrorKind::Transport).kind,
            RdpErrorKind::Tls
        );
        assert_eq!(
            classify_error("connection reset".to_string(), RdpErrorKind::Session).kind,
            RdpErrorKind::Transport
        );
        assert_eq!(
            classify_error("CredSSP logon failed".to_string(), RdpErrorKind::Transport).kind,
            RdpErrorKind::Authentication
        );
        // The real issue #1407 message contains "CredSSP" even though the server
        // rejected the negotiation before any credential was checked.
        assert_eq!(
            classify_error(
                "[negotiation failure] server requires Enhanced RDP Security with CredSSP"
                    .to_string(),
                RdpErrorKind::Transport,
            )
            .kind,
            RdpErrorKind::Negotiation
        );
        assert_eq!(
            classify_error(
                "NLA negotiation handshake failed".to_string(),
                RdpErrorKind::Transport,
            )
            .kind,
            RdpErrorKind::Negotiation
        );
        assert_eq!(
            classify_error("channel closed".to_string(), RdpErrorKind::Session).kind,
            RdpErrorKind::Session
        );
    }

    #[test]
    fn logon_failures_keep_their_category_inside_negotiation_context() {
        for message in [
            "NLA negotiation: STATUS_LOGON_FAILURE",
            "[x224] CredSSP authentication failed",
            "NLA failed: 0xc000006d",
        ] {
            assert_eq!(
                classify_error(message.into(), RdpErrorKind::Protocol).kind,
                RdpErrorKind::Authentication,
                "{message}",
            );
        }
        for message in [
            "HYBRID_REQUIRED_BY_SERVER",
            "server requires Enhanced RDP Security with CredSSP",
        ] {
            assert_eq!(
                classify_error(message.into(), RdpErrorKind::Protocol).kind,
                RdpErrorKind::Negotiation,
                "{message}",
            );
        }
    }

    /// Stands in for IronRDP's session error: the cause is only reachable through the
    /// source chain, and `Display` renders the context alone.
    #[derive(Debug)]
    struct Contextual {
        context: &'static str,
        cause: Box<dyn std::error::Error + Send + Sync + 'static>,
    }

    impl std::fmt::Display for Contextual {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "[{}] custom error", self.context)
        }
    }

    impl std::error::Error for Contextual {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&*self.cause)
        }
    }

    /// A cause whose text is the whole message and which is not an I/O failure, so a test
    /// can put a keyword into the chain without tripping `is_transport_failure`.
    #[derive(Debug)]
    struct Text(&'static str);

    impl std::fmt::Display for Text {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }

    impl std::error::Error for Text {}

    /// The whole reconnect policy rests on this split, and the context string cannot make
    /// it: the Windows text for an aborted connection matches no keyword at all.
    #[test]
    fn termination_classification_reads_the_cause_that_display_hides() {
        let aborted = Contextual {
            context: "read frame",
            cause: Box::new(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "An existing connection was forcibly closed by the remote host.",
            )),
        };
        assert!(is_transport_failure(&aborted));
        let error = classify_failure(&aborted, RdpErrorKind::Session);
        assert_eq!(error.kind, RdpErrorKind::Transport);
        assert!(
            error.message.contains("forcibly closed"),
            "the user needs the cause, not the context: {}",
            error.message
        );
        assert!(
            !aborted.to_string().contains("forcibly closed"),
            "the old classifier only ever saw the context"
        );
    }

    #[test]
    fn termination_classification_refuses_to_chase_an_undecodable_frame() {
        let decode = io::Error::new(
            io::ErrorKind::InvalidData,
            ironrdp_core::DecodeError::new(
                "decode",
                ironrdp_core::DecodeErrorKind::NotEnoughBytes {
                    received: 2,
                    expected: 8,
                    offset: None,
                },
            ),
        );
        assert!(
            !is_transport_failure(&decode),
            "a decode failure surfaces through the reader as an I/O error, and a reconnect \
             would read the same bytes"
        );
        assert_eq!(
            classify_failure(&decode, RdpErrorKind::Session).kind,
            RdpErrorKind::Session
        );
    }

    #[test]
    fn termination_classification_keeps_keyword_detail_within_the_connection_kinds() {
        let tls = io::Error::other("TLS handshake failed");
        assert!(is_transport_failure(&tls));
        assert_eq!(
            classify_failure(&tls, RdpErrorKind::Session).kind,
            RdpErrorKind::Tls
        );
    }

    /// The reconnect decision used to hinge on this: each of these texts is matched by
    /// `classify_error` ahead of its transport keywords, and every kind it produces there
    /// is one the application never retries.
    #[test]
    fn transport_failure_stays_reconnectable_whatever_the_chain_mentions() {
        for text in [
            "CredSSP logon failed",
            "NLA negotiation failed",
            "cliprdr channel read failed",
            "certificate rejected by the peer",
            "x224 transport disconnected",
        ] {
            let aborted = Contextual {
                context: "read frame",
                cause: Box::new(io::Error::other(text)),
            };
            assert!(is_transport_failure(&aborted), "{text}");
            assert_eq!(
                classify_failure(&aborted, RdpErrorKind::Session).kind,
                RdpErrorKind::Transport,
                "the text may sharpen the label but not close the session: {text}"
            );
        }
    }

    /// The guard must not become a blanket rewrite: with no I/O failure in the chain the
    /// keywords still decide, including the kinds that are deliberately not retried.
    #[test]
    fn non_transport_termination_still_reaches_the_non_retryable_kinds() {
        let logon = Contextual {
            context: "active stage",
            cause: Box::new(Text("CredSSP logon failed")),
        };
        assert!(!is_transport_failure(&logon));
        assert_eq!(
            classify_failure(&logon, RdpErrorKind::Session).kind,
            RdpErrorKind::Authentication
        );
    }

    /// A refusal during the connection sequence used to fall back to `Transport`, which
    /// made every unrecognised server decision -- including a policy denial -- retryable.
    #[test]
    fn connection_refusal_without_an_io_cause_is_not_retried() {
        let denied = Contextual {
            context: "connection",
            cause: Box::new(Text("the server denied the connection")),
        };
        assert!(!is_transport_failure(&denied));
        assert_eq!(
            classify_failure(&denied, RdpErrorKind::Negotiation).kind,
            RdpErrorKind::Negotiation
        );
    }

    #[test]
    fn connection_failure_with_an_io_cause_stays_reconnectable() {
        let unreachable = Contextual {
            context: "connection",
            cause: Box::new(io::Error::other(
                "No connection could be made because the target machine actively refused it.",
            )),
        };
        assert!(is_transport_failure(&unreachable));
        assert_eq!(
            classify_failure(&unreachable, RdpErrorKind::Negotiation).kind,
            RdpErrorKind::ConnectionRefused
        );
    }

    #[test]
    fn error_chain_appends_every_cause() {
        let nested = Contextual {
            context: "read frame",
            cause: Box::new(io::Error::other("peer closed without notice")),
        };
        assert_eq!(
            error_chain(&nested),
            "[read frame] custom error, caused by: peer closed without notice"
        );
    }

    #[tokio::test]
    async fn activated_session_without_pixels_reports_first_frame_timeout() {
        let (rdp_output_tx, rdp_output_rx) = output_channel(1);
        rdp_output_tx.try_send(RdpOutputEvent::Connected).unwrap();
        let (input_tx, _) = RdpInputSender::channel(1);
        let (output_tx, output_rx) = output::channel(1);
        forward_output(
            "session".to_string(),
            rdp_output_rx,
            output_tx,
            input_tx,
            Arc::new(CertificateGate::default()),
            Duration::from_millis(10),
            false,
        )
        .await;
        let Outbound::Control(message) = output_rx.recv().unwrap() else {
            panic!("expected a control message");
        };
        let RdpControlMessage::Error { error, fatal, .. } = *message else {
            panic!("expected a timeout error");
        };
        assert_eq!(error.kind, RdpErrorKind::Timeout);
        assert!(fatal);
        assert!(error.message.contains("first desktop frame"));
        assert!(!error.message.contains("security negotiation"));
        drop(rdp_output_tx);
    }

    #[tokio::test]
    async fn stalled_security_negotiation_reports_a_fatal_timeout() {
        let (rdp_output_tx, rdp_output_rx) = output_channel(1);
        let (input_tx, mut input_rx) = RdpInputSender::channel(1);
        let (output_tx, output_rx) = output::channel(1);

        forward_output(
            "session".to_string(),
            rdp_output_rx,
            output_tx,
            input_tx,
            Arc::new(CertificateGate::default()),
            Duration::from_millis(10),
            false,
        )
        .await;

        let Outbound::Control(message) = output_rx.recv().unwrap() else {
            panic!("expected a control message");
        };
        let RdpControlMessage::Error { error, fatal, .. } = *message else {
            panic!("expected a timeout error");
        };
        assert_eq!(error.kind, RdpErrorKind::Timeout);
        assert!(fatal);
        // The cancellation goes out through IronRDP's close signal rather than the
        // bounded input queue, precisely because nothing is draining that queue while
        // negotiation is stalled. `RdpInputSender::channel` does not hand back the close
        // receiver, so what is checked here is that no ordinary input was queued either.
        assert!(input_rx.try_recv().is_err());
        drop(rdp_output_tx);
    }

    #[test]
    fn ironrdp_panic_is_forwarded_without_multiline_output() {
        let (output_tx, output_rx) = output::channel(1);
        report_ironrdp_panic(
            &output_tx,
            "session",
            Box::new("connector assertion\nfailed".to_string()),
        );

        let Outbound::Control(message) = output_rx.recv().unwrap() else {
            panic!("expected a control message");
        };
        let RdpControlMessage::Error { error, fatal, .. } = *message else {
            panic!("expected a helper crash error");
        };
        assert_eq!(error.kind, RdpErrorKind::HelperCrashed);
        assert_eq!(
            error.message,
            "IronRDP runtime panicked: connector assertion failed"
        );
        assert!(fatal);
    }

    fn desktop_update(
        framebuffer_width: u16,
        framebuffer_height: u16,
        region: InclusiveRectangle,
        pixels: Vec<u32>,
    ) -> DesktopUpdate {
        DesktopUpdate::new(
            pixels,
            NonZeroU16::new(framebuffer_width).unwrap(),
            NonZeroU16::new(framebuffer_height).unwrap(),
            region,
        )
        .expect("valid desktop update")
    }

    #[test]
    fn first_complete_desktop_update_resets_and_converts_rgb_to_bgra() {
        let update = desktop_update(
            2,
            1,
            InclusiveRectangle {
                left: 0,
                top: 0,
                right: 1,
                bottom: 0,
            },
            vec![0x0011_2233, 0x00aa_bbcc],
        );
        let mut state = DesktopOutputState::default();
        let prepared = state
            .prepare(desktop_update_payload(update).unwrap())
            .unwrap();

        assert_eq!(prepared.reset, Some((1, 2, 1)));
        let nyaterm_remote_desktop::RdpFrameEvent::Bitmap {
            epoch,
            full,
            x,
            y,
            width,
            height,
            stride,
            pixels,
            ..
        } = prepared.frame
        else {
            unreachable!()
        };
        assert_eq!(
            (epoch, full, x, y, width, height, stride),
            (1, true, 0, 0, 2, 1, 8)
        );
        assert_eq!(pixels, [0x33, 0x22, 0x11, 0xff, 0xcc, 0xbb, 0xaa, 0xff]);
    }

    #[test]
    fn graphics_pipeline_follows_the_saved_request_at_32_bit_depth() {
        for (depth, requested, expected) in [
            (32, true, true),
            (32, false, false),
            (16, true, false),
            (24, true, false),
        ] {
            let mut source = helper_config();
            source.display.color_depth = depth;
            source.display.graphics_pipeline = requested;
            source.redirection.clipboard = false;
            let (output_tx, _output_rx) = output::channel(1);
            let (built, _, _) = build_config(
                "session",
                &source,
                output_tx,
                Arc::new(CertificateGate::default()),
            )
            .unwrap();
            assert_eq!(built.connector().support_dyn_vc_gfx_protocol, expected);
            assert_eq!(source.display.graphics_pipeline, requested);
        }
    }

    #[test]
    fn unnegotiated_boundaries_do_not_emit_new_control_messages() {
        let mut state = DesktopOutputState::default();
        state
            .prepare(DesktopPayload {
                pixel_lease: None,
                framebuffer_width: 1,
                framebuffer_height: 1,
                x: 0,
                y: 0,
                width: 1,
                height: 1,
                pixels: vec![1; 4],
            })
            .unwrap();
        let (tx, rx) = output::channel(2);
        let (input, _) = RdpInputSender::channel(1);
        forward_desktop_complete("s", &tx, &input, &mut state, false).unwrap();
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn split_desktop_packets_cover_every_row_before_completion() {
        let pixels: Vec<u8> = (0..96).collect();
        let frame = RdpFrameEvent::Bitmap {
            epoch: 1,
            full: true,
            x: 0,
            y: 0,
            width: 4,
            height: 6,
            stride: 16,
            format: PixelFormat::Bgra8,
            pixels: pixels.clone().into(),
        };
        let (tx, rx) = output::channel(8);
        // The 37-byte prefix leaves room for exactly two rows per packet.
        send_desktop_frame("s", frame, &tx, 69).await.unwrap();
        drop(tx);
        let mut fb = Framebuffer::new(1, 4, 6, RDP_FRAMEBUFFER_LIMITS).unwrap();
        let mut count = 0;
        for outbound in rx {
            let (Outbound::Packet(packet) | Outbound::BudgetedPacket { packet, .. }) = outbound
            else {
                panic!("expected bitmap packet")
            };
            assert!(packet.encoded_len().unwrap() <= 69 + nyaterm_remote_desktop::HEADER_LEN);
            let (session, frame) = decode_frame_packet_owned(packet).unwrap();
            assert_eq!(session, "s");
            fb.apply(&frame).unwrap();
            count += 1;
        }
        assert_eq!(count, 3);
        assert_eq!(fb.pixels(), pixels);
    }

    #[tokio::test]
    async fn negotiated_boundaries_follow_all_regions_and_same_size_reconnect_resets_epoch() {
        let (sender, receiver) = output_channel(16);
        for lifecycle in [RdpOutputEvent::Connected, RdpOutputEvent::AutoReconnected] {
            sender.try_send(lifecycle).unwrap();
            sender
                .try_send(RdpOutputEvent::DesktopUpdate(desktop_update(
                    2,
                    1,
                    InclusiveRectangle {
                        left: 0,
                        top: 0,
                        right: 1,
                        bottom: 0,
                    },
                    vec![0x0011_2233; 2],
                )))
                .unwrap();
            sender
                .try_send(RdpOutputEvent::DesktopUpdate(desktop_update(
                    2,
                    1,
                    InclusiveRectangle {
                        left: 1,
                        top: 0,
                        right: 1,
                        bottom: 0,
                    },
                    vec![0x0044_5566],
                )))
                .unwrap();
            sender
                .try_send(RdpOutputEvent::DesktopUpdateComplete)
                .unwrap();
        }
        drop(sender);
        let (input, _) = RdpInputSender::channel(1);
        let (tx, rx) = output::channel(32);
        forward_output(
            "s".to_string(),
            receiver,
            tx,
            input,
            Arc::new(CertificateGate::default()),
            Duration::from_secs(1),
            true,
        )
        .await;
        let mut submissions = Vec::new();
        for outbound in rx {
            match outbound {
                Outbound::Control(message) => match *message {
                    RdpControlMessage::DesktopReset { epoch, .. } => {
                        submissions.push(("reset", epoch, 0))
                    }
                    RdpControlMessage::FrameUpdateComplete {
                        epoch, sequence, ..
                    } => submissions.push(("complete", epoch, sequence)),
                    _ => {}
                },
                Outbound::Packet(packet) | Outbound::BudgetedPacket { packet, .. } => {
                    if let Ok((_, RdpFrameEvent::Bitmap { epoch, .. })) =
                        decode_frame_packet_owned(packet)
                    {
                        submissions.push(("bitmap", epoch, 0));
                    }
                }
            }
        }
        assert_eq!(
            submissions,
            [
                ("reset", 1, 0),
                ("bitmap", 1, 0),
                ("bitmap", 1, 0),
                ("complete", 1, 1),
                ("reset", 2, 0),
                ("bitmap", 2, 0),
                ("bitmap", 2, 0),
                ("complete", 2, 1),
            ]
        );
    }

    #[test]
    fn submission_sequence_exhaustion_fails_without_wrapping() {
        let mut state = DesktopOutputState {
            epoch: 1,
            extent: Some((1, 1)),
            sequence: u64::MAX,
            pending: true,
        };
        assert_eq!(
            state.complete().unwrap_err(),
            "desktop submission sequence exhausted"
        );
        assert_eq!(state.sequence, u64::MAX);
        assert!(state.pending);
    }

    #[test]
    fn submission_boundary_flushes_without_waiting_for_the_output_queue_to_empty() {
        #[derive(Default)]
        struct Writer {
            bytes: Vec<u8>,
            flushes: usize,
        }
        impl io::Write for Writer {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.bytes.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                self.flushes += 1;
                Ok(())
            }
        }
        let mut writer = Writer::default();
        write_outbound(
            &mut writer,
            Outbound::control(RdpControlMessage::FrameUpdateComplete {
                session_id: "s".to_string(),
                epoch: 1,
                sequence: 1,
            }),
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(writer.flushes, 1);
        assert!(matches!(
            nyaterm_remote_desktop::decode_control(
                &nyaterm_remote_desktop::read_packet(&mut io::Cursor::new(writer.bytes))
                    .unwrap()
                    .unwrap()
            )
            .unwrap(),
            RdpControlMessage::FrameUpdateComplete {
                epoch: 1,
                sequence: 1,
                ..
            }
        ));
    }

    #[test]
    fn performance_flags_each_follow_their_own_setting() {
        let baseline = RdpDisplayConfig::default();
        let mut variants = Vec::new();
        let mut display = baseline.clone();
        display.display_wallpaper = false;
        variants.push((display, 0x01));
        let mut display = baseline.clone();
        display.display_themes = false;
        variants.push((display, 0x08));
        let mut display = baseline.clone();
        display.enable_font_smoothing = false;
        variants.push((display, 0x80));
        let mut display = baseline.clone();
        display.enable_desktop_composition = true;
        variants.push((display, 0x100));
        let mut display = baseline.clone();
        display.disable_full_window_drag = false;
        variants.push((display, 0x02));
        let mut display = baseline.clone();
        display.disable_menu_animations = false;
        variants.push((display, 0x04));
        let mut display = baseline.clone();
        display.disable_cursor_shadow = true;
        variants.push((display, 0x20));
        let mut display = baseline;
        display.disable_cursor_blinking = true;
        variants.push((display, 0x40));
        for (display, bit) in variants {
            assert_eq!(performance_flags_bits(&display) ^ 0x86, bit);
        }
    }

    #[test]
    fn performance_flags_follow_the_saved_connection_settings() {
        // Preserve the performance flags sent before these options were added.
        assert_eq!(performance_flags_bits(&RdpDisplayConfig::default()), 0x86);

        let display = RdpDisplayConfig {
            display_wallpaper: true,
            display_themes: true,
            enable_font_smoothing: false,
            enable_desktop_composition: true,
            disable_full_window_drag: false,
            disable_menu_animations: false,
            disable_cursor_shadow: false,
            disable_cursor_blinking: false,
            ..Default::default()
        };
        assert_eq!(performance_flags_bits(&display), 0x100);
    }

    #[test]
    fn partial_desktop_update_keeps_epoch_and_inclusive_region_size() {
        let mut state = DesktopOutputState::default();
        state
            .prepare(DesktopPayload {
                pixel_lease: None,
                framebuffer_width: 4,
                framebuffer_height: 3,
                x: 0,
                y: 0,
                width: 4,
                height: 3,
                pixels: vec![0; 4 * 3 * 4],
            })
            .unwrap();
        let update = desktop_update(
            4,
            3,
            InclusiveRectangle {
                left: 1,
                top: 1,
                right: 2,
                bottom: 2,
            },
            vec![0x0001_0203; 4],
        );
        let prepared = state
            .prepare(desktop_update_payload(update).unwrap())
            .unwrap();

        assert_eq!(prepared.reset, None);
        let nyaterm_remote_desktop::RdpFrameEvent::Bitmap {
            epoch,
            full,
            x,
            y,
            width,
            height,
            stride,
            ..
        } = prepared.frame
        else {
            unreachable!()
        };
        assert_eq!(
            (epoch, full, x, y, width, height, stride),
            (1, false, 1, 1, 2, 2, 8)
        );
    }

    #[test]
    fn framebuffer_extent_change_advances_epoch() {
        let mut state = DesktopOutputState::default();
        let first = state
            .prepare(DesktopPayload {
                pixel_lease: None,
                framebuffer_width: 1,
                framebuffer_height: 1,
                x: 0,
                y: 0,
                width: 1,
                height: 1,
                pixels: vec![0; 4],
            })
            .unwrap();
        let resized = state
            .prepare(DesktopPayload {
                pixel_lease: None,
                framebuffer_width: 2,
                framebuffer_height: 1,
                x: 0,
                y: 0,
                width: 2,
                height: 1,
                pixels: vec![0; 8],
            })
            .unwrap();

        assert_eq!(first.reset, Some((1, 1, 1)));
        assert_eq!(resized.reset, Some((2, 2, 1)));
    }

    #[test]
    fn oversized_framebuffer_is_rejected_before_state_changes() {
        let mut state = DesktopOutputState::default();
        let error = state
            .prepare(DesktopPayload {
                pixel_lease: None,
                framebuffer_width: 8193,
                framebuffer_height: 1,
                x: 0,
                y: 0,
                width: 1,
                height: 1,
                pixels: vec![0; 4],
            })
            .expect_err("oversized desktop must be rejected");

        assert_eq!(
            error,
            "framebuffer dimensions are outside the supported range"
        );
        assert_eq!(state.epoch, 0);
        assert_eq!(state.extent, None);
    }

    #[test]
    fn request_full_frame_is_forwarded_to_ironrdp() {
        let (sender, mut receiver) = RdpInputSender::channel(1);

        assert!(forward_full_frame_request(&sender).unwrap());
        assert!(matches!(
            receiver.try_recv(),
            Ok(IronInput::RequestFullFrame)
        ));
    }

    #[test]
    fn committed_text_is_validated_before_utf16_press_release_conversion() {
        let events = [
            RdpInputEvent::Unicode {
                text: "valid".to_string(),
            },
            RdpInputEvent::Unicode {
                text: "invalid\ntext".to_string(),
            },
        ];
        assert!(validate_input_events(&events).is_err());

        let mut state = InputDatabase::default();
        let converted = convert_input(
            RdpInputEvent::Unicode {
                text: "A😀".to_string(),
            },
            &mut state,
        )
        .expect("non-empty committed text");
        let expected = [
            (KeyboardFlags::empty(), 0x0041),
            (KeyboardFlags::RELEASE, 0x0041),
            (KeyboardFlags::empty(), 0xd83d),
            (KeyboardFlags::empty(), 0xde00),
            (KeyboardFlags::RELEASE, 0xd83d),
            (KeyboardFlags::RELEASE, 0xde00),
        ];
        assert_eq!(converted.len(), expected.len());
        for (event, (expected_flags, expected_unit)) in converted.iter().zip(expected) {
            let FastPathInputEvent::UnicodeKeyboardEvent(flags, unit) = event else {
                panic!("expected Unicode keyboard event");
            };
            assert_eq!(*flags, expected_flags);
            assert_eq!(*unit, expected_unit);
        }
        assert!(!state.is_unicode_key_pressed('A'));
        assert!(!state.is_unicode_key_pressed('😀'));
    }

    fn assert_keyboard_batch(batch: &[FastPathInputEvent], expected: &[(KeyboardFlags, u8)]) {
        assert_eq!(batch.len(), expected.len());
        for (event, (expected_flags, expected_code)) in batch.iter().zip(expected) {
            let FastPathInputEvent::KeyboardEvent(flags, code) = event else {
                panic!("Secure Attention must contain only keyboard events");
            };
            assert_eq!(*flags, *expected_flags);
            assert_eq!(*code, *expected_code);
        }
    }

    #[test]
    fn secure_attention_is_one_ordered_fast_path_batch() {
        let state = InputDatabase::default();
        let batch = secure_attention_input(&state);
        assert_keyboard_batch(
            &batch,
            &[
                (KeyboardFlags::empty(), 0x1d),
                (KeyboardFlags::empty(), 0x38),
                (KeyboardFlags::EXTENDED, 0x53),
                (KeyboardFlags::EXTENDED | KeyboardFlags::RELEASE, 0x53),
                (KeyboardFlags::RELEASE, 0x38),
                (KeyboardFlags::RELEASE, 0x1d),
            ],
        );
        assert!(!state.is_key_pressed(Scancode::from_u8(false, 0x1d)));
    }

    #[test]
    fn secure_attention_reuses_held_ctrl_and_preserves_state() {
        let mut state = InputDatabase::default();
        let _ = state.apply([Operation::KeyPressed(Scancode::from_u8(true, 0x1d))]);

        let batch = secure_attention_input(&state);

        assert_keyboard_batch(
            &batch,
            &[
                (KeyboardFlags::empty(), 0x38),
                (KeyboardFlags::EXTENDED, 0x53),
                (KeyboardFlags::EXTENDED | KeyboardFlags::RELEASE, 0x53),
                (KeyboardFlags::RELEASE, 0x38),
            ],
        );
        assert!(state.is_key_pressed(Scancode::from_u8(true, 0x1d)));
    }

    #[test]
    fn secure_attention_reuses_held_alt_and_preserves_state() {
        let mut state = InputDatabase::default();
        let _ = state.apply([Operation::KeyPressed(Scancode::from_u8(true, 0x38))]);

        let batch = secure_attention_input(&state);

        assert_keyboard_batch(
            &batch,
            &[
                (KeyboardFlags::empty(), 0x1d),
                (KeyboardFlags::EXTENDED, 0x53),
                (KeyboardFlags::EXTENDED | KeyboardFlags::RELEASE, 0x53),
                (KeyboardFlags::RELEASE, 0x1d),
            ],
        );
        assert!(state.is_key_pressed(Scancode::from_u8(true, 0x38)));
    }

    #[test]
    fn secure_attention_reuses_both_held_modifiers_and_preserves_state() {
        let mut state = InputDatabase::default();
        let _ = state.apply([
            Operation::KeyPressed(Scancode::from_u8(false, 0x1d)),
            Operation::KeyPressed(Scancode::from_u8(true, 0x38)),
        ]);

        let batch = secure_attention_input(&state);

        assert_keyboard_batch(
            &batch,
            &[
                (KeyboardFlags::EXTENDED, 0x53),
                (KeyboardFlags::EXTENDED | KeyboardFlags::RELEASE, 0x53),
            ],
        );
        assert!(state.is_key_pressed(Scancode::from_u8(false, 0x1d)));
        assert!(state.is_key_pressed(Scancode::from_u8(true, 0x38)));
    }

    #[tokio::test]
    async fn secure_attention_waits_for_full_queue_and_eventually_enqueues() {
        let (sender, mut receiver) = RdpInputSender::channel(1);
        assert!(send_iron_input(&sender, IronInput::RequestFullFrame).unwrap());
        let batch = secure_attention_input(&InputDatabase::default());
        let enqueue_sender = sender.clone();
        let enqueue = tokio::spawn(async move {
            send_reliable_iron_input(&enqueue_sender, IronInput::FastPath(batch)).await
        });

        tokio::task::yield_now().await;
        assert!(!enqueue.is_finished());
        assert!(matches!(
            receiver.recv().await.unwrap(),
            IronInput::RequestFullFrame
        ));
        tokio::time::timeout(Duration::from_secs(1), enqueue)
            .await
            .expect("reliable enqueue timed out")
            .expect("reliable enqueue task panicked")
            .expect("reliable enqueue failed");

        let IronInput::FastPath(batch) = receiver.recv().await.unwrap() else {
            panic!("expected queued Secure Attention batch");
        };
        assert_keyboard_batch(
            &batch,
            &[
                (KeyboardFlags::empty(), 0x1d),
                (KeyboardFlags::empty(), 0x38),
                (KeyboardFlags::EXTENDED, 0x53),
                (KeyboardFlags::EXTENDED | KeyboardFlags::RELEASE, 0x53),
                (KeyboardFlags::RELEASE, 0x38),
                (KeyboardFlags::RELEASE, 0x1d),
            ],
        );
    }

    #[tokio::test]
    async fn secure_attention_reliable_enqueue_fails_when_queue_is_closed() {
        let (sender, receiver) = RdpInputSender::channel(1);
        drop(receiver);

        let error = send_reliable_iron_input(
            &sender,
            IronInput::FastPath(secure_attention_input(&InputDatabase::default())),
        )
        .await
        .expect_err("closed queue must reject Secure Attention");

        assert_eq!(error.to_string(), "IronRDP input channel closed");
    }

    #[tokio::test]
    async fn reliable_key_release_waits_for_capacity_and_updates_state() {
        let (sender, mut receiver) = RdpInputSender::channel(1);
        assert!(send_iron_input(&sender, IronInput::RequestFullFrame).unwrap());

        let mut state = InputDatabase::default();
        let _ = state.apply([Operation::KeyPressed(Scancode::from_u8(false, 0x1d))]);
        {
            let release = convert_and_send_input(
                &sender,
                RdpInputEvent::KeyUp {
                    scan_code: 0x1d,
                    extended: false,
                    repeat: false,
                },
                &mut state,
            );
            tokio::pin!(release);
            tokio::select! {
                _ = &mut release => panic!("release must wait while the queue is full"),
                _ = tokio::task::yield_now() => {}
            }
            assert!(matches!(
                receiver.recv().await,
                Some(IronInput::RequestFullFrame)
            ));
            release.await.unwrap();
        }
        assert!(!state.is_key_pressed(Scancode::from_u8(false, 0x1d)));
        assert!(matches!(
            receiver.recv().await,
            Some(IronInput::FastPath(_))
        ));

        let (closed_sender, closed_receiver) = RdpInputSender::channel(1);
        drop(closed_receiver);
        let _ = state.apply([Operation::KeyPressed(Scancode::from_u8(false, 0x38))]);
        assert!(
            convert_and_send_input(
                &closed_sender,
                RdpInputEvent::KeyUp {
                    scan_code: 0x38,
                    extended: false,
                    repeat: false,
                },
                &mut state,
            )
            .await
            .is_err()
        );
    }

    #[test]
    fn pointer_buttons_wheels_and_extended_buttons_are_distinct_from_move() {
        let position = RemotePoint { x: 40, y: 50 };
        let mut state = InputDatabase::default();
        let movement = convert_input(
            RdpInputEvent::Pointer(RemotePointerEvent::Move { position }),
            &mut state,
        )
        .unwrap();
        let [FastPathInputEvent::MouseEvent(movement)] = movement.as_slice() else {
            panic!("expected one pointer move");
        };
        assert_eq!(movement.flags, PointerFlags::MOVE);

        let button = convert_input(
            RdpInputEvent::Pointer(RemotePointerEvent::Button {
                position,
                button: RemotePointerButton::Left,
                pressed: true,
            }),
            &mut state,
        )
        .unwrap();
        let [FastPathInputEvent::MouseEvent(button)] = button.as_slice() else {
            panic!("expected one pointer button event");
        };
        assert!(
            button
                .flags
                .contains(PointerFlags::LEFT_BUTTON | PointerFlags::DOWN)
        );
        assert!(!button.flags.contains(PointerFlags::MOVE));

        let wheel = convert_input(
            RdpInputEvent::Pointer(RemotePointerEvent::Wheel {
                position,
                axis: RemoteWheelAxis::Horizontal,
                rotation_units: -120,
            }),
            &mut state,
        )
        .unwrap();
        let [FastPathInputEvent::MouseEvent(wheel)] = wheel.as_slice() else {
            panic!("expected one wheel event");
        };
        assert!(wheel.flags.contains(PointerFlags::HORIZONTAL_WHEEL));
        assert!(!wheel.flags.contains(PointerFlags::MOVE));
        assert_eq!(wheel.number_of_wheel_rotation_units, -120);

        let extended = convert_input(
            RdpInputEvent::Pointer(RemotePointerEvent::Button {
                position,
                button: RemotePointerButton::X1,
                pressed: true,
            }),
            &mut state,
        )
        .unwrap();
        let [FastPathInputEvent::MouseEventEx(extended)] = extended.as_slice() else {
            panic!("expected one extended pointer event");
        };
        assert!(
            extended
                .flags
                .contains(PointerXFlags::BUTTON1 | PointerXFlags::DOWN)
        );
    }
}
