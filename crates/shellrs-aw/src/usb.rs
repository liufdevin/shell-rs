use std::{
    collections::BTreeSet,
    mem::size_of,
    ptr::{null, null_mut},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    Devices::{
        DeviceAndDriverInstallation::{
            DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, HDEVINFO, SP_DEVICE_INTERFACE_DATA,
            SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA, SPDRP_LOCATION_PATHS,
            SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
            SetupDiGetDeviceInstanceIdW, SetupDiGetDeviceInterfaceDetailW,
            SetupDiGetDeviceRegistryPropertyW,
        },
        Usb::{
            GUID_DEVINTERFACE_USB_DEVICE, USB_INTERFACE_DESCRIPTOR, USBD_PIPE_TYPE,
            UsbdPipeTypeBulk, WINUSB_INTERFACE_HANDLE, WINUSB_PIPE_INFORMATION, WinUsb_Free,
            WinUsb_Initialize, WinUsb_QueryInterfaceSettings, WinUsb_QueryPipe, WinUsb_ReadPipe,
            WinUsb_WritePipe,
        },
    },
    Foundation::{
        CloseHandle, ERROR_IO_PENDING, ERROR_NO_MORE_ITEMS, GENERIC_READ, GENERIC_WRITE,
        GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Storage::FileSystem::{
        CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    },
    System::{
        IO::{CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED},
        Threading::{CreateEventW, ResetEvent, WaitForSingleObject},
    },
};

use crate::flash::{DeviceMode, Port, ProbeTarget, VerifyResp, Wire};

const VID: u16 = 0x1f3a;
const PID: u16 = 0xefe8;
const BULK_CHUNK: usize = 64 * 1024;
const USB_TIMEOUT: Duration = Duration::from_secs(15);
const USB_VERIFY_TIMEOUT: Duration = Duration::from_secs(30);
const USB_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const CANCEL_POLL_MS: u32 = 50;

/// Allwinner official USBDrv bulk OUT IOCTL:
/// `CTL_CODE(FILE_DEVICE_UNKNOWN, 0x0807, METHOD_OUT_DIRECT, FILE_ANY_ACCESS)`.
const IOCTL_AW_BULK_SEND: u32 = (0x0000_0022 << 16) | (0x0807 << 2) | 2;
/// Allwinner official USBDrv bulk IN IOCTL:
/// `CTL_CODE(FILE_DEVICE_UNKNOWN, 0x0808, METHOD_IN_DIRECT, FILE_ANY_ACCESS)`.
const IOCTL_AW_BULK_RECV: u32 = (0x0000_0022 << 16) | (0x0808 << 2) | 1;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn scan() -> Result<Vec<Port>, String> {
    Ok(interface_paths()?.into_keys().collect())
}

pub fn scan_targets() -> Result<Vec<(Port, String)>, String> {
    Ok(interface_paths()?
        .into_iter()
        .map(|(port, interface)| (port, interface.instance))
        .collect())
}

pub fn probe_targets() -> Result<Vec<ProbeTarget>, String> {
    let interfaces = interface_paths()?;
    let cancel = AtomicBool::new(false);
    let mut verified = Vec::new();
    let mut last_error = None;
    for (port, interface) in interfaces {
        match Device::open_verified_with_timeout(&port, &interface, USB_PROBE_TIMEOUT, &cancel) {
            Ok(device) => verified.push(ProbeTarget {
                port,
                instance: interface.instance,
                mode: device.device_mode().expect("verified device has a mode"),
            }),
            Err(error) => last_error = Some(error),
        }
    }
    if verified.is_empty()
        && let Some(error) = last_error
    {
        return Err(error);
    }
    Ok(verified)
}

#[derive(PartialEq, Eq)]
struct Interface {
    path: String,
    instance: String,
}

struct DeviceSet(HDEVINFO);

impl Drop for DeviceSet {
    fn drop(&mut self) {
        unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

struct EventHandle(HANDLE);

impl EventHandle {
    fn new() -> Result<Self, String> {
        let handle = unsafe { CreateEventW(null(), 1, 0, null()) };
        if handle.is_null() {
            return Err(last_error("create overlapped event"));
        }
        Ok(Self(handle))
    }
}

impl Drop for EventHandle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

fn interface_paths() -> Result<std::collections::BTreeMap<Port, Interface>, String> {
    let set: HDEVINFO = unsafe {
        SetupDiGetClassDevsW(
            &GUID_DEVINTERFACE_USB_DEVICE,
            null(),
            null_mut(),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
    };
    if set == -1 {
        return Err(format!("SetupDiGetClassDevsW failed: {}", unsafe {
            GetLastError()
        }));
    }
    let _guard = DeviceSet(set);
    let mut result = std::collections::BTreeMap::new();
    let mut index = 0u32;
    loop {
        let mut interface: SP_DEVICE_INTERFACE_DATA = unsafe { std::mem::zeroed() };
        interface.cbSize = size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;
        let ok = unsafe {
            SetupDiEnumDeviceInterfaces(
                set,
                null(),
                &GUID_DEVINTERFACE_USB_DEVICE,
                index,
                &mut interface,
            )
        };
        if ok == 0 {
            let error = unsafe { GetLastError() };
            if error != ERROR_NO_MORE_ITEMS {
                return Err(format!("SetupDiEnumDeviceInterfaces failed: {error}"));
            }
            break;
        }
        let mut needed = 0u32;
        unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                set,
                &interface,
                null_mut(),
                0,
                &mut needed,
                null_mut(),
            );
        }
        if needed as usize > size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() {
            let mut info = SP_DEVINFO_DATA {
                cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
                ..Default::default()
            };
            let mut buffer = vec![0u32; (needed as usize).div_ceil(4)];
            let detail = buffer.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
            unsafe {
                (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            }
            if unsafe {
                SetupDiGetDeviceInterfaceDetailW(
                    set,
                    &interface,
                    detail,
                    needed,
                    &mut needed,
                    &mut info,
                )
            } != 0
            {
                let ptr = unsafe { std::ptr::addr_of!((*detail).DevicePath) as *const u16 };
                let mut len = 0usize;
                while len < (needed as usize - 4) / 2 {
                    let ch = unsafe { *ptr.add(len) };
                    if ch == 0 {
                        break;
                    }
                    len += 1;
                }
                let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
                let path = String::from_utf16_lossy(slice);
                if path
                    .to_ascii_lowercase()
                    .starts_with(&format!(r"\\?\usb#vid_{VID:04x}&pid_{PID:04x}#"))
                {
                    let mut location = [0u16; 2048];
                    if unsafe {
                        SetupDiGetDeviceRegistryPropertyW(
                            set,
                            &info,
                            SPDRP_LOCATION_PATHS,
                            null_mut(),
                            location.as_mut_ptr().cast(),
                            size_of_val(&location) as u32,
                            null_mut(),
                        )
                    } == 0
                    {
                        index += 1;
                        continue;
                    }
                    let length = location
                        .iter()
                        .position(|unit| *unit == 0)
                        .ok_or("Invalid USB location")?;
                    let physical = String::from_utf16(&location[..length])
                        .map_err(|error| error.to_string())?;
                    if !physical.contains("#USB(") {
                        index += 1;
                        continue;
                    }
                    let port = Port {
                        bus: 0,
                        path: physical.into_bytes(),
                    };
                    let mut id = [0u16; 200];
                    let mut required = 0;
                    if unsafe {
                        SetupDiGetDeviceInstanceIdW(
                            set,
                            &info,
                            id.as_mut_ptr(),
                            id.len() as u32,
                            &mut required,
                        )
                    } == 0
                        || required < 2
                    {
                        return Err(last_error("read USB device instance ID"));
                    }
                    let instance = String::from_utf16(&id[..required as usize - 1])
                        .map_err(|error| error.to_string())?
                        .to_ascii_uppercase();
                    if result.insert(port, Interface { path, instance }).is_some() {
                        return Err("Ambiguous USB port".into());
                    }
                }
            }
        }
        index += 1;
    }
    Ok(result)
}

enum Transport {
    WinUsb {
        file: HANDLE,
        winusb: WINUSB_INTERFACE_HANDLE,
        ep_in: u8,
        ep_out: u8,
    },
    AllwinnerIoctl {
        file: HANDLE,
    },
}

impl Transport {
    fn file_handle(&self) -> HANDLE {
        match *self {
            Self::WinUsb { file, .. } | Self::AllwinnerIoctl { file } => file,
        }
    }

    fn backend_name(&self) -> &'static str {
        match self {
            Self::WinUsb { .. } => "WinUSB",
            Self::AllwinnerIoctl { .. } => "Allwinner USBDrv",
        }
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        unsafe {
            match *self {
                Self::WinUsb { file, winusb, .. } => {
                    WinUsb_Free(winusb);
                    CloseHandle(file);
                }
                Self::AllwinnerIoctl { file } => {
                    CloseHandle(file);
                }
            }
        }
    }
}

pub(crate) struct UsbWire {
    port: Port,
    cancel: Arc<AtomicBool>,
    device: Option<Device>,
}

struct Device {
    transport: Transport,
    event: EventHandle,
    ioctl_buffer: Vec<u8>,
    mode: u32,
    platform_id: u32,
}

impl Device {
    fn device_mode(&self) -> Option<DeviceMode> {
        DeviceMode::from_code(self.mode)
    }
}

struct VerifiedFes(Device);

unsafe impl Send for VerifiedFes {}

static PROBING_PORTS: Mutex<BTreeSet<Port>> = Mutex::new(BTreeSet::new());

struct ProbeLease<'a>(&'a Port);

impl<'a> ProbeLease<'a> {
    fn acquire(port: &'a Port) -> Result<Self, String> {
        if !PROBING_PORTS.lock().unwrap().insert(port.clone()) {
            return Err("previous USB identity query is still pending on this port".into());
        }
        Ok(Self(port))
    }
}

impl Drop for ProbeLease<'_> {
    fn drop(&mut self) {
        PROBING_PORTS.lock().unwrap().remove(self.0);
    }
}

