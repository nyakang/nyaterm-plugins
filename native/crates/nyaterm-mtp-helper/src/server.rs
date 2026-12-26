use crate::backend::{Backend, Result};
use nyaterm_native_protocol::mtp::{
    self, CHUNK_BYTES, Entry, ErrorCode, MAX_ENTRIES, MTP_PROTOCOL_VERSION, ObjectId, Request,
    Response,
};
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};

fn send(output: &mut impl Write, message: Response) -> Result<()> {
    mtp::write(output, &message).map_err(|_| ErrorCode::Fatal)
}
fn receive(input: &mut impl Read) -> Result<Request> {
    mtp::read(input).map_err(|_| ErrorCode::InvalidData)
}
fn id(id: &ObjectId) -> Result<()> {
    if id.valid() {
        Ok(())
    } else {
        Err(ErrorCode::InvalidData)
    }
}
fn destination(backend: &mut impl Backend, parent: &ObjectId, name: &str) -> Result<()> {
    id(parent)?;
    if !mtp::valid_name(name) {
        return Err(ErrorCode::InvalidData);
    }
    if !backend.stat(parent)?.directory {
        return Err(ErrorCode::InvalidData);
    }
    if backend.list(Some(parent))?.iter().any(|e| e.name == name) {
        return Err(ErrorCode::AlreadyExists);
    }
    Ok(())
}
fn entries(output: &mut impl Write, entries: Vec<Entry>) -> Result<()> {
    if entries.len() > MAX_ENTRIES {
        return Err(ErrorCode::LimitExceeded);
    }
    for entry in entries {
        id(&entry.id)?;
        send(output, Response::Entry(entry))?;
    }
    Ok(())
}
pub fn serve(
    backend: &mut impl Backend,
    input: &mut impl Read,
    output: &mut impl Write,
    cancelled: &AtomicBool,
) -> Result<()> {
    if !matches!(
        receive(input)?,
        Request::Hello {
            version: MTP_PROTOCOL_VERSION
        }
    ) {
        return Err(ErrorCode::InvalidData);
    }
    send(
        output,
        Response::Hello {
            version: MTP_PROTOCOL_VERSION,
        },
    )?;
    let mut opened = false;
    loop {
        let request = match mtp::read(input) {
            Ok(request) => request,
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(_) => return Err(ErrorCode::InvalidData),
        };
        if matches!(request, Request::Close | Request::Cancel) {
            send(output, Response::Done)?;
            return Ok(());
        }
        let result = (|| {
            match request {
                Request::Discover if !opened => {
                    for device in backend.discover()? {
                        send(output, Response::Device(device))?;
                    }
                }
                Request::Open { device }
                    if !opened && device.len() <= mtp::MAX_ID_BYTES && !device.contains('\0') =>
                {
                    backend.open(&device)?;
                    opened = true;
                }
                Request::List { parent } if opened => {
                    if let Some(parent) = &parent {
                        id(parent)?;
                    }
                    entries(output, backend.list(parent.as_ref())?)?;
                }
                Request::Stat { id: object } if opened => {
                    id(&object)?;
                    send(output, Response::Entry(backend.stat(&object)?))?;
                }
                Request::CreateDirectory { parent, name } if opened => {
                    destination(backend, &parent, &name)?;
                    send(output, Response::Entry(backend.mkdir(&parent, &name)?))?;
                }
                Request::Download { id: object } if opened => {
                    id(&object)?;
                    let metadata = backend.stat(&object)?;
                    if metadata.directory {
                        return Err(ErrorCode::Unsupported);
                    }
                    send(output, Response::Entry(metadata))?;
                    backend.download(&object, &mut Download { output, cancelled })?;
                }
                Request::Upload { parent, name, size } if opened => {
                    destination(backend, &parent, &name)?;
                    send(output, Response::Ready)?;
                    let mut stream = Upload {
                        input,
                        output,
                        buffer: Vec::new(),
                        offset: 0,
                        remaining: size,
                    };
                    let entry = backend.upload(&parent, &name, size, &mut stream)?;
                    if stream.remaining != 0 || stream.offset != stream.buffer.len() {
                        return Err(ErrorCode::TransferFailed);
                    }
                    if !matches!(receive(input)?, Request::Finish) {
                        return Err(ErrorCode::InvalidData);
                    }
                    send(output, Response::Entry(entry))?;
                }
                _ => return Err(ErrorCode::InvalidData),
            }
            send(output, Response::Done)
        })();
        if let Err(error) = result {
            send(output, Response::Error(error))?;
            // A failed transfer can leave payload packets pending; never reuse its stream.
            return Ok(());
        }
    }
}
struct Download<'a, W> {
    output: &'a mut W,
    cancelled: &'a AtomicBool,
}
fn transfer_cancelled() -> io::Error {
    // `Read::read_exact` and `Write::write_all` are required to retry
    // `Interrupted`. Cancellation must escape those helpers immediately.
    io::Error::new(io::ErrorKind::ConnectionAborted, "MTP transfer cancelled")
}
impl<W: Write> Write for Download<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        for chunk in bytes.chunks(CHUNK_BYTES) {
            if self.cancelled.load(Ordering::Acquire) {
                return Err(transfer_cancelled());
            }
            mtp::write(self.output, &Response::Data(chunk.to_vec()))?;
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}
struct Upload<'a, R, W> {
    input: &'a mut R,
    output: &'a mut W,
    buffer: Vec<u8>,
    offset: usize,
    remaining: u64,
}
impl<R: Read, W: Write> Read for Upload<'_, R, W> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 || buffer.is_empty() {
            return Ok(0);
        }
        if self.offset == self.buffer.len() {
            match mtp::read(self.input)? {
                Request::Data(bytes)
                    if !bytes.is_empty()
                        && bytes.len() <= CHUNK_BYTES
                        && bytes.len() as u64 <= self.remaining =>
                {
                    self.buffer = bytes;
                    self.offset = 0;
                    mtp::write(self.output, &Response::Ready)?;
                }
                Request::Cancel => return Err(transfer_cancelled()),
                _ => return Err(io::ErrorKind::InvalidData.into()),
            }
        }
        let n = buffer.len().min(self.buffer.len() - self.offset);
        buffer[..n].copy_from_slice(&self.buffer[self.offset..self.offset + n]);
        self.offset += n;
        self.remaining -= n as u64;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use crate::backend::{Backend, Result};
    use crate::server::serve;
    use nyaterm_native_protocol::mtp::{
        self, Device, Entry, ErrorCode, MTP_PROTOCOL_VERSION, ObjectId, Request, Response,
    };
    use std::io::{Cursor, Read, Write};
    use std::sync::atomic::AtomicBool;
    struct Fake {
        uploaded: Vec<u8>,
        writes: usize,
    }
    fn object() -> ObjectId {
        ObjectId {
            storage: "storage".into(),
            object: "folder".into(),
        }
    }
    fn entry(name: &str, directory: bool) -> Entry {
        Entry {
            id: object(),
            name: name.into(),
            directory,
            size: (!directory).then_some(3),
            modified: None,
        }
    }
    impl Backend for Fake {
        fn discover(&mut self) -> Result<Vec<Device>> {
            Ok(vec![Device {
                id: "fixture".into(),
                name: "Fixture".into(),
            }])
        }
        fn open(&mut self, _: &str) -> Result<()> {
            Ok(())
        }
        fn list(&mut self, _: Option<&ObjectId>) -> Result<Vec<Entry>> {
            Ok(vec![entry("existing", false)])
        }
        fn stat(&mut self, _: &ObjectId) -> Result<Entry> {
            Ok(entry("folder", true))
        }
        fn mkdir(&mut self, _: &ObjectId, name: &str) -> Result<Entry> {
            self.writes += 1;
            Ok(entry(name, true))
        }
        fn download(&mut self, _: &ObjectId, output: &mut dyn Write) -> Result<()> {
            output
                .write_all(b"abc")
                .map_err(|_| ErrorCode::TransferFailed)
        }
        fn upload(
            &mut self,
            _: &ObjectId,
            name: &str,
            size: u64,
            input: &mut dyn Read,
        ) -> Result<Entry> {
            self.writes += 1;
            self.uploaded.resize(size as usize, 0);
            input
                .read_exact(&mut self.uploaded)
                .map_err(|_| ErrorCode::TransferFailed)?;
            Ok(entry(name, false))
        }
    }
    fn run(requests: Vec<Request>) -> (Fake, Vec<Response>) {
        let mut input = Vec::new();
        for request in [
            Request::Hello {
                version: MTP_PROTOCOL_VERSION,
            },
            Request::Open {
                device: "fixture".into(),
            },
        ]
        .into_iter()
        .chain(requests)
        {
            mtp::write(&mut input, &request).unwrap();
        }
        let mut backend = Fake {
            uploaded: Vec::new(),
            writes: 0,
        };
        let mut output = Vec::new();
        serve(
            &mut backend,
            &mut Cursor::new(input),
            &mut output,
            &std::sync::atomic::AtomicBool::new(false),
        )
        .unwrap();
        let mut reader = Cursor::new(output);
        let mut responses = Vec::new();
        while let Ok(response) = mtp::read(&mut reader) {
            responses.push(response);
        }
        (backend, responses)
    }
    #[test]
    fn upload_stream_obeys_length_and_chunk_acknowledgements() {
        let (backend, responses) = run(vec![
            Request::Upload {
                parent: object(),
                name: "new".into(),
                size: 3,
            },
            Request::Data(b"abc".to_vec()),
            Request::Finish,
            Request::Close,
        ]);
        assert_eq!(backend.uploaded, b"abc");
        assert_eq!(
            responses
                .iter()
                .filter(|r| matches!(r, Response::Ready))
                .count(),
            2
        );
        assert!(matches!(responses.last(), Some(Response::Done)));
    }
    #[test]
    fn existing_object_is_never_overwritten() {
        let (backend, responses) = run(vec![Request::Upload {
            parent: object(),
            name: "existing".into(),
            size: 3,
        }]);
        assert_eq!(backend.writes, 0);
        assert!(matches!(
            responses.last(),
            Some(Response::Error(ErrorCode::AlreadyExists))
        ));
    }
    #[test]
    fn invalid_name_is_rejected_before_a_device_write() {
        let (backend, responses) = run(vec![Request::CreateDirectory {
            parent: object(),
            name: "../escape".into(),
        }]);
        assert_eq!(backend.writes, 0);
        assert!(matches!(
            responses.last(),
            Some(Response::Error(ErrorCode::InvalidData))
        ));
    }
    #[test]
    fn oversized_upload_chunk_fails_without_accepting_a_second_request() {
        let (_, responses) = run(vec![
            Request::Upload {
                parent: object(),
                name: "new".into(),
                size: 3,
            },
            Request::Data(vec![1; 4]),
            Request::CreateDirectory {
                parent: object(),
                name: "later".into(),
            },
        ]);
        assert!(matches!(
            responses.last(),
            Some(Response::Error(ErrorCode::TransferFailed))
        ));
    }
    #[test]
    fn cancel_reaches_the_upload_reader() {
        let (_, responses) = run(vec![
            Request::Upload {
                parent: object(),
                name: "new".into(),
                size: 3,
            },
            Request::Cancel,
        ]);
        assert!(matches!(
            responses.last(),
            Some(Response::Error(ErrorCode::TransferFailed))
        ));
    }

    #[test]
    fn cancellation_is_not_retried_by_write_all() {
        let cancelled = AtomicBool::new(true);
        let mut download = super::Download {
            output: &mut Vec::new(),
            cancelled: &cancelled,
        };
        let error = download.write_all(b"payload").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionAborted);
    }

    #[test]
    fn cancellation_is_not_retried_by_read_exact() {
        let mut input = Vec::new();
        mtp::write(&mut input, &Request::Cancel).unwrap();
        let mut upload = super::Upload {
            input: &mut Cursor::new(input),
            output: &mut Vec::new(),
            buffer: Vec::new(),
            offset: 0,
            remaining: 1,
        };
        let error = upload.read_exact(&mut [0u8; 1]).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionAborted);
    }
}
