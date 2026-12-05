//! WPD owns USB protocol/driver handling. All COM objects stay on this helper thread.
use crate::backend::{Backend, Result};
use nyaterm_native_protocol::mtp::{CHUNK_BYTES, Device, Entry, ErrorCode, MAX_ENTRIES, ObjectId};
use std::io::{Read, Write};
use windows::Win32::Devices::PortableDevices::{
    IPortableDevice, IPortableDeviceContent, IPortableDeviceDataStream, IPortableDeviceManager,
    IPortableDeviceValues, PortableDeviceFTM, PortableDeviceManager, PortableDeviceValues,
    WPD_CLIENT_NAME, WPD_CONTENT_TYPE_FOLDER, WPD_CONTENT_TYPE_FUNCTIONAL_OBJECT,
    WPD_CONTENT_TYPE_GENERIC_FILE, WPD_FUNCTIONAL_CATEGORY_STORAGE, WPD_FUNCTIONAL_OBJECT_CATEGORY,
    WPD_OBJECT_CONTAINER_FUNCTIONAL_OBJECT_ID, WPD_OBJECT_CONTENT_TYPE, WPD_OBJECT_NAME,
    WPD_OBJECT_ORIGINAL_FILE_NAME, WPD_OBJECT_PARENT_ID, WPD_OBJECT_SIZE, WPD_RESOURCE_DEFAULT,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize, STGC_DEFAULT, STGM_READ,
};
use windows::core::{HSTRING, Interface, PWSTR, w};

