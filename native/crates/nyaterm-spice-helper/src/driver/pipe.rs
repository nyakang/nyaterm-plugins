use std::collections::VecDeque;
use std::io::{self, BufWriter, Read, Write};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use nyaterm_remote_desktop::spice::ipc::encode_control;
use nyaterm_remote_desktop::spice::protocol::{SpiceControl, SpiceErrorKind};
use nyaterm_remote_desktop::{CONTROL_PAYLOAD_LIMIT, Packet, PacketType, write_packet_into};
use zeroize::Zeroizing;

const MAX_PACKETS: usize = 128;
const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_FRAMES: usize = 2;
const WRITE_BATCH_PACKETS: usize = 16;
const WRITE_BATCH_BYTES: usize = 256 * 1024;

#[derive(Default)]
struct Queue {
    packets: VecDeque<Packet>,
    bytes: usize,
    frames: usize,
    closed: bool,
    failed: bool,
}

#[derive(Default)]
pub(super) struct Outbox {
    queue: Mutex<Queue>,
    changed: Condvar,
}

impl Outbox {
    pub fn start(writer: impl Write + Send + 'static) -> io::Result<(Arc<Self>, JoinHandle<()>)> {
        let outbox = Arc::new(Self::default());
        let shared = outbox.clone();
        let worker = thread::Builder::new()
            .name("spice-stdout".into())
            .spawn(move || {
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| shared.write(writer)))
                    .is_err()
                {
                    shared
                        .queue
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .failed = true;
                }
            })?;
        Ok((outbox, worker))
    }

    pub fn control(&self, message: SpiceControl) -> Result<(), SpiceErrorKind> {
        let packet = encode_control(&message).map_err(|_| SpiceErrorKind::Protocol)?;
        self.send(packet)
    }

    pub fn send(&self, packet: Packet) -> Result<(), SpiceErrorKind> {
        let bytes = packet.encoded_len().map_err(|_| SpiceErrorKind::Protocol)?;
        let frame = packet.packet_type == PacketType::Frame;
        let mut queue = self.queue.lock().unwrap_or_else(|p| p.into_inner());
        if queue.closed || queue.failed {
            return Err(SpiceErrorKind::HelperCrash);
        }
        if queue.packets.len() >= MAX_PACKETS
            || queue.bytes + bytes > MAX_BYTES
            || (frame && queue.frames >= MAX_FRAMES)
        {
            return Err(SpiceErrorKind::ResourceLimit);
        }
        queue.bytes += bytes;
        queue.frames += usize::from(frame);
        queue.packets.push_back(packet);
        drop(queue);
        self.changed.notify_one();
        Ok(())
    }

    pub fn can_frame(&self) -> bool {
        let queue = self.queue.lock().unwrap_or_else(|p| p.into_inner());
        !queue.closed
            && !queue.failed
            && queue.frames < MAX_FRAMES
            && queue.bytes < MAX_BYTES / 2
            && queue.packets.len() < MAX_PACKETS / 2
    }

    pub fn failed(&self) -> bool {
        self.queue.lock().unwrap_or_else(|p| p.into_inner()).failed
    }

    pub fn finish(&self, result: Result<(), SpiceErrorKind>, worker: JoinHandle<()>) {
        let mut queue = self.queue.lock().unwrap_or_else(|p| p.into_inner());
        // One final small error is reserved outside ordinary queue limits.
        // Keep frame/reset ordering even when closing under backpressure.
        if let Err(error) = result
            && let Ok(packet) = encode_control(&SpiceControl::Error { error, fatal: true })
        {
            queue.bytes += packet.encoded_len().unwrap_or(0);
            queue.packets.push_back(packet);
        }
        queue.closed = true;
        drop(queue);
        self.changed.notify_one();
        let deadline = Instant::now() + Duration::from_millis(500);
        while !worker.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
        if worker.is_finished() {
            let _ = worker.join();
        }
    }

    fn write(&self, writer: impl Write) {
        let mut writer = BufWriter::with_capacity(256 * 1024, writer);
        loop {
            let packets = {
                let mut queue = self.queue.lock().unwrap_or_else(|p| p.into_inner());
                while queue.packets.is_empty() && !queue.closed {
                    queue = self.changed.wait(queue).unwrap_or_else(|p| p.into_inner());
                }
                if queue.packets.is_empty() {
                    return;
                }
                let mut packets = Vec::with_capacity(WRITE_BATCH_PACKETS);
                let mut bytes: usize = 0;
                while packets.len() < WRITE_BATCH_PACKETS {
                    let Some(packet) = queue.packets.front() else {
                        break;
                    };
                    let packet_bytes = packet.encoded_len().unwrap_or(usize::MAX);
                    if !packets.is_empty() && bytes.saturating_add(packet_bytes) > WRITE_BATCH_BYTES
                    {
                        break;
                    }
                    let packet = queue.packets.pop_front().expect("queue front exists");
                    bytes = bytes.saturating_add(packet_bytes);
                    packets.push(packet);
                }
                packets
            };
            let result = packets
                .iter()
                .try_for_each(|packet| write_packet_into(&mut writer, packet))
                .and_then(|()| writer.flush());
            let mut queue = self.queue.lock().unwrap_or_else(|p| p.into_inner());
            // In-flight bytes count until the OS write completes. A blocked
            // pipe cannot hide an extra frame outside the memory budget.
            if result.is_ok() {
                for packet in &packets {
                    queue.bytes = queue
                        .bytes
                        .saturating_sub(packet.encoded_len().unwrap_or(0));
                    queue.frames -= usize::from(packet.packet_type == PacketType::Frame);
                }
            }
            if result.is_err() {
                queue.failed = true;
                return;
            }
        }
    }
}

