//! A single ordered writer queue. Pixel credit survives the final stdout flush.
use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use tokio::sync::Notify;

use crate::{Outbound, VncControlMessage};

const DATA_LIMIT: usize = 32;
const CONTROL_RESERVE: usize = 16;

struct State {
    packets: VecDeque<Outbound>,
    pong: Option<u64>,
    last_was_pong: bool,
    senders: usize,
    closed: bool,
}
struct Shared {
    state: Mutex<State>,
    readable: Condvar,
    writable: Notify,
    limit: usize,
}

pub(super) struct OutputSender(Arc<Shared>);
pub(super) struct OutputReceiver(Arc<Shared>);

pub(super) fn channel() -> (OutputSender, OutputReceiver) {
    channel_with_limit(DATA_LIMIT)
}

pub(super) fn channel_with_limit(limit: usize) -> (OutputSender, OutputReceiver) {
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            packets: VecDeque::new(),
            pong: None,
            last_was_pong: false,
            senders: 1,
            closed: false,
        }),
        readable: Condvar::new(),
        writable: Notify::new(),
        limit,
    });
    (OutputSender(shared.clone()), OutputReceiver(shared))
}

impl OutputSender {
    /// Stdin must never wait for stdout. Pong is state, so retain only the newest.
    pub(super) fn try_control(&self, control: VncControlMessage) -> io::Result<()> {
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.closed {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if let VncControlMessage::Pong { sequence } = control {
            state.pong = Some(sequence);
        } else {
            if state.packets.len() >= self.0.limit + CONTROL_RESERVE {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            state.packets.push_back(Outbound::Control(control));
        }
        drop(state);
        self.0.readable.notify_one();
        Ok(())
    }

    pub(super) async fn send(&self, outbound: Outbound) -> io::Result<()> {
        let mut outbound = Some(outbound);
        loop {
            let changed = self.0.writable.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
                if state.closed {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                if state.packets.len() < self.0.limit {
                    state
                        .packets
                        .push_back(outbound.take().expect("outbound ownership"));
                    drop(state);
                    self.0.readable.notify_one();
                    return Ok(());
                }
            }
            changed.await;
        }
    }
}
impl Clone for OutputSender {
    fn clone(&self) -> Self {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .senders += 1;
        Self(self.0.clone())
    }
}
impl Drop for OutputSender {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        state.senders -= 1;
        drop(state);
        self.0.readable.notify_all();
    }
}
impl OutputReceiver {
    fn pop(state: &mut State) -> Option<Outbound> {
        // Heartbeats bypass pixels but may not starve ordered framebuffer data.
        if (!state.last_was_pong || state.packets.is_empty())
            && let Some(sequence) = state.pong.take()
        {
            state.last_was_pong = true;
            return Some(Outbound::Control(VncControlMessage::Pong { sequence }));
        }
        let packet = state.packets.pop_front();
        if packet.is_some() {
            state.last_was_pong = false;
        }
        packet
    }
    pub(super) fn recv(&self) -> Result<Outbound, mpsc::RecvError> {
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if let Some(outbound) = Self::pop(&mut state) {
                drop(state);
                self.0.writable.notify_waiters();
                return Ok(outbound);
            }
            if state.senders == 0 || state.closed {
                return Err(mpsc::RecvError);
            }
            state = self
                .0
                .readable
                .wait(state)
                .unwrap_or_else(|p| p.into_inner());
        }
    }
    pub(super) fn try_recv(&self) -> Result<Outbound, mpsc::TryRecvError> {
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(outbound) = Self::pop(&mut state) {
            drop(state);
            self.0.writable.notify_waiters();
            Ok(outbound)
        } else if state.closed || state.senders == 0 {
            Err(mpsc::TryRecvError::Disconnected)
        } else {
            Err(mpsc::TryRecvError::Empty)
        }
    }
}
impl Drop for OutputReceiver {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        state.closed = true;
        state.packets.clear();
        drop(state);
        self.0.writable.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::channel_with_limit;
    use crate::{Outbound, VncControlMessage};
    use std::time::Duration;

    #[tokio::test]
    async fn stalled_data_does_not_block_coalesced_heartbeat_and_reliable_controls() {
        let (sender, receiver) = channel_with_limit(1);
        sender
            .send(Outbound::Control(VncControlMessage::Pong { sequence: 1 }))
            .await
            .unwrap();
        let blocked = sender.send(Outbound::Control(VncControlMessage::Pong { sequence: 2 }));
        tokio::pin!(blocked);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), blocked.as_mut())
                .await
                .is_err()
        );
        for sequence in 3..10_000 {
            sender
                .try_control(VncControlMessage::Pong { sequence })
                .unwrap();
        }
        assert!(matches!(
            receiver.try_recv(),
            Ok(Outbound::Control(VncControlMessage::Pong {
                sequence: 9999
            }))
        ));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Outbound::Control(VncControlMessage::Pong { sequence: 1 }))
        ));
        blocked.await.unwrap();
        assert!(matches!(
            receiver.try_recv(),
            Ok(Outbound::Control(VncControlMessage::Pong { sequence: 2 }))
        ));
    }

    #[tokio::test]
    async fn dropped_writer_wakes_blocked_async_producers() {
        let (sender, receiver) = channel_with_limit(1);
        sender
            .send(Outbound::Control(VncControlMessage::Pong { sequence: 1 }))
            .await
            .unwrap();
        let blocked = sender.send(Outbound::Control(VncControlMessage::Pong { sequence: 2 }));
        tokio::pin!(blocked);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), blocked.as_mut())
                .await
                .is_err()
        );
        drop(receiver);
        assert!(blocked.await.is_err());
    }
    #[tokio::test]
    async fn reliable_control_reserve_is_bounded_and_pongs_cannot_starve_data() {
        use nyaterm_remote_desktop::VncSessionState;
        let (sender, receiver) = channel_with_limit(1);
        sender
            .send(Outbound::Control(VncControlMessage::Pong { sequence: 0 }))
            .await
            .unwrap();
        for _ in 0..super::CONTROL_RESERVE {
            sender
                .try_control(VncControlMessage::State {
                    session_id: "test".into(),
                    state: VncSessionState::Disconnecting,
                    message: None,
                })
                .unwrap();
        }
        let overflow = sender
            .try_control(VncControlMessage::State {
                session_id: "test".into(),
                state: VncSessionState::Disconnected,
                message: None,
            })
            .unwrap_err();
        assert_eq!(overflow.kind(), std::io::ErrorKind::WouldBlock);
        sender
            .try_control(VncControlMessage::Pong { sequence: 1 })
            .unwrap();
        assert!(matches!(
            receiver.try_recv(),
            Ok(Outbound::Control(VncControlMessage::Pong { sequence: 1 }))
        ));
        sender
            .try_control(VncControlMessage::Pong { sequence: 2 })
            .unwrap();
        assert!(matches!(
            receiver.try_recv(),
            Ok(Outbound::Control(VncControlMessage::Pong { sequence: 0 }))
        ));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Outbound::Control(VncControlMessage::Pong { sequence: 2 }))
        ));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Outbound::Control(VncControlMessage::State {
                state: VncSessionState::Disconnecting,
                ..
            }))
        ));
    }
}