fn last_error(prefix: &str) -> String {
    let code = unsafe { GetLastError() };
    format_win32_error(prefix, code)
}

fn format_win32_error(prefix: &str, code: u32) -> String {
    match code {
        5 | 32 | 170 => format!(
            "{prefix}: {code} (USB device is busy or access denied — close PhoenixSuit / LiveSuit / other Allwinner flashing tools or check USB driver permissions)"
        ),
        _ => format!("{prefix}: {code}"),
    }
}

fn open_transport(path: &str) -> Result<Transport, String> {
    let wide_path = wide(path);
    let file = unsafe {
        CreateFileW(
            wide_path.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED,
            null_mut(),
        )
    };
    if file == INVALID_HANDLE_VALUE {
        return Err(last_error("open Allwinner USB device"));
    }
    let mut winusb = null_mut();
    if unsafe { WinUsb_Initialize(file, &mut winusb) } != 0 {
        match find_pipes(winusb) {
            Ok((ep_in, ep_out)) => {
                return Ok(Transport::WinUsb {
                    file,
                    winusb,
                    ep_in,
                    ep_out,
                });
            }
            Err(error) => {
                unsafe {
                    WinUsb_Free(winusb);
                    CloseHandle(file);
                }
                return Err(error);
            }
        }
    }
    // Fall back to Allwinner's official USBDrv IOCTL interface (same as libefex).
    Ok(Transport::AllwinnerIoctl { file })
}

