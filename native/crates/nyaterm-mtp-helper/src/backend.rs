use nyaterm_native_protocol::mtp::{Device, Entry, ErrorCode, ObjectId};
use std::io::{Read, Write};
pub type Result<T> = std::result::Result<T, ErrorCode>;
pub trait Backend {
    fn discover(&mut self) -> Result<Vec<Device>>;
    fn open(&mut self, id: &str) -> Result<()>;
    fn list(&mut self, parent: Option<&ObjectId>) -> Result<Vec<Entry>>;
    fn stat(&mut self, id: &ObjectId) -> Result<Entry>;
    fn mkdir(&mut self, parent: &ObjectId, name: &str) -> Result<Entry>;
    fn download(&mut self, id: &ObjectId, output: &mut dyn Write) -> Result<()>;
    fn upload(
        &mut self,
        parent: &ObjectId,
        name: &str,
        size: u64,
        input: &mut dyn Read,
    ) -> Result<Entry>;
}