pub(super) fn start_reader(
    reader: impl Read + Send + 'static,
) -> io::Result<mpsc::Receiver<io::Result<Option<SpiceControl>>>> {
    let (sender, receiver) = mpsc::sync_channel(32);
    thread::Builder::new()
        .name("spice-stdin".into())
        .spawn(move || {
            let mut reader = reader;
            loop {
                let next = read_command(&mut reader);
                let done = !matches!(next, Ok(Some(_)));
                if sender.send(next).is_err() || done {
                    break;
                }
            }
        })?;
    Ok(receiver)
}

fn read_command(reader: &mut impl Read) -> io::Result<Option<SpiceControl>> {
    let mut header = [0u8; 5];
    loop {
        match reader.read(&mut header[..1]) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    reader.read_exact(&mut header[1..])?;
    let size = u32::from_le_bytes(header[1..].try_into().unwrap()) as usize;
    // Reject wrong-direction pixel packets before reading/allocating a body.
    if header[0] != PacketType::Control as u8 || size > CONTROL_PAYLOAD_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid SPICE command header",
        ));
    }
    let mut payload = Zeroizing::new(vec![0; size]);
    reader.read_exact(&mut payload)?;
    let command: SpiceControl = serde_json::from_slice(&payload).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidData, "invalid SPICE command document")
    })?;
    command
        .validate()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid SPICE command"))?;
    Ok(Some(command))
}

#[cfg(test)]
mod tests {
    use crate::driver::pipe::{Outbox, read_command};
    use nyaterm_remote_desktop::spice::protocol::{SpiceControl, SpiceErrorKind};
    use std::io::{self, Write};
    use std::sync::{Arc, Mutex};

    struct CountingWriter(Arc<Mutex<usize>>);
    impl Write for CountingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            *self.0.lock().unwrap() += 1;
            Ok(())
        }
    }

    #[test]
    fn backpressured_final_stripe_cannot_acknowledge_before_its_fifo_pixel_packet() {
        use crate::driver::queue_frame;
        use crate::frame::selection::Selection;
        use nyaterm_remote_desktop::spice::display::{SpiceDisplayId, SpiceMonitor};
        use nyaterm_remote_desktop::spice::ipc::{decode_control, encode_frame};
        use nyaterm_remote_desktop::spice::protocol::SpicePresentationTarget;
        use nyaterm_remote_desktop::{PacketType, PixelFormat, RemoteFrameEvent};

        let frame = || RemoteFrameEvent::Bitmap {
            epoch: 3,
            full: true,
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            stride: 4,
            format: PixelFormat::Bgra8,
            pixels: vec![0, 0, 0, 255].into(),
        };
        let target = SpicePresentationTarget {
            monitor: SpiceMonitor {
                id: SpiceDisplayId {
                    channel: 0,
                    monitor: 0,
                },
                surface: 0,
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            epoch: 3,
        };
        let outbox = Outbox::default();
        for _ in 0..2 {
            outbox.send(encode_frame(0, frame()).unwrap()).unwrap();
        }
        let mut selection = Selection::default();
        selection.select(9, Some(target.clone()));
        let (ticket, _) = selection.prepare(4).unwrap().unwrap();
        assert_eq!(
            queue_frame(&outbox, 0, frame(), Some(ticket), |_| {
                panic!("a rejected packet must not acknowledge scanout");
            }),
            Err(SpiceErrorKind::ResourceLimit)
        );
        assert!(selection.prepare(4).unwrap().is_none());
        // Model a writer completing one earlier packet while the final stripe
        // remains outstanding. Retrying must preserve its ticket and ordering.
        {
            let mut queue = outbox.queue.lock().unwrap();
            let completed = queue.packets.pop_front().unwrap();
            queue.bytes -= completed.encoded_len().unwrap();
            queue.frames -= 1;
        }
        queue_frame(&outbox, 0, frame(), Some(ticket), |ticket| {
            let (generation, target) = selection.queued(ticket.unwrap()).unwrap();
            outbox
                .control(SpiceControl::PresentationTargetReady {
                    generation,
                    target: Some(target),
                })
                .unwrap();
        })
        .unwrap();
        let queue = outbox.queue.lock().unwrap();
        assert_eq!(queue.packets.len(), 3);
        assert_eq!(queue.packets[1].packet_type, PacketType::Frame);
        assert_eq!(
            decode_control(&queue.packets[2]).unwrap(),
            SpiceControl::PresentationTargetReady {
                generation: 9,
                target: Some(target),
            }
        );
    }

    #[test]
    fn pixel_packet_is_rejected_without_reading_its_body() {
        let mut header = &[2, 0, 0, 0, 10][..];
        assert!(read_command(&mut header).is_err());
        assert!(header.is_empty());
        assert!(read_command(&mut &[1, 0][..]).is_err());
        assert!(read_command(&mut &[][..]).unwrap().is_none());
    }

    #[test]
    fn slow_consumer_has_a_bounded_control_queue() {
        let outbox = Outbox::default();
        for sequence in 0..128 {
            outbox.control(SpiceControl::Pong { sequence }).unwrap();
        }
        assert_eq!(
            outbox.control(SpiceControl::Pong { sequence: 129 }),
            Err(SpiceErrorKind::ResourceLimit)
        );
        assert!(!outbox.can_frame());
    }

    #[test]
    fn writer_flushes_control_packets_in_bounded_batches() {
        let outbox = Outbox::default();
        for sequence in 0..17 {
            outbox.control(SpiceControl::Pong { sequence }).unwrap();
        }
        outbox.queue.lock().unwrap().closed = true;
        let flushes = Arc::new(Mutex::new(0));
        outbox.write(CountingWriter(flushes.clone()));
        assert_eq!(*flushes.lock().unwrap(), 2);
    }
}