fn checked<T>(value: windows::core::Result<T>) -> Result<T> {
    value.map_err(|_| ErrorCode::DeviceUnavailable)
}
fn take_string(value: PWSTR) -> Result<String> {
    if value.is_null() {
        return Err(ErrorCode::InvalidData);
    }
    let result = unsafe { value.to_string() }.map_err(|_| ErrorCode::InvalidData);
    unsafe {
        CoTaskMemFree(Some(value.0.cast()));
    }
    result.and_then(|s| {
        if s.len() <= 4096 {
            Ok(s)
        } else {
            Err(ErrorCode::LimitExceeded)
        }
    })
}
pub struct Platform {
    device: Option<IPortableDevice>,
}
impl Platform {
    pub fn new() -> Result<Self> {
        checked(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok() })?;
        Ok(Self { device: None })
    }
    fn content(&self) -> Result<IPortableDeviceContent> {
        checked(unsafe {
            self.device
                .as_ref()
                .ok_or(ErrorCode::DeviceUnavailable)?
                .Content()
        })
    }
    fn values(&self, object: &str) -> Result<IPortableDeviceValues> {
        let content = self.content()?;
        let properties = checked(unsafe { content.Properties() })?;
        checked(unsafe { properties.GetValues(&HSTRING::from(object), None) })
    }
    fn metadata(&self, object: &str, storage: Option<&str>) -> Result<Entry> {
        let values = self.values(object)?;
        let name = take_string(checked(unsafe {
            values
                .GetStringValue(&WPD_OBJECT_ORIGINAL_FILE_NAME)
                .or_else(|_| values.GetStringValue(&WPD_OBJECT_NAME))
        })?)?;
        let kind = checked(unsafe { values.GetGuidValue(&WPD_OBJECT_CONTENT_TYPE) })?;
        let is_storage = kind == WPD_CONTENT_TYPE_FUNCTIONAL_OBJECT
            && unsafe { values.GetGuidValue(&WPD_FUNCTIONAL_OBJECT_CATEGORY) }
                .is_ok_and(|g| g == WPD_FUNCTIONAL_CATEGORY_STORAGE);
        let actual_storage = if is_storage {
            object.to_string()
        } else {
            take_string(checked(unsafe {
                values.GetStringValue(&WPD_OBJECT_CONTAINER_FUNCTIONAL_OBJECT_ID)
            })?)?
        };
        if storage.is_some_and(|s| s != actual_storage) {
            return Err(ErrorCode::InvalidData);
        }
        Ok(Entry {
            id: ObjectId {
                storage: actual_storage,
                object: object.into(),
            },
            name,
            directory: is_storage || kind == WPD_CONTENT_TYPE_FOLDER,
            size: unsafe { values.GetUnsignedLargeIntegerValue(&WPD_OBJECT_SIZE) }.ok(),
            modified: None,
        })
    }
    fn new_values(
        parent: &ObjectId,
        name: &str,
        size: Option<u64>,
    ) -> Result<IPortableDeviceValues> {
        let values: IPortableDeviceValues = checked(unsafe {
            CoCreateInstance(&PortableDeviceValues, None, CLSCTX_INPROC_SERVER)
        })?;
        unsafe {
            checked(values.SetStringValue(&WPD_OBJECT_PARENT_ID, &HSTRING::from(&parent.object)))?;
            checked(values.SetStringValue(&WPD_OBJECT_NAME, &HSTRING::from(name)))?;
            checked(values.SetStringValue(&WPD_OBJECT_ORIGINAL_FILE_NAME, &HSTRING::from(name)))?;
            checked(values.SetGuidValue(
                &WPD_OBJECT_CONTENT_TYPE,
                &if size.is_some() {
                    WPD_CONTENT_TYPE_GENERIC_FILE
                } else {
                    WPD_CONTENT_TYPE_FOLDER
                },
            ))?;
            if let Some(size) = size {
                checked(values.SetUnsignedLargeIntegerValue(&WPD_OBJECT_SIZE, size))?;
            }
        }
        Ok(values)
    }
}
impl Drop for Platform {
    fn drop(&mut self) {
        if let Some(device) = self.device.take() {
            let _ = unsafe { device.Close() };
            drop(device);
        }
        unsafe {
            CoUninitialize();
        }
    }
}
impl Backend for Platform {
    fn discover(&mut self) -> Result<Vec<Device>> {
        let manager: IPortableDeviceManager = checked(unsafe {
            CoCreateInstance(&PortableDeviceManager, None, CLSCTX_INPROC_SERVER)
        })?;
        let mut count = 0;
        checked(unsafe { manager.GetDevices(std::ptr::null_mut(), &mut count) })?;
        if count > 256 {
            return Err(ErrorCode::LimitExceeded);
        }
        let mut ids = vec![PWSTR::null(); count as usize];
        checked(unsafe { manager.GetDevices(ids.as_mut_ptr(), &mut count) })?;
        let mut devices = Vec::new();
        for value in ids {
            if value.is_null() {
                continue;
            }
            let id = take_string(value)?;
            if !id.to_ascii_uppercase().contains("USB") {
                continue;
            }
            let mut length = 0;
            checked(unsafe {
                manager.GetDeviceFriendlyName(&HSTRING::from(&id), PWSTR::null(), &mut length)
            })?;
            if length > 4096 {
                return Err(ErrorCode::LimitExceeded);
            }
            let mut name = vec![0; length as usize];
            checked(unsafe {
                manager.GetDeviceFriendlyName(
                    &HSTRING::from(&id),
                    PWSTR(name.as_mut_ptr()),
                    &mut length,
                )
            })?;
            let name = String::from_utf16_lossy(
                &name[..name.iter().position(|c| *c == 0).unwrap_or(name.len())],
            );
            devices.push(Device { id, name });
        }
        Ok(devices)
    }
    fn open(&mut self, id: &str) -> Result<()> {
        if self.device.is_some() || !self.discover()?.iter().any(|d| d.id == id) {
            return Err(ErrorCode::DeviceUnavailable);
        }
        let device: IPortableDevice =
            checked(unsafe { CoCreateInstance(&PortableDeviceFTM, None, CLSCTX_INPROC_SERVER) })?;
        let client: IPortableDeviceValues = checked(unsafe {
            CoCreateInstance(&PortableDeviceValues, None, CLSCTX_INPROC_SERVER)
        })?;
        checked(unsafe { client.SetStringValue(&WPD_CLIENT_NAME, w!("NyaTerm")) })?;
        checked(unsafe { device.Open(&HSTRING::from(id), &client) })?;
        self.device = Some(device);
        Ok(())
    }
    fn list(&mut self, parent: Option<&ObjectId>) -> Result<Vec<Entry>> {
        let content = self.content()?;
        let enumerator = checked(unsafe {
            content.EnumObjects(
                0,
                &HSTRING::from(parent.map_or("DEVICE", |p| &p.object)),
                None,
            )
        })?;
        let mut entries = Vec::new();
        loop {
            let mut ids = [PWSTR::null()];
            let mut count = 0;
            checked(unsafe { enumerator.Next(&mut ids, &mut count).ok() })?;
            if count == 0 {
                break;
            }
            let object = take_string(ids[0])?;
            if parent.is_none() {
                let values = self.values(&object)?;
                if !unsafe { values.GetGuidValue(&WPD_FUNCTIONAL_OBJECT_CATEGORY) }
                    .is_ok_and(|g| g == WPD_FUNCTIONAL_CATEGORY_STORAGE)
                {
                    continue;
                }
            }
            entries.push(self.metadata(&object, parent.map(|p| p.storage.as_str()))?);
            if entries.len() > MAX_ENTRIES {
                return Err(ErrorCode::LimitExceeded);
            }
        }
        if parent.is_none() && entries.is_empty() {
            return Err(ErrorCode::DeviceUnavailable);
        }
        Ok(entries)
    }
    fn stat(&mut self, id: &ObjectId) -> Result<Entry> {
        self.metadata(&id.object, Some(&id.storage))
    }
    fn mkdir(&mut self, parent: &ObjectId, name: &str) -> Result<Entry> {
        let values = Self::new_values(parent, name, None)?;
        let mut object = PWSTR::null();
        checked(unsafe {
            self.content()?
                .CreateObjectWithPropertiesOnly(&values, &mut object)
        })?;
        self.metadata(&take_string(object)?, Some(&parent.storage))
    }
    fn download(&mut self, id: &ObjectId, output: &mut dyn Write) -> Result<()> {
        self.stat(id)?;
        let resources = checked(unsafe { self.content()?.Transfer() })?;
        let mut stream = None;
        let mut optimal = 0;
        checked(unsafe {
            resources.GetStream(
                &HSTRING::from(&id.object),
                &WPD_RESOURCE_DEFAULT,
                STGM_READ.0,
                &mut optimal,
                &mut stream,
            )
        })?;
        let stream = stream.ok_or(ErrorCode::TransferFailed)?;
        let mut buffer = vec![0; CHUNK_BYTES];
        loop {
            let mut read = 0;
            checked(unsafe {
                stream
                    .Read(
                        buffer.as_mut_ptr().cast(),
                        buffer.len() as u32,
                        Some(&mut read),
                    )
                    .ok()
            })?;
            if read == 0 {
                break;
            }
            if read as usize > buffer.len() {
                return Err(ErrorCode::InvalidData);
            }
            output
                .write_all(&buffer[..read as usize])
                .map_err(|_| ErrorCode::TransferFailed)?;
        }
        Ok(())
    }
    fn upload(
        &mut self,
        parent: &ObjectId,
        name: &str,
        size: u64,
        input: &mut dyn Read,
    ) -> Result<Entry> {
        let values = Self::new_values(parent, name, Some(size))?;
        let content = self.content()?;
        let mut stream = None;
        let mut optimal = 0;
        let mut cookie = PWSTR::null();
        checked(unsafe {
            content.CreateObjectWithPropertiesAndData(
                &values,
                &mut stream,
                &mut optimal,
                &mut cookie,
            )
        })?;
        if !cookie.is_null() {
            unsafe {
                CoTaskMemFree(Some(cookie.0.cast()));
            }
        }
        let stream = stream.ok_or(ErrorCode::TransferFailed)?;
        let result = (|| {
            let mut buffer = vec![0; CHUNK_BYTES];
            let mut remaining = size;
            while remaining != 0 {
                let count = (remaining.min(buffer.len() as u64)) as usize;
                input
                    .read_exact(&mut buffer[..count])
                    .map_err(|_| ErrorCode::TransferFailed)?;
                let mut written = 0;
                checked(unsafe {
                    stream
                        .Write(buffer.as_ptr().cast(), count as u32, Some(&mut written))
                        .ok()
                })?;
                if written as usize != count {
                    return Err(ErrorCode::TransferFailed);
                }
                remaining -= written as u64;
            }
            checked(unsafe { stream.Commit(STGC_DEFAULT) })?;
            let data: IPortableDeviceDataStream = checked(stream.cast())?;
            let object = take_string(checked(unsafe { data.GetObjectID() })?)?;
            self.metadata(&object, Some(&parent.storage))
        })();
        if result.is_err() {
            let _ = unsafe { stream.Revert() };
        }
        result
    }
}
