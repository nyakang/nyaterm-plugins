use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, mpsc};
#[cfg(test)]
use std::time::{Duration, Instant};

use nyaterm_remote_desktop::{PacketType, RdpControlMessage};
use tokio::sync::Notify;

use crate::Outbound;

const CONTROL_BYTES: usize = 4 * 1024 * 1024;

struct State {
    queue: VecDeque<(Outbound, usize, bool)>,
    control_items: usize,
    control_bytes: usize,
    pixel_items: usize,
    pong: Option<u64>,
    senders: usize,
    closed: bool,
}

struct Shared {
    state: Mutex<State>,
    ready: Condvar,
    space: Notify,
    control_capacity: usize,
    pixel_capacity: usize,
}

pub(crate) struct OutputSender(Arc<Shared>);
pub(crate) struct OutputReceiver(Arc<Shared>);

#[cfg(test)]
pub(crate) fn channel(capacity: usize) -> (OutputSender, OutputReceiver) {
    channel_with_limits(capacity, capacity)
}

pub(crate) fn channel_with_limits(
    control_capacity: usize,
    pixel_capacity: usize,
) -> (OutputSender, OutputReceiver) {
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            queue: VecDeque::new(),
            control_items: 0,
            control_bytes: 0,
            pixel_items: 0,
            pong: None,
            senders: 1,
            closed: false,
        }),
        ready: Condvar::new(),
        space: Notify::new(),
        control_capacity,
        pixel_capacity,
    });
    (OutputSender(Arc::clone(&shared)), OutputReceiver(shared))
}

impl Clone for OutputSender {
    fn clone(&self) -> Self {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .senders += 1;
        Self(Arc::clone(&self.0))
    }
}

impl Drop for OutputSender {
    fn drop(&mut self) {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .senders -= 1;
        self.0.ready.notify_all();
    }
}

impl OutputSender {
    /// Callbacks and the control reader never wait behind pixel output.
    /// Exhausting the reliable control allowance closes the stream instead of losing a message.
    pub(crate) fn send(&self, outbound: Outbound) -> Result<(), mpsc::SendError<Outbound>> {
        self.try_send(outbound).map_err(|error| {
            self.close();
            match error {
                mpsc::TrySendError::Full(value) | mpsc::TrySendError::Disconnected(value) => {
                    mpsc::SendError(value)
                }
            }
        })
    }

    pub(crate) fn try_send(&self, outbound: Outbound) -> Result<(), mpsc::TrySendError<Outbound>> {
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.closed {
            return Err(mpsc::TrySendError::Disconnected(outbound));
        }
        if let Outbound::Control(message) = &outbound
            && let RdpControlMessage::Pong { sequence } = **message
        {
            state.pong = Some(sequence);
            drop(state);
            self.0.ready.notify_one();
            return Ok(());
        }
        let (pixel, bytes) = match &outbound {
            Outbound::Packet(packet) | Outbound::BudgetedPacket { packet, .. } => (
                packet.packet_type == PacketType::Frame,
                packet.encoded_len().unwrap_or(CONTROL_BYTES + 1),
            ),
            Outbound::Control(message) => (
                false,
                nyaterm_remote_desktop::encode_control(message)
                    .map_or(CONTROL_BYTES + 1, |packet| packet.payload.len()),
            ),
        };
        if (pixel && state.pixel_items == self.0.pixel_capacity)
            || (!pixel
                && (state.control_items == self.0.control_capacity
                    || state.control_bytes.saturating_add(bytes) > CONTROL_BYTES))
        {
            return Err(mpsc::TrySendError::Full(outbound));
        }
        state.pixel_items += usize::from(pixel);
        state.control_items += usize::from(!pixel);
        if !pixel {
            state.control_bytes += bytes;
        }
        state.queue.push_back((outbound, bytes, pixel));
        drop(state);
        self.0.ready.notify_one();
        Ok(())
    }

    /// Cancellation drops this future and its owned packet without leaving a blocked thread.
    pub(crate) async fn send_async(
        &self,
        mut outbound: Outbound,
    ) -> Result<(), mpsc::SendError<Outbound>> {
        loop {
            let changed = self.0.space.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            match self.try_send(outbound) {
                Ok(()) => return Ok(()),
                Err(mpsc::TrySendError::Disconnected(value)) => return Err(mpsc::SendError(value)),
                Err(mpsc::TrySendError::Full(value)) => outbound = value,
            }
            changed.await;
        }
    }