fn find_pipes(winusb: WINUSB_INTERFACE_HANDLE) -> Result<(u8, u8), String> {
    let mut descriptor: USB_INTERFACE_DESCRIPTOR = unsafe { std::mem::zeroed() };
    if unsafe { WinUsb_QueryInterfaceSettings(winusb, 0, &mut descriptor) } == 0 {
        return Err(last_error("query USB interface"));
    }
    let mut ep_in = None;
    let mut ep_out = None;
    for index in 0..descriptor.bNumEndpoints {
        let mut pipe: WINUSB_PIPE_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { WinUsb_QueryPipe(winusb, 0, index, &mut pipe) } == 0 {
            continue;
        }
        if pipe.PipeType == UsbdPipeTypeBulk as USBD_PIPE_TYPE {
            if pipe.PipeId & 0x80 != 0 {
                ep_in = Some(pipe.PipeId);
            } else {
                ep_out = Some(pipe.PipeId);
            }
        }
    }
    match (ep_in, ep_out) {
        (Some(i), Some(o)) => Ok((i, o)),
        _ => Err("Allwinner USB device has no bulk IN/OUT endpoints".into()),
    }
}

fn wait_overlapped(
    file: HANDLE,
    overlapped: &mut OVERLAPPED,
    timeout: Duration,
    cancel: &AtomicBool,
    label: &str,
) -> Result<u32, String> {
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.load(Ordering::Acquire) {
            unsafe {
                CancelIoEx(file, overlapped);
                let mut ignored = 0u32;
                GetOverlappedResult(file, overlapped, &mut ignored, 1);
            }
            return Err("cancelled".into());
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            unsafe {
                CancelIoEx(file, overlapped);
                let mut ignored = 0u32;
                GetOverlappedResult(file, overlapped, &mut ignored, 1);
            }
            return Err(format!("{label}: USB transfer timed out"));
        };
        let wait_ms = remaining.as_millis().min(u128::from(CANCEL_POLL_MS)).max(1) as u32;
        let state = unsafe { WaitForSingleObject(overlapped.hEvent, wait_ms) };
        match state {
            WAIT_OBJECT_0 => {
                let mut transferred = 0u32;
                if unsafe { GetOverlappedResult(file, overlapped, &mut transferred, 0) } == 0 {
                    return Err(last_error(label));
                }
                return Ok(transferred);
            }
            WAIT_TIMEOUT => continue,
            _ => {
                unsafe {
                    CancelIoEx(file, overlapped);
                    let mut ignored = 0u32;
                    GetOverlappedResult(file, overlapped, &mut ignored, 1);
                }
                return Err(last_error(label));
            }
        }
    }
}

