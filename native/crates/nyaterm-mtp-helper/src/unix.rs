use crate::backend::{Backend, Result};
use nyaterm_native_protocol::mtp::{Device, Entry, ErrorCode, MAX_ENTRIES, ObjectId};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io::{Read, Write};
use std::ptr;

type EntryCallback =
    unsafe extern "C" fn(*mut c_void, u32, u32, *const c_char, c_int, u64, u64) -> c_int;
type DataCallback = unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *mut u8, *mut u32) -> u16;
unsafe extern "C" {
    fn nya_mtp_init();
    fn nya_mtp_discover(
        ctx: *mut c_void,
        callback: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int,
    ) -> c_int;
    fn nya_mtp_open(id: *const c_char) -> *mut c_void;
    fn nya_mtp_close(device: *mut c_void);
    fn nya_mtp_list(
        device: *mut c_void,
        storage: u32,
        parent: u32,
        ctx: *mut c_void,
        callback: EntryCallback,
    ) -> c_int;
    fn nya_mtp_stat(
        device: *mut c_void,
        storage: u32,
        object: u32,
        ctx: *mut c_void,
        callback: EntryCallback,
    ) -> c_int;
    fn nya_mtp_mkdir(
        device: *mut c_void,
        storage: u32,
        parent: u32,
        name: *const c_char,
        ctx: *mut c_void,
        callback: EntryCallback,
    ) -> c_int;
    fn nya_mtp_download(
        device: *mut c_void,
        object: u32,
        ctx: *mut c_void,
        callback: DataCallback,
    ) -> c_int;
    fn nya_mtp_upload(
        device: *mut c_void,
        storage: u32,
        parent: u32,
        name: *const c_char,
        size: u64,
        ctx: *mut c_void,
        callback: DataCallback,
        entries: *mut c_void,
        emit: EntryCallback,
    ) -> c_int;
}
pub struct Platform {
    device: *mut c_void,
}
impl Platform {
    pub fn new() -> Result<Self> {
        unsafe {
            nya_mtp_init();
        }
        Ok(Self {
            device: ptr::null_mut(),
        })
    }
    fn ready(&self) -> Result<()> {
        if self.device.is_null() {
            Err(ErrorCode::DeviceUnavailable)
        } else {
            Ok(())
        }
    }
}
impl Drop for Platform {
    fn drop(&mut self) {
        unsafe {
            nya_mtp_close(self.device);
        }
    }
}
fn ids(id: &ObjectId) -> Result<(u32, u32)> {
    Ok((
        id.storage.parse().map_err(|_| ErrorCode::InvalidData)?,
        id.object.parse().map_err(|_| ErrorCode::InvalidData)?,
    ))
}
fn string(s: &str) -> Result<CString> {
    CString::new(s).map_err(|_| ErrorCode::InvalidData)
}
fn checked(code: c_int) -> Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(ErrorCode::DeviceUnavailable)
    }
}
unsafe extern "C" fn device(ctx: *mut c_void, id: *const c_char, name: *const c_char) -> c_int {
    let devices = unsafe { &mut *ctx.cast::<Vec<Device>>() };
    let id = unsafe { CStr::from_ptr(id) }.to_string_lossy().into_owned();
    let name = unsafe { CStr::from_ptr(name) }
        .to_string_lossy()
        .into_owned();
    if id.len() > 4096 || name.len() > 4096 || devices.len() >= 256 {
        return -1;
    }
    devices.push(Device { id, name });
    0
}
unsafe extern "C" fn entry(
    ctx: *mut c_void,
    storage: u32,
    object: u32,
    name: *const c_char,
    directory: c_int,
    size: u64,
    modified: u64,
) -> c_int {
    let entries = unsafe { &mut *ctx.cast::<Vec<Entry>>() };
    let name = unsafe { CStr::from_ptr(name) }
        .to_string_lossy()
        .into_owned();
    if name.len() > 4096 || entries.len() >= MAX_ENTRIES {
        return -1;
    }
    entries.push(Entry {
        id: ObjectId {
            storage: storage.to_string(),
            object: object.to_string(),
        },
        name,
        directory: directory != 0,
        size: (directory == 0).then_some(size),
        modified: (modified != 0).then_some(modified),
    });
    0
}
unsafe extern "C" fn put(
    _: *mut c_void,
    ctx: *mut c_void,
    count: u32,
    data: *mut u8,
    done: *mut u32,
) -> u16 {
    let output = unsafe { &mut *ctx.cast::<&mut dyn Write>() };
    let data = unsafe { std::slice::from_raw_parts(data, count as usize) };
    match output.write_all(data) {
        Ok(()) => {
            unsafe {
                *done = count;
            }
            0
        }
        Err(_) => 2,
    }
}
unsafe extern "C" fn get(
    _: *mut c_void,
    ctx: *mut c_void,
    count: u32,
    data: *mut u8,
    done: *mut u32,
) -> u16 {
    let input = unsafe { &mut *ctx.cast::<&mut dyn Read>() };
    let data = unsafe { std::slice::from_raw_parts_mut(data, count as usize) };
    match input.read(data) {
        Ok(n) => {
            unsafe {
                *done = n as u32;
            }
            0
        }
        Err(_) => 2,
    }
}
impl Backend for Platform {
    fn discover(&mut self) -> Result<Vec<Device>> {
        let mut found: Vec<Device> = Vec::new();
        let code = unsafe { nya_mtp_discover((&mut found as *mut Vec<Device>).cast(), device) };
        if found.is_empty() {
            checked(code)?;
        }
        Ok(found)
    }
    fn open(&mut self, id: &str) -> Result<()> {
        if !self.device.is_null() {
            return Err(ErrorCode::InvalidData);
        }
        self.device = unsafe { nya_mtp_open(string(id)?.as_ptr()) };
        self.ready()
    }
    fn list(&mut self, parent: Option<&ObjectId>) -> Result<Vec<Entry>> {
        self.ready()?;
        let (storage, object) = parent.map(ids).transpose()?.unwrap_or((0, 0));
        let mut entries: Vec<Entry> = Vec::new();
        checked(unsafe {
            nya_mtp_list(
                self.device,
                storage,
                object,
                (&mut entries as *mut Vec<Entry>).cast(),
                entry,
            )
        })?;
        Ok(entries)
    }
    fn stat(&mut self, id: &ObjectId) -> Result<Entry> {
        self.ready()?;
        let (storage, object) = ids(id)?;
        if object == 0 {
            return self
                .list(None)?
                .into_iter()
                .find(|e| e.id == *id)
                .ok_or(ErrorCode::NotFound);
        }
        let mut entries: Vec<Entry> = Vec::new();
        checked(unsafe {
            nya_mtp_stat(
                self.device,
                storage,
                object,
                (&mut entries as *mut Vec<Entry>).cast(),
                entry,
            )
        })
        .map_err(|_| ErrorCode::NotFound)?;
        entries.pop().ok_or(ErrorCode::NotFound)
    }
    fn mkdir(&mut self, parent: &ObjectId, name: &str) -> Result<Entry> {
        self.ready()?;
        let (storage, object) = ids(parent)?;
        let mut entries: Vec<Entry> = Vec::new();
        checked(unsafe {
            nya_mtp_mkdir(
                self.device,
                storage,
                object,
                string(name)?.as_ptr(),
                (&mut entries as *mut Vec<Entry>).cast(),
                entry,
            )
        })?;
        entries.pop().ok_or(ErrorCode::DeviceUnavailable)
    }
    fn download(&mut self, id: &ObjectId, mut output: &mut dyn Write) -> Result<()> {
        self.stat(id)?;
        checked(unsafe {
            nya_mtp_download(
                self.device,
                ids(id)?.1,
                (&mut output as *mut &mut dyn Write).cast(),
                put,
            )
        })
        .map_err(|_| ErrorCode::TransferFailed)
    }
    fn upload(
        &mut self,
        parent: &ObjectId,
        name: &str,
        size: u64,
        mut input: &mut dyn Read,
    ) -> Result<Entry> {
        self.ready()?;
        let (storage, object) = ids(parent)?;
        let mut entries: Vec<Entry> = Vec::new();
        checked(unsafe {
            nya_mtp_upload(
                self.device,
                storage,
                object,
                string(name)?.as_ptr(),
                size,
                (&mut input as *mut &mut dyn Read).cast(),
                get,
                (&mut entries as *mut Vec<Entry>).cast(),
                entry,
            )
        })
        .map_err(|_| ErrorCode::TransferFailed)?;
        entries.pop().ok_or(ErrorCode::TransferFailed)
    }
}