    pub(crate) fn close(&self) {
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        state.closed = true;
        state.queue.clear();
        state.pong = None;
        drop(state);
        self.0.ready.notify_all();
        self.0.space.notify_waiters();
    }
}

impl OutputReceiver {
    fn take(&self, state: &mut State) -> Result<Outbound, mpsc::TryRecvError> {
        if let Some(sequence) = state.pong.take() {
            return Ok(Outbound::control(RdpControlMessage::Pong { sequence }));
        }
        if let Some((outbound, bytes, pixel)) = state.queue.pop_front() {
            state.pixel_items -= usize::from(pixel);
            state.control_items -= usize::from(!pixel);
            if !pixel {
                state.control_bytes -= bytes;
            }
            self.0.space.notify_waiters();
            return Ok(outbound);
        }
        Err(if state.closed || state.senders == 0 {
            mpsc::TryRecvError::Disconnected
        } else {
            mpsc::TryRecvError::Empty
        })
    }

    pub(crate) fn try_recv(&self) -> Result<Outbound, mpsc::TryRecvError> {
        self.take(&mut self.0.state.lock().unwrap_or_else(|p| p.into_inner()))
    }

    pub(crate) fn recv(&self) -> Result<Outbound, mpsc::RecvError> {
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            match self.take(&mut state) {
                Ok(value) => return Ok(value),
                Err(mpsc::TryRecvError::Disconnected) => return Err(mpsc::RecvError),
                Err(mpsc::TryRecvError::Empty) => {
                    state = self.0.ready.wait(state).unwrap_or_else(|p| p.into_inner())
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Outbound, mpsc::RecvTimeoutError> {
        let deadline = Instant::now() + timeout;
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            match self.take(&mut state) {
                Ok(value) => return Ok(value),
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err(mpsc::RecvTimeoutError::Disconnected);
                }
                Err(mpsc::TryRecvError::Empty) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(mpsc::RecvTimeoutError::Timeout);
                    }
                    state = self
                        .0
                        .ready
                        .wait_timeout(state, remaining)
                        .unwrap_or_else(|p| p.into_inner())
                        .0;
                }
            }
        }
    }
}

impl Drop for OutputReceiver {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        state.closed = true;
        state.queue.clear();
        state.pong = None;
        drop(state);
        self.0.space.notify_waiters();
    }
}