fn bulk_write(
    transport: &Transport,
    event: &EventHandle,
    ioctl_buffer: &mut Vec<u8>,
    data: &[u8],
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let file = transport.file_handle();
    for chunk in data.chunks(BULK_CHUNK) {
        let mut offset = 0usize;
        while offset < chunk.len() {
            if cancel.load(Ordering::Acquire) {
                return Err("cancelled".into());
            }
            let part = &chunk[offset..];
            unsafe {
                ResetEvent(event.0);
            }
            let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
            overlapped.hEvent = event.0;
            let mut transferred = 0u32;
            let ok = match *transport {
                Transport::WinUsb { winusb, ep_out, .. } => unsafe {
                    WinUsb_WritePipe(
                        winusb,
                        ep_out,
                        part.as_ptr(),
                        part.len() as u32,
                        &mut transferred,
                        &overlapped,
                    )
                },
                Transport::AllwinnerIoctl { file } => {
                    ioctl_buffer.clear();
                    ioctl_buffer.extend_from_slice(part);
                    unsafe {
                        DeviceIoControl(
                            file,
                            IOCTL_AW_BULK_SEND,
                            null(),
                            0,
                            ioctl_buffer.as_mut_ptr().cast(),
                            ioctl_buffer.len() as u32,
                            &mut transferred,
                            &mut overlapped,
                        )
                    }
                }
            };
            let written = if ok != 0 {
                transferred
            } else if unsafe { GetLastError() } == ERROR_IO_PENDING {
                wait_overlapped(
                    file,
                    &mut overlapped,
                    timeout,
                    cancel,
                    "USB bulk write failed",
                )?
            } else {
                return Err(last_error("USB bulk write failed"));
            };
            if written == 0 {
                return Err("USB bulk write transferred 0 bytes".into());
            }
            offset += written as usize;
        }
    }
    Ok(())
}

fn bulk_read(
    transport: &Transport,
    event: &EventHandle,
    buffer: &mut [u8],
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let file = transport.file_handle();
    let mut filled = 0usize;
    while filled < buffer.len() {
        if cancel.load(Ordering::Acquire) {
            return Err("cancelled".into());
        }
        let length = (buffer.len() - filled).min(BULK_CHUNK) as u32;
        unsafe {
            ResetEvent(event.0);
        }
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = event.0;
        let mut transferred = 0u32;
        let ok = match *transport {
            Transport::WinUsb { winusb, ep_in, .. } => unsafe {
                WinUsb_ReadPipe(
                    winusb,
                    ep_in,
                    buffer[filled..].as_mut_ptr(),
                    length,
                    &mut transferred,
                    &overlapped,
                )
            },
            Transport::AllwinnerIoctl { file } => unsafe {
                DeviceIoControl(
                    file,
                    IOCTL_AW_BULK_RECV,
                    null(),
                    0,
                    buffer[filled..].as_mut_ptr().cast(),
                    length,
                    &mut transferred,
                    &mut overlapped,
                )
            },
        };
        let read = if ok != 0 {
            transferred
        } else if unsafe { GetLastError() } == ERROR_IO_PENDING {
            wait_overlapped(
                file,
                &mut overlapped,
                timeout,
                cancel,
                "USB bulk read failed",
            )?
        } else {
            return Err(last_error("USB bulk read failed"));
        };
        if read == 0 {
            return Err("USB bulk read transferred 0 bytes".into());
        }
        filled += read as usize;
    }
    Ok(())
}

fn sleep_cancellable(duration: Duration, cancel: &AtomicBool) -> Result<(), String> {
    let deadline = Instant::now() + duration;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err("cancelled".into());
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Ok(());
        };
        thread::sleep(remaining.min(Duration::from_millis(u64::from(CANCEL_POLL_MS))));
    }
}

impl Device {
    fn awusb_header(cmd: u8, length: u32) -> [u8; 32] {
        let mut header = [0u8; 32];
        header[..4].copy_from_slice(b"AWUC");
        header[8..12].copy_from_slice(&length.to_le_bytes());
        header[15] = length as u8;
        header[16] = cmd;
        header
    }

    fn usb_response(&mut self, timeout: Duration, cancel: &AtomicBool) -> Result<(), String> {
        let mut response = [0u8; 13];
        bulk_read(&self.transport, &self.event, &mut response, timeout, cancel)?;
        if &response[..4] != b"AWUS" {
            return Err("invalid AWUSB response magic".into());
        }
        if response[12] != 0 {
            return Err(format!("AWUSB request failed with status {}", response[12]));
        }
        Ok(())
    }

    fn awusb_write(&mut self, data: &[u8], cancel: &AtomicBool) -> Result<(), String> {
        self.awusb_write_with_timeout(data, USB_TIMEOUT, cancel)
    }

    fn awusb_write_with_timeout(
        &mut self,
        data: &[u8],
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        let len = u32::try_from(data.len()).map_err(|_| "AWUSB write length overflow")?;
        let header = Self::awusb_header(0x12, len);
        bulk_write(
            &self.transport,
            &self.event,
            &mut self.ioctl_buffer,
            &header,
            timeout,
            cancel,
        )?;
        if !data.is_empty() {
            bulk_write(
                &self.transport,
                &self.event,
                &mut self.ioctl_buffer,
                data,
                timeout,
                cancel,
            )?;
        }
        self.usb_response(timeout, cancel)
    }

    fn awusb_read(&mut self, len: usize, cancel: &AtomicBool) -> Result<Vec<u8>, String> {
        self.awusb_read_with_timeout(len, USB_TIMEOUT, cancel)
    }

