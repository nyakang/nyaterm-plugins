//! Bounded MTP helper messages. Object IDs are opaque and valid only in one session.
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{self, Read, Write};

pub const MTP_PROTOCOL_VERSION: u32 = 1;
pub const MAX_PACKET_BYTES: usize = 1024 * 1024;
pub const CHUNK_BYTES: usize = 64 * 1024;
pub const MAX_ENTRIES: usize = 100_000;
pub const MAX_ID_BYTES: usize = 4096;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Device {
    pub id: String,
    pub name: String,
}
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct ObjectId {
    pub storage: String,
    pub object: String,
}
impl ObjectId {
    pub fn valid(&self) -> bool {
        [&self.storage, &self.object]
            .into_iter()
            .all(|s| !s.is_empty() && s.len() <= MAX_ID_BYTES && !s.contains('\0'))
    }
}
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Entry {
    pub id: ObjectId,
    pub name: String,
    pub directory: bool,
    pub size: Option<u64>,
    pub modified: Option<u64>,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, thiserror::Error)]
pub enum ErrorCode {
    #[error("MTP device unavailable, locked, or occupied by another application")]
    DeviceUnavailable,
    #[error("MTP object no longer exists")]
    NotFound,
    #[error("MTP destination already exists")]
    AlreadyExists,
    #[error("MTP operation is unsupported")]
    Unsupported,
    #[error("MTP transfer failed; an incomplete object may remain")]
    TransferFailed,
    #[error("Invalid MTP request or response")]
    InvalidData,
    #[error("MTP resource limit exceeded")]
    LimitExceeded,
    #[error("MTP helper failed")]
    Fatal,
}
#[derive(Serialize, Deserialize)]
pub enum Request {
    Hello {
        version: u32,
    },
    Discover,
    Open {
        device: String,
    },
    List {
        parent: Option<ObjectId>,
    },
    Stat {
        id: ObjectId,
    },
    CreateDirectory {
        parent: ObjectId,
        name: String,
    },
    Download {
        id: ObjectId,
    },
    Upload {
        parent: ObjectId,
        name: String,
        size: u64,
    },
    Data(Vec<u8>),
    Finish,
    Cancel,
    Close,
}
#[derive(Serialize, Deserialize)]
pub enum Response {
    Hello { version: u32 },
    Device(Device),
    Entry(Entry),
    Ready,
    Data(Vec<u8>),
    Done,
    Error(ErrorCode),
}
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_ID_BYTES
        && name != "."
        && name != ".."
        && !name
            .chars()
            .any(|c| c.is_control() || c == '/' || c == '\\')
}
pub fn read<T: DeserializeOwned>(reader: &mut impl Read) -> io::Result<T> {
    let mut header = [0; 4];
    reader.read_exact(&mut header)?;
    let size = u32::from_le_bytes(header) as usize;
    if size == 0 || size > MAX_PACKET_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; size];
    reader.read_exact(&mut bytes)?;
    serde_json::from_slice(&bytes).map_err(|_| io::ErrorKind::InvalidData.into())
}
pub fn write<T: Serialize>(writer: &mut impl Write, value: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(|_| io::ErrorKind::InvalidData)?;
    if bytes.is_empty() || bytes.len() > MAX_PACKET_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    writer.write_all(&(bytes.len() as u32).to_le_bytes())?;
    writer.write_all(&bytes)?;
    writer.flush()
}
#[cfg(test)]
mod tests {
    use crate::mtp::{self, CHUNK_BYTES, MAX_PACKET_BYTES, Request};
    #[test]
    fn rejects_oversized_frame_before_reading_payload() {
        let header = ((MAX_PACKET_BYTES + 1) as u32).to_le_bytes();
        assert!(mtp::read::<Request>(&mut header.as_slice()).is_err());
    }
    #[test]
    fn large_file_size_and_full_chunk_round_trip() {
        let mut data = Vec::new();
        mtp::write(
            &mut data,
            &Request::Upload {
                parent: mtp::ObjectId {
                    storage: "s".into(),
                    object: "o".into(),
                },
                name: "video".into(),
                size: 9_u64 << 30,
            },
        )
        .unwrap();
        assert!(
            matches!(mtp::read::<Request>(&mut data.as_slice()).unwrap(), Request::Upload { size, .. } if size == 9_u64 << 30)
        );
        data.clear();
        mtp::write(&mut data, &Request::Data(vec![255; CHUNK_BYTES])).unwrap();
        assert!(
            matches!(mtp::read::<Request>(&mut data.as_slice()).unwrap(), Request::Data(bytes) if bytes.len() == CHUNK_BYTES)
        );
    }
    #[test]
    fn rejects_path_components() {
        for name in ["", ".", "..", "a/b", "a\\b", "a\0b"] {
            assert!(!mtp::valid_name(name));
        }
        assert!(mtp::valid_name("照片.jpg"));
    }
}