impl Iterator for OutputReceiver {
    type Item = Outbound;
    fn next(&mut self) -> Option<Self::Item> {
        self.recv().ok()
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::num::{NonZeroU16, NonZeroU32};
    use std::sync::mpsc;
    use std::time::Duration;

    use ironrdp_client::output_channel::{OutputEventSender, output_channel_with_pixel_budget};
    use ironrdp_client::rdp::{DesktopUpdate, RdpOutputEvent};
    use ironrdp_pdu::geometry::InclusiveRectangle;
    use nyaterm_remote_desktop::{
        PixelFormat, RdpControlMessage, RdpFrameEvent, encode_frame_packet_owned,
    };

    use crate::output::channel_with_limits;
    use crate::{Outbound, write_outbound};

    async fn leased_packet() -> (OutputEventSender, Outbound) {
        let (sender, mut receiver) =
            output_channel_with_pixel_budget(1, NonZeroU32::new(4).unwrap());
        sender
            .send(RdpOutputEvent::DesktopUpdate(
                DesktopUpdate::new(
                    vec![0],
                    NonZeroU16::new(1).unwrap(),
                    NonZeroU16::new(1).unwrap(),
                    InclusiveRectangle {
                        left: 0,
                        top: 0,
                        right: 0,
                        bottom: 0,
                    },
                )
                .unwrap(),
            ))
            .await
            .unwrap();
        let Some(RdpOutputEvent::DesktopUpdate(update)) = receiver.recv().await else {
            panic!("desktop pixels")
        };
        let (_, _, _, _, lease) = update.into_parts_with_lease();
        let packet = encode_frame_packet_owned(
            "test",
            RdpFrameEvent::Bitmap {
                epoch: 1,
                full: true,
                x: 0,
                y: 0,
                width: 1,
                height: 1,
                stride: 4,
                format: PixelFormat::Bgra8,
                pixels: vec![0; 4].into(),
            },
        )
        .unwrap();
        (sender, Outbound::BudgetedPacket { packet, lease })
    }

    #[tokio::test]
    async fn full_pixel_queue_keeps_pongs_and_reliable_controls_responsive() {
        let (sender, receiver) = channel_with_limits(2, 1);
        let (_, first) = leased_packet().await;
        let (_, second) = leased_packet().await;
        sender
            .send_async(first)
            .await
            .unwrap_or_else(|_| panic!("first packet"));
        let waiting = sender.send_async(second);
        tokio::pin!(waiting);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut waiting)
                .await
                .is_err()
        );
        sender
            .send(Outbound::control(RdpControlMessage::Pong { sequence: 4 }))
            .unwrap_or_else(|_| panic!("pong"));
        sender
            .send(Outbound::control(RdpControlMessage::Pong { sequence: 5 }))
            .unwrap_or_else(|_| panic!("latest pong"));
        sender
            .send(Outbound::control(RdpControlMessage::FrameUpdateComplete {
                session_id: "test".into(),
                epoch: 1,
                sequence: 1,
            }))
            .unwrap_or_else(|_| panic!("completion"));
        assert!(
            matches!(receiver.recv().unwrap(), Outbound::Control(message) if matches!(*message, RdpControlMessage::Pong { sequence: 5 }))
        );
        assert!(matches!(
            receiver.recv().unwrap(),
            Outbound::BudgetedPacket { .. }
        ));
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .unwrap()
            .unwrap_or_else(|_| panic!("second packet"));
        assert!(
            matches!(receiver.recv().unwrap(), Outbound::Control(message) if matches!(*message, RdpControlMessage::FrameUpdateComplete { sequence: 1, .. }))
        );
        assert!(matches!(
            receiver.recv().unwrap(),
            Outbound::BudgetedPacket { .. }
        ));
    }

    #[tokio::test]
    async fn cancelling_waiting_pixels_and_dropping_receiver_release_all_leases() {
        let (sender, receiver) = channel_with_limits(1, 1);
        let (first_budget, first) = leased_packet().await;
        let (second_budget, second) = leased_packet().await;
        sender
            .send_async(first)
            .await
            .unwrap_or_else(|_| panic!("first packet"));
        let mut waiting = Box::pin(sender.send_async(second));
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut waiting)
                .await
                .is_err()
        );
        assert_eq!(second_budget.pixel_bytes_in_use(), 4);
        drop(waiting);
        assert_eq!(second_budget.pixel_bytes_in_use(), 0);
        drop(receiver);
        assert_eq!(first_budget.pixel_bytes_in_use(), 0);
        let (_, next) = leased_packet().await;
        assert!(sender.send_async(next).await.is_err());
    }

    #[tokio::test]
    async fn stdout_keeps_pixel_lease_until_a_write_finishes_or_fails() {
        struct FailingWriter(OutputEventSender);
        impl io::Write for FailingWriter {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                assert_eq!(self.0.pixel_bytes_in_use(), 4);
                Err(io::Error::from(io::ErrorKind::BrokenPipe))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let (budget, packet) = leased_packet().await;
        let mut writer = FailingWriter(budget.clone());
        let mut leases = Vec::new();
        assert_eq!(
            write_outbound(&mut writer, packet, &mut leases)
                .unwrap_err()
                .kind(),
            io::ErrorKind::BrokenPipe
        );
        assert_eq!(budget.pixel_bytes_in_use(), 4);
        drop(writer);
        drop(leases);
        assert_eq!(budget.pixel_bytes_in_use(), 0);
    }

    #[tokio::test]
    async fn buffered_stdout_keeps_pixel_budget_until_a_successful_flush() {
        let (budget, packet) = leased_packet().await;
        let mut writer = io::BufWriter::with_capacity(4096, Vec::new());
        let mut leases = Vec::new();
        write_outbound(&mut writer, packet, &mut leases).unwrap();
        assert!(writer.get_ref().is_empty());
        assert_eq!(budget.pixel_bytes_in_use(), 4);
        write_outbound(
            &mut writer,
            Outbound::control(RdpControlMessage::Pong { sequence: 1 }),
            &mut leases,
        )
        .unwrap();
        assert!(!writer.get_ref().is_empty());
        assert_eq!(budget.pixel_bytes_in_use(), 0);
    }

    #[test]
    fn reliable_control_overflow_closes_without_blocking() {
        let (sender, receiver) = channel_with_limits(1, 1);
        let complete = || {
            Outbound::control(RdpControlMessage::FrameUpdateComplete {
                session_id: "test".into(),
                epoch: 1,
                sequence: 1,
            })
        };
        assert!(sender.send(complete()).is_ok());
        assert!(sender.send(complete()).is_err());
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
    }
}