    fn awusb_read_with_timeout(
        &mut self,
        len: usize,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<Vec<u8>, String> {
        let len_u32 = u32::try_from(len).map_err(|_| "AWUSB read length overflow")?;
        let header = Self::awusb_header(0x11, len_u32);
        bulk_write(
            &self.transport,
            &self.event,
            &mut self.ioctl_buffer,
            &header,
            timeout,
            cancel,
        )?;
        let mut data = vec![0u8; len];
        if !data.is_empty() {
            bulk_read(&self.transport, &self.event, &mut data, timeout, cancel)?;
        }
        self.usb_response(timeout, cancel)?;
        Ok(data)
    }

    fn efex_request(
        &mut self,
        cmd: u16,
        addr: u32,
        len: u32,
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        self.efex_request_with_timeout(cmd, addr, len, USB_TIMEOUT, cancel)
    }

    fn efex_request_with_timeout(
        &mut self,
        cmd: u16,
        addr: u32,
        len: u32,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        let mut request = [0u8; 16];
        request[..2].copy_from_slice(&cmd.to_le_bytes());
        request[4..8].copy_from_slice(&addr.to_le_bytes());
        request[8..12].copy_from_slice(&len.to_le_bytes());
        self.awusb_write_with_timeout(&request, timeout, cancel)
    }

    fn efex_status(&mut self, cancel: &AtomicBool) -> Result<(), String> {
        self.efex_status_with_timeout(USB_TIMEOUT, cancel)
    }

    fn efex_status_with_timeout(
        &mut self,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        let response = self.awusb_read_with_timeout(8, timeout, cancel)?;
        if response.get(4).copied().unwrap_or(1) != 0 {
            return Err(format!("EFEX request failed with status {}", response[4]));
        }
        Ok(())
    }

    fn verify_and_read(
        &mut self,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<(u32, u32), String> {
        self.efex_request_with_timeout(0x0001, 0, 0, timeout, cancel)
            .map_err(|error| {
                format!(
                    "{error} ({} backend; ensure Allwinner USBDrv or WinUSB driver is installed)",
                    self.transport.backend_name()
                )
            })?;
        let response = self.awusb_read_with_timeout(32, timeout, cancel)?;
        self.efex_status_with_timeout(timeout, cancel)?;
        Self::parse_identity(&response)
    }

    fn parse_identity(response: &[u8]) -> Result<(u32, u32), String> {
        if response.len() != 32
            || (!response.starts_with(b"AWUSBFEX") && !response.starts_with(b"AWUSBEFE"))
        {
            return Err("Invalid Allwinner device signature".into());
        }
        let mode = u16::from_le_bytes(response[16..18].try_into().unwrap()) as u32;
        if DeviceMode::from_code(mode).is_none() {
            return Err(format!("unsupported mode {mode}"));
        }
        let id = u32::from_le_bytes(response[8..12].try_into().unwrap());
        Ok((mode, id))
    }

    fn open_port(port: &Port, cancel: &AtomicBool) -> Result<Self, String> {
        let interface = interface_paths()?
            .remove(port)
            .ok_or("USB port disconnected")?;
        Self::open_verified_with_timeout(port, &interface, USB_TIMEOUT, cancel)
    }

    fn open_verified_with_timeout(
        port: &Port,
        interface: &Interface,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<Self, String> {
        let _lease = ProbeLease::acquire(port)?;
        if cancel.load(Ordering::Acquire) {
            return Err("cancelled".into());
        }
        let transport = open_transport(&interface.path)?;
        if interface_paths()?.get(port) != Some(interface) {
            return Err("USB device changed".into());
        }
        let event = EventHandle::new()?;
        let mut device = Self {
            transport,
            event,
            ioctl_buffer: Vec::new(),
            mode: 0,
            platform_id: 0,
        };
        (device.mode, device.platform_id) = device.verify_and_read(timeout, cancel)?;
        Ok(device)
    }

    fn fes_xfer(
        &mut self,
        cmd: u32,
        arg: &[u8],
        recv: usize,
        send: Option<&[u8]>,
        cancel: &AtomicBool,
    ) -> Result<Vec<u8>, String> {
        self.fes_xfer_with_timeout(cmd, arg, recv, send, USB_TIMEOUT, cancel)
    }

    fn fes_xfer_with_timeout(
        &mut self,
        cmd: u32,
        arg: &[u8],
        recv: usize,
        send: Option<&[u8]>,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<Vec<u8>, String> {
        let mut packet = [0u8; 20];
        packet[..2].copy_from_slice(&(cmd as u16).to_le_bytes());
        let copy = arg.len().min(12);
        packet[4..4 + copy].copy_from_slice(&arg[..copy]);
        packet[16..20].copy_from_slice(b"AWUC");
        bulk_write(
            &self.transport,
            &self.event,
            &mut self.ioctl_buffer,
            &packet,
            USB_TIMEOUT,
            cancel,
        )?;
        if let Some(data) = send
            && !data.is_empty()
        {
            bulk_write(
                &self.transport,
                &self.event,
                &mut self.ioctl_buffer,
                data,
                USB_TIMEOUT,
                cancel,
            )?;
        }
        let mut data = vec![0u8; recv];
        if recv > 0 {
            bulk_read(&self.transport, &self.event, &mut data, timeout, cancel)?;
        }
        self.usb_response(timeout, cancel)?;
        Ok(data)
    }
}

impl UsbWire {
    pub(crate) fn open(port: Port, cancel: Arc<AtomicBool>) -> Result<Self, String> {
        let device = Device::open_port(&port, &cancel)?;
        Ok(Self {
            port,
            cancel,
            device: Some(device),
        })
    }
}

fn wait_for_fes<T: Send + 'static>(
    port: &Port,
    timeout: Duration,
    initial_delay: Duration,
    poll_interval: Duration,
    cancel: &AtomicBool,
    mut probe: impl FnMut(&Port, &AtomicBool) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let start = Instant::now();
    let deadline = start + timeout;
    let label = String::from_utf8_lossy(&port.path);
    tracing::info!(port = %label, "Waiting for AW FES after U-Boot");
    sleep_cancellable(initial_delay.min(timeout), cancel)?;
    let target = port.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = stop.clone();
    let (sender, receiver) = mpsc::channel();
    thread::Builder::new()
        .name("aw-fes-probe".into())
        .spawn(move || {
            while !worker_stop.load(Ordering::Acquire) && Instant::now() < deadline {
                let result = probe(&target, &worker_stop);
                let ready = result.is_ok();
                if sender.send(result).is_err() || ready {
                    break;
                }
                if sleep_cancellable(poll_interval, &worker_stop).is_err() {
                    break;
                }
            }
        })
        .map_err(|error| format!("start FES probe: {error}"))?;

    let mut last_error = String::from("USB open or identity query still pending");
    let mut last_attempt = Instant::now();
    loop {
        if cancel.load(Ordering::Acquire) {
            stop.store(true, Ordering::Release);
            return Err("cancelled".into());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            stop.store(true, Ordering::Release);
            let pending = last_attempt.elapsed();
            if pending > poll_interval + USB_PROBE_TIMEOUT {
                last_error = format!(
                    "USB probe has not returned for {}s, last status: {last_error}",
                    pending.as_secs()
                );
            }
            return Err(format!(
                "timed out waiting for the same USB port to enter FES mode ({last_error})"
            ));
        }
        let wait = remaining.min(Duration::from_millis(u64::from(CANCEL_POLL_MS)));
        match receiver.recv_timeout(wait) {
            Ok(Ok(device)) => {
                if cancel.load(Ordering::Acquire) {
                    return Err("cancelled".into());
                }
                tracing::info!(
                    port = %label,
                    elapsed_ms = start.elapsed().as_millis() as u64,
                    "AW FES ready"
                );
                return Ok(device);
            }
            Ok(Err(error)) => {
                last_attempt = Instant::now();
                if error != last_error {
                    tracing::info!(port = %label, %error, "AW FES probe will retry");
                    last_error = error;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) if Instant::now() < deadline => {
                return Err("FES probe worker stopped unexpectedly".into());
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {}
        }
    }
}

impl Wire for UsbWire {
    fn device_mode(&self) -> Option<DeviceMode> {
        self.device.as_ref().and_then(Device::device_mode)
    }

    fn port(&self) -> &Port {
        &self.port
    }

    fn mode(&mut self) -> Result<u32, String> {
        self.device
            .as_ref()
            .map(|device| device.mode)
            .ok_or_else(|| "USB device is closed".into())
    }

    fn fel_soc_id(&self) -> Option<u16> {
        let device = self.device.as_ref()?;
        // sunxi-tools fel_lib.c, aw_fel_get_version. Only FEL is a ROM response.
        let soc = (device.platform_id >> 8) as u16;
        (device.mode == 1 && soc != 0 && soc != u16::MAX).then_some(soc)
    }

    fn fel_write(&mut self, addr: u32, data: &[u8]) -> Result<(), String> {
        let cancel = self.cancel.clone();
        let device = self.device.as_mut().ok_or("USB device is closed")?;
        let mut offset = 0usize;
        while offset < data.len() {
            let take = (data.len() - offset).min(64 * 1024);
            device.efex_request(
                0x0101,
                addr.checked_add(offset as u32)
                    .ok_or("FEL address overflow")?,
                take as u32,
                &cancel,
            )?;
            device.awusb_write(&data[offset..offset + take], &cancel)?;
            device.efex_status(&cancel)?;
            offset += take;
        }
        Ok(())
    }

    fn fel_exec(&mut self, addr: u32) -> Result<(), String> {
        let cancel = self.cancel.clone();
        let device = self.device.as_mut().ok_or("USB device is closed")?;
        device.efex_request(0x0102, addr, 0, &cancel)?;
        device.efex_status(&cancel)
    }

    fn fel_read(&mut self, addr: u32, len: usize) -> Result<Vec<u8>, String> {
        let cancel = self.cancel.clone();
        let device = self.device.as_mut().ok_or("USB device is closed")?;
        device.efex_request(0x0103, addr, len as u32, &cancel)?;
        let data = device.awusb_read(len, &cancel)?;
        device.efex_status(&cancel)?;
        Ok(data)
    }

    fn reconnect_fes(
        &mut self,
        port: &Port,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        self.device = None;
        let VerifiedFes(device) = wait_for_fes(
            port,
            timeout,
            Duration::from_secs(2),
            Duration::from_millis(500),
            cancel,
            |target, stop| {
                let device = Device::open_port(target, stop)?;
                if device.mode != 2 {
                    return Err("device still in FEL mode".into());
                }
                Ok(VerifiedFes(device))
            },
        )?;
        self.device = Some(device);
        Ok(())
    }

    fn fes_query(&mut self, cmd: u32, arg: &[u8], len: usize) -> Result<Vec<u8>, String> {
        let cancel = self.cancel.clone();
        self.device
            .as_mut()
            .ok_or("USB device is closed")?
            .fes_xfer(cmd, arg, len, None, &cancel)
    }

    fn fes_chunk(&mut self, data: &[u8], addr: u32, tag: u32, finish: bool) -> Result<(), String> {
        let cancel = self.cancel.clone();
        let mut trans = [0u8; 12];
        trans[..4].copy_from_slice(&addr.to_le_bytes());
        trans[4..8].copy_from_slice(&(data.len() as u32).to_le_bytes());
        trans[8..12].copy_from_slice(&(tag | if finish { 0x1_0000 } else { 0 }).to_le_bytes());
        let device = self.device.as_mut().ok_or("USB device is closed")?;
        device.fes_xfer(0x0206, &trans, 0, Some(data), &cancel)?;
        Ok(())
    }

    fn fes_verify(&mut self, addr: u32, len: u64) -> Result<VerifyResp, String> {
        let cancel = self.cancel.clone();
        let mut arg = [0u8; 12];
        arg[..4].copy_from_slice(&addr.to_le_bytes());
        arg[4..12].copy_from_slice(&len.to_le_bytes());
        let data = self
            .device
            .as_mut()
            .ok_or("USB device is closed")?
            .fes_xfer_with_timeout(0x020c, &arg, 12, None, USB_VERIFY_TIMEOUT, &cancel)?;
        Ok(VerifyResp {
            flag: u32::from_le_bytes(data[..4].try_into().unwrap()),
            fes_crc: u32::from_le_bytes(data[4..8].try_into().unwrap()),
            media_crc: u32::from_le_bytes(data[8..12].try_into().unwrap()),
        })
    }

    fn fes_verify_status(&mut self, tag: u32) -> Result<VerifyResp, String> {
        let cancel = self.cancel.clone();
        let mut arg = [0u8; 12];
        arg[8..12].copy_from_slice(&tag.to_le_bytes());
        let data = self
            .device
            .as_mut()
            .ok_or("USB device is closed")?
            .fes_xfer(0x020d, &arg, 12, None, &cancel)?;
        Ok(VerifyResp {
            flag: u32::from_le_bytes(data[..4].try_into().unwrap()),
            fes_crc: u32::from_le_bytes(data[4..8].try_into().unwrap()),
            media_crc: u32::from_le_bytes(data[8..12].try_into().unwrap()),
        })
    }

    fn fes_tool_mode(&mut self, tool: u32, next: u32) -> Result<(), String> {
        let cancel = self.cancel.clone();
        let mut arg = [0u8; 12];
        arg[..4].copy_from_slice(&tool.to_le_bytes());
        arg[4..8].copy_from_slice(&next.to_le_bytes());
        let device = self.device.as_mut().ok_or("USB device is closed")?;
        device.fes_xfer(0x020f, &arg, 0, None, &cancel)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_complete_fel_or_fes_identity_replies_are_accepted() {
        let mut reply = [0u8; 32];
        reply[16] = 1;
        assert!(Device::parse_identity(&reply).is_err());
        for signature in [b"AWUSBFEX", b"AWUSBEFE"] {
            reply[..8].copy_from_slice(signature);
            for mode in [0, 1, 2, 3, 255] {
                reply[16] = mode;
                assert_eq!(
                    Device::parse_identity(&reply).is_ok(),
                    matches!(mode, 1 | 2)
                );
                assert!(Device::parse_identity(&reply[..18]).is_err());
            }
        }
    }

    #[test]
    #[ignore = "requires one idle Allwinner board in FEL or FES mode"]
    fn managed_ioctl_writes_read_only_identity_request() -> Result<(), String> {
        static IDENTITY_QUERY: [u8; 16] = [0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let ports = scan()?;
        let [port] = ports.as_slice() else {
            return Err(format!("expected one board, found {}", ports.len()));
        };
        let mut wire = UsbWire::open(port.clone(), Arc::new(AtomicBool::new(false)))?;
        let device = wire.device.as_mut().ok_or("USB device is closed")?;
        let cancel = AtomicBool::new(false);
        device.awusb_write(&IDENTITY_QUERY, &cancel)?;
        let response = device.awusb_read(32, &cancel)?;
        device.efex_status(&cancel)?;
        assert!(response.starts_with(b"AWUSBFEX") || response.starts_with(b"AWUSBEFE"));
        let mode = u16::from_le_bytes(response[16..18].try_into().unwrap());
        assert!(matches!(mode, 1 | 2), "unexpected device mode {mode}");
        Ok(())
    }

    #[test]
    fn allwinner_ioctl_codes_match_windows_ctl_code_definition() {
        // CTL_CODE(FILE_DEVICE_UNKNOWN=0x22, 0x0807, METHOD_OUT_DIRECT=2, FILE_ANY_ACCESS=0)
        assert_eq!(IOCTL_AW_BULK_SEND, 0x0022_201e);
        // CTL_CODE(FILE_DEVICE_UNKNOWN=0x22, 0x0808, METHOD_IN_DIRECT=1, FILE_ANY_ACCESS=0)
        assert_eq!(IOCTL_AW_BULK_RECV, 0x0022_2021);
    }

    #[test]
    fn cancellable_sleep_returns_immediately_when_cancelled() {
        let cancel = AtomicBool::new(true);
        let start = Instant::now();
        let err = sleep_cancellable(Duration::from_secs(10), &cancel).unwrap_err();
        assert_eq!(err, "cancelled");
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    fn test_port() -> Port {
        Port {
            bus: 0,
            path: b"PCIROOT(0)#USB(2)".to_vec(),
        }
    }

    #[test]
    fn fes_wait_accepts_a_late_same_port_transition_after_retries() {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = attempts.clone();
        let result = wait_for_fes(
            &test_port(),
            Duration::from_secs(1),
            Duration::from_millis(5),
            Duration::from_millis(5),
            &AtomicBool::new(false),
            move |port, _| {
                assert_eq!(port, &test_port());
                let attempt = count.fetch_add(1, Ordering::Acquire);
                if attempt < 5 {
                    Err("USB port disconnected".into())
                } else {
                    Ok(attempt)
                }
            },
        );
        assert_eq!(result, Ok(5));
        assert_eq!(attempts.load(Ordering::Acquire), 6);
    }

    #[test]
    fn fes_wait_timeout_includes_last_probe_error() {
        let started = Instant::now();
        let err = wait_for_fes(
            &test_port(),
            Duration::from_millis(70),
            Duration::from_millis(5),
            Duration::from_millis(10),
            &AtomicBool::new(false),
            |_, _| Err::<(), _>("USB port disconnected".into()),
        )
        .unwrap_err();
        assert!(
            err.contains("timed out waiting for the same USB port"),
            "{err}"
        );
        assert!(err.contains("USB port disconnected"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn fes_wait_times_out_while_driver_is_blocked_and_isolates_the_port() {
        let (release, blocked) = mpsc::channel();
        let (finished, stopped) = mpsc::channel();
        let port = test_port();
        let err = wait_for_fes(
            &port,
            Duration::from_millis(250),
            Duration::ZERO,
            Duration::from_millis(10),
            &AtomicBool::new(false),
            move |target, stop| {
                let lease = ProbeLease::acquire(target)?;
                blocked.recv_timeout(Duration::from_secs(3)).unwrap();
                drop(lease);
                finished.send(stop.load(Ordering::Acquire)).unwrap();
                Ok(())
            },
        )
        .unwrap_err();
        assert!(err.contains("still pending"), "{err}");
        assert!(ProbeLease::acquire(&port).is_err());
        let other = Port {
            bus: 0,
            path: b"PCIROOT(0)#USB(3)".to_vec(),
        };
        let _other = ProbeLease::acquire(&other).unwrap();
        release.send(()).unwrap();
        assert!(stopped.recv_timeout(Duration::from_secs(1)).unwrap());
        assert!(ProbeLease::acquire(&port).is_ok());
    }

    #[test]
    fn fes_wait_cancels_during_initial_delay_without_probing() {
        let cancel = AtomicBool::new(false);
        let attempted = Arc::new(AtomicBool::new(false));
        let attempt = attempted.clone();
        let started = Instant::now();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(30));
                cancel.store(true, Ordering::Release);
            });
            let err = wait_for_fes(
                &test_port(),
                Duration::from_secs(5),
                Duration::from_secs(2),
                Duration::from_millis(20),
                &cancel,
                move |_, _| {
                    attempt.store(true, Ordering::Release);
                    Ok(())
                },
            )
            .unwrap_err();
            assert_eq!(err, "cancelled");
        });
        assert!(!attempted.load(Ordering::Acquire));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn win32_busy_errors_mention_competing_allwinner_tools() {
        for code in [5, 32, 170] {
            let msg = format_win32_error("open Allwinner USB device", code);
            assert!(msg.contains("PhoenixSuit"), "{msg}");
            assert!(msg.contains(&code.to_string()), "{msg}");
        }
        assert_eq!(
            format_win32_error("open Allwinner USB device", 2),
            "open Allwinner USB device: 2"
        );
    }
}
