use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::io;
use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::ptr::NonNull;

/// 4 KiB-aligned buffer required for Windows `FILE_FLAG_NO_BUFFERING` direct NVMe I/O.
pub struct AlignedBuf {
    ptr: NonNull<u8>,
    len: usize,
    layout: Layout,
}

unsafe impl Send for AlignedBuf {}
unsafe impl Sync for AlignedBuf {}

impl AlignedBuf {
    pub fn new_zeroed(len: usize) -> Self {
        let alloc_len = len.max(4096);
        let layout = Layout::from_size_align(alloc_len, 4096).expect("valid 4KiB layout");
        let raw = unsafe { alloc_zeroed(layout) };
        let ptr = NonNull::new(raw).expect("aligned allocation failed");
        Self { ptr, len, layout }
    }
}

impl Deref for AlignedBuf {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl DerefMut for AlignedBuf {
    fn deref_mut(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        unsafe { dealloc(self.ptr.as_ptr(), self.layout) };
    }
}

/// Cross-platform random-access sparse/direct file abstraction so LHAM and volume tests
/// run natively on both Linux (`cargo test`) and Windows (`FILE_FLAG_NO_BUFFERING` + overlapped I/O).
pub trait RandomAccessFile: Send + Sync {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize>;
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<usize>;
    fn set_zero_data(&self, offset: u64, length: u64) -> io::Result<()>;
    fn file_len(&self) -> io::Result<u64>;
    fn flush(&self) -> io::Result<()>;
}

#[cfg(windows)]
pub mod os_win {
    use super::RandomAccessFile;
    use crate::abi::Guid;
    use core::ffi::c_void;
    use std::ffi::OsStr;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    pub type Handle = isize;
    pub const INVALID_HANDLE_VALUE: Handle = -1;

    pub const GENERIC_READ: u32 = 0x8000_0000;
    pub const GENERIC_WRITE: u32 = 0x4000_0000;
    pub const FILE_SHARE_READ: u32 = 0x0000_0001;
    pub const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    pub const FILE_SHARE_DELETE: u32 = 0x0000_0004;

    pub const OPEN_EXISTING: u32 = 3;
    pub const OPEN_ALWAYS: u32 = 4;

    pub const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
    pub const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
    pub const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    pub const FILE_FLAG_WRITE_THROUGH: u32 = 0x8000_0000;

    pub const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
    pub const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
    pub const PIPE_READMODE_BYTE: u32 = 0x0000_0000;
    pub const PIPE_WAIT: u32 = 0x0000_0000;
    pub const PIPE_UNLIMITED_INSTANCES: u32 = 255;

    pub const ERROR_FILE_NOT_FOUND: i32 = 2;
    pub const ERROR_PATH_NOT_FOUND: i32 = 3;
    pub const ERROR_HANDLE_EOF: i32 = 38;
    pub const ERROR_PIPE_BUSY: i32 = 231;
    pub const ERROR_NO_MORE_ITEMS: i32 = 259;
    pub const ERROR_PIPE_CONNECTED: i32 = 535;
    pub const ERROR_IO_PENDING: i32 = 997;

    pub const IOCTL_MINIPORT_PROCESS_SERVICE_IRP: u32 = 0x0004_D038;
    pub const IOCTL_STORAGE_GET_DEVICE_NUMBER: u32 = 0x002D_1080;
    pub const IOCTL_SCSI_GET_ADDRESS: u32 = 0x0004_1018;
    pub const IOCTL_SCSI_RESCAN_BUS: u32 = 0x0004_101C;
    pub const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;
    pub const IOCTL_DISK_UPDATE_PROPERTIES: u32 = 0x0007_0140;
    pub const FSCTL_SET_SPARSE: u32 = 0x0009_00C4;
    pub const FSCTL_SET_ZERO_DATA: u32 = 0x0009_80C8;

    pub const DIGCF_PRESENT: u32 = 0x0000_0002;
    pub const DIGCF_DEVICEINTERFACE: u32 = 0x0000_0010;
    pub const DIF_REGISTERDEVICE: u32 = 0x0000_0019;
    pub const SPDRP_HARDWAREID: u32 = 0x0000_0001;
    pub const INSTALLFLAG_FORCE: u32 = 0x0000_0001;
    pub const FILE_ID_INFO_CLASS: u32 = 18;

    #[repr(C)]
    #[derive(Default)]
    pub struct Overlapped {
        pub internal: usize,
        pub internal_high: usize,
        pub offset: u32,
        pub offset_high: u32,
        pub h_event: Handle,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct FileIdInfo {
        pub volume_serial_number: u64,
        pub file_id: [u8; 16],
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct FileZeroDataInformation {
        pub file_offset: i64,
        pub beyond_final_zero: i64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct StorageDeviceNumber {
        pub device_type: u32,
        pub device_number: u32,
        pub partition_number: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct ScsiAddress {
        pub length: u32,
        pub port_number: u8,
        pub path_id: u8,
        pub target_id: u8,
        pub lun: u8,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct StoragePropertyQuery {
        pub property_id: u32,
        pub query_type: u32,
        pub additional_parameters: [u8; 4],
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct StorageDeviceDescriptorHeader {
        pub version: u32,
        pub size: u32,
        pub device_type: u8,
        pub device_type_modifier: u8,
        pub removable_media: u8,
        pub command_queueing: u8,
        pub vendor_id_offset: u32,
        pub product_id_offset: u32,
        pub product_revision_offset: u32,
        pub serial_number_offset: u32,
        pub bus_type: u32,
        pub raw_properties_length: u32,
    }

    #[repr(C)]
    pub struct SpDevinfoData {
        pub cb_size: u32,
        pub class_guid: Guid,
        pub dev_inst: u32,
        pub reserved: usize,
    }

    #[repr(C)]
    pub struct SpDeviceInterfaceData {
        pub cb_size: u32,
        pub interface_class_guid: Guid,
        pub flags: u32,
        pub reserved: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        pub fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: Handle,
        ) -> Handle;
        pub fn CloseHandle(h_object: Handle) -> i32;
        pub fn CreateEventW(
            lp_event_attributes: *const c_void,
            b_manual_reset: i32,
            b_initial_state: i32,
            lp_name: *const u16,
        ) -> Handle;
        pub fn ReadFile(
            h_file: Handle,
            lp_buffer: *mut c_void,
            n_number_of_bytes_to_read: u32,
            lp_number_of_bytes_read: *mut u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
        pub fn WriteFile(
            h_file: Handle,
            lp_buffer: *const c_void,
            n_number_of_bytes_to_write: u32,
            lp_number_of_bytes_written: *mut u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
        pub fn GetOverlappedResult(
            h_file: Handle,
            lp_overlapped: *const Overlapped,
            lp_number_of_bytes_transferred: *mut u32,
            b_wait: i32,
        ) -> i32;
        pub fn DeviceIoControl(
            h_device: Handle,
            dw_io_control_code: u32,
            lp_in_buffer: *const c_void,
            n_in_buffer_size: u32,
            lp_out_buffer: *mut c_void,
            n_out_buffer_size: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
        pub fn GetFileSizeEx(h_file: Handle, lp_file_size: *mut i64) -> i32;
        pub fn FlushFileBuffers(h_file: Handle) -> i32;
        pub fn GetFileInformationByHandleEx(
            h_file: Handle,
            file_information_class: u32,
            lp_file_information: *mut c_void,
            dw_buffer_size: u32,
        ) -> i32;
        pub fn UnmapViewOfFile(lp_base_address: *const c_void) -> i32;
        pub fn CreateNamedPipeW(
            lp_name: *const u16,
            dw_open_mode: u32,
            dw_pipe_mode: u32,
            n_max_instances: u32,
            n_out_buffer_size: u32,
            n_in_buffer_size: u32,
            n_default_time_out: u32,
            lp_security_attributes: *const c_void,
        ) -> Handle;
        pub fn ConnectNamedPipe(h_named_pipe: Handle, lp_overlapped: *mut Overlapped) -> i32;
        pub fn DisconnectNamedPipe(h_named_pipe: Handle) -> i32;
        pub fn WaitNamedPipeW(lp_named_pipe_name: *const u16, n_time_out: u32) -> i32;
        pub fn QueryDosDeviceW(
            lp_device_name: *const u16,
            lp_target_path: *mut u16,
            ucch_max: u32,
        ) -> u32;
        pub fn GetCurrentProcessId() -> u32;
    }

    #[link(name = "setupapi")]
    extern "system" {
        pub fn SetupDiGetClassDevsW(
            class_guid: *const Guid,
            enumerator: *const u16,
            hwnd_parent: usize,
            flags: u32,
        ) -> isize;
        pub fn SetupDiEnumDeviceInterfaces(
            device_info_set: isize,
            device_info_data: *const SpDevinfoData,
            interface_class_guid: *const Guid,
            member_index: u32,
            device_interface_data: *mut SpDeviceInterfaceData,
        ) -> i32;
        pub fn SetupDiGetDeviceInterfaceDetailW(
            device_info_set: isize,
            device_interface_data: *mut SpDeviceInterfaceData,
            device_interface_detail_data: *mut u8,
            device_interface_detail_data_size: u32,
            required_size: *mut u32,
            device_info_data: *mut SpDevinfoData,
        ) -> i32;
        pub fn SetupDiEnumDeviceInfo(
            device_info_set: isize,
            member_index: u32,
            device_info_data: *mut SpDevinfoData,
        ) -> i32;
        pub fn SetupDiGetDeviceRegistryPropertyW(
            device_info_set: isize,
            device_info_data: *mut SpDevinfoData,
            property: u32,
            property_reg_data_type: *mut u32,
            property_buffer: *mut u8,
            property_buffer_size: u32,
            required_size: *mut u32,
        ) -> i32;
        pub fn SetupDiCreateDeviceInfoList(class_guid: *const Guid, hwnd_parent: usize) -> isize;
        pub fn SetupDiCreateDeviceInfoW(
            device_info_set: isize,
            device_name: *const u16,
            class_guid: *const Guid,
            device_description: *const u16,
            hwnd_parent: usize,
            creation_flags: u32,
            device_info_data: *mut SpDevinfoData,
        ) -> i32;
        pub fn SetupDiSetDeviceRegistryPropertyW(
            device_info_set: isize,
            device_info_data: *mut SpDevinfoData,
            property: u32,
            property_buffer: *const u8,
            property_buffer_size: u32,
        ) -> i32;
        pub fn SetupDiCallClassInstaller(
            install_function: u32,
            device_info_set: isize,
            device_info_data: *mut SpDevinfoData,
        ) -> i32;
        pub fn SetupDiDestroyDeviceInfoList(device_info_set: isize) -> i32;
    }

    #[link(name = "newdev")]
    extern "system" {
        pub fn UpdateDriverForPlugAndPlayDevicesW(
            hwnd_parent: usize,
            hardware_id: *const u16,
            full_inf_path: *const u16,
            install_flags: u32,
            b_reboot_required: *mut i32,
        ) -> i32;
    }

    pub fn to_wide_null(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(core::iter::once(0)).collect()
    }

    /// Converts a Win32 path (`C:\var\lib\longhorn\...`) into an NT kernel object path
    /// (`\Device\HarddiskVolumeX\var\lib\longhorn\...` or `\??\C:\var\lib\longhorn\...`)
    /// suitable for `ZwCreateFile` inside `lhstor.sys`.
    pub fn win32_to_nt_kernel_path(path: &Path) -> io::Result<Vec<u16>> {
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let raw = canonical.to_string_lossy();
        let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
        let nt = format!(r"\??\{}", stripped);
        Ok(OsStr::new(&nt).encode_wide().collect())
    }

    pub fn allocation_map_path_for_file(path: &Path, handle: Handle) -> io::Result<PathBuf> {
        let mut info = FileIdInfo::default();
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FILE_ID_INFO_CLASS,
                (&mut info as *mut FileIdInfo).cast(),
                core::mem::size_of::<FileIdInfo>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut id_hex = String::with_capacity(32);
        for b in info.file_id {
            use core::fmt::Write;
            let _ = write!(&mut id_hex, "{:02x}", b);
        }
        let file_name = format!("{:016x}-{}", info.volume_serial_number, id_hex);
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        Ok(parent.join(".longhorn-allocation").join(file_name))
    }

    pub struct WinOverlappedFile {
        handle: Handle,
    }

    unsafe impl Send for WinOverlappedFile {}
    unsafe impl Sync for WinOverlappedFile {}

    impl WinOverlappedFile {
        pub fn open(
            path: &Path,
            create: bool,
            no_buffering: bool,
            write_through: bool,
            mark_sparse: bool,
        ) -> io::Result<Self> {
            let wide = to_wide_null(path.as_os_str());
            let disp = if create { OPEN_ALWAYS } else { OPEN_EXISTING };
            let mut flags = FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED;
            if no_buffering {
                flags |= FILE_FLAG_NO_BUFFERING;
            }
            if write_through {
                flags |= FILE_FLAG_WRITE_THROUGH;
            }
            let h = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    core::ptr::null(),
                    disp,
                    flags,
                    0,
                )
            };
            if h == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            if mark_sparse {
                let mut ret = 0u32;
                let _ = unsafe {
                    DeviceIoControl(
                        h,
                        FSCTL_SET_SPARSE,
                        core::ptr::null(),
                        0,
                        core::ptr::null_mut(),
                        0,
                        &mut ret,
                        core::ptr::null_mut(),
                    )
                };
            }
            Ok(Self { handle: h })
        }

        pub fn raw_handle(&self) -> Handle {
            self.handle
        }
    }

    impl Drop for WinOverlappedFile {
        fn drop(&mut self) {
            if self.handle != INVALID_HANDLE_VALUE && self.handle != 0 {
                unsafe {
                    CloseHandle(self.handle);
                }
            }
        }
    }

    pub struct ScopedEvent(pub Handle);
    impl ScopedEvent {
        pub fn new() -> io::Result<Self> {
            let h = unsafe { CreateEventW(core::ptr::null(), 1, 0, core::ptr::null()) };
            if h == 0 || h == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(h))
        }

        pub fn overlapped(&self, offset: u64) -> Overlapped {
            Overlapped {
                internal: 0,
                internal_high: 0,
                offset: offset as u32,
                offset_high: (offset >> 32) as u32,
                h_event: self.0,
            }
        }
    }
    impl Drop for ScopedEvent {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    impl RandomAccessFile for WinOverlappedFile {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            let ev = ScopedEvent::new()?;
            let mut ov = ev.overlapped(offset);
            let mut transferred = 0u32;
            let ok = unsafe {
                ReadFile(
                    self.handle,
                    buf.as_mut_ptr().cast(),
                    buf.len() as u32,
                    &mut transferred,
                    &mut ov,
                )
            };
            if ok == 0 {
                let err = io::Error::last_os_error();
                match err.raw_os_error() {
                    Some(ERROR_IO_PENDING) => {
                        let ok2 =
                            unsafe { GetOverlappedResult(self.handle, &ov, &mut transferred, 1) };
                        if ok2 == 0 {
                            let err2 = io::Error::last_os_error();
                            if err2.raw_os_error() == Some(ERROR_HANDLE_EOF) {
                                return Ok(transferred as usize);
                            }
                            return Err(err2);
                        }
                    }
                    Some(ERROR_HANDLE_EOF) => return Ok(transferred as usize),
                    _ => return Err(err),
                }
            }
            Ok(transferred as usize)
        }

        fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            let ev = ScopedEvent::new()?;
            let mut ov = ev.overlapped(offset);
            let mut transferred = 0u32;
            let ok = unsafe {
                WriteFile(
                    self.handle,
                    buf.as_ptr().cast(),
                    buf.len() as u32,
                    &mut transferred,
                    &mut ov,
                )
            };
            if ok == 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(ERROR_IO_PENDING) {
                    let ok2 =
                        unsafe { GetOverlappedResult(self.handle, &ov, &mut transferred, 1) };
                    if ok2 == 0 {
                        return Err(io::Error::last_os_error());
                    }
                } else {
                    return Err(err);
                }
            }
            Ok(transferred as usize)
        }

        fn set_zero_data(&self, offset: u64, length: u64) -> io::Result<()> {
            if length == 0 {
                return Ok(());
            }
            let info = FileZeroDataInformation {
                file_offset: offset as i64,
                beyond_final_zero: (offset + length) as i64,
            };
            let mut ret = 0u32;
            let ok = unsafe {
                DeviceIoControl(
                    self.handle,
                    FSCTL_SET_ZERO_DATA,
                    (&info as *const FileZeroDataInformation).cast(),
                    core::mem::size_of::<FileZeroDataInformation>() as u32,
                    core::ptr::null_mut(),
                    0,
                    &mut ret,
                    core::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        fn file_len(&self) -> io::Result<u64> {
            let mut sz = 0i64;
            if unsafe { GetFileSizeEx(self.handle, &mut sz) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(sz as u64)
        }

        fn flush(&self) -> io::Result<()> {
            if unsafe { FlushFileBuffers(self.handle) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }
}

#[cfg(unix)]
pub mod os_unix {
    use super::RandomAccessFile;
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::unix::fs::{FileExt, MetadataExt};
    use std::path::{Path, PathBuf};

    pub struct UnixRandomFile {
        file: File,
    }

    impl UnixRandomFile {
        pub fn open(path: &Path, create: bool) -> io::Result<Self> {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(create)
                .open(path)?;
            Ok(Self { file })
        }

        pub fn allocation_map_path(&self, path: &Path) -> io::Result<PathBuf> {
            let meta = self.file.metadata()?;
            let mut id_bytes = [0u8; 16];
            id_bytes[..8].copy_from_slice(&meta.ino().to_le_bytes());
            let mut id_hex = String::with_capacity(32);
            for b in id_bytes {
                use core::fmt::Write;
                let _ = write!(&mut id_hex, "{:02x}", b);
            }
            let parent = path.parent().unwrap_or_else(|| Path::new("."));
            Ok(parent
                .join(".longhorn-allocation")
                .join(format!("{:016x}-{}", meta.dev(), id_hex)))
        }
    }

    impl RandomAccessFile for UnixRandomFile {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
            self.file.read_at(buf, offset)
        }

        fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<usize> {
            self.file.write_all_at(buf, offset)?;
            Ok(buf.len())
        }

        fn set_zero_data(&self, offset: u64, length: u64) -> io::Result<()> {
            let end = self.file_len()?;
            if offset >= end || length == 0 {
                return Ok(());
            }
            let actual = length.min(end - offset) as usize;
            let zeros = vec![0u8; actual.min(65536)];
            let mut pos = offset;
            let mut rem = actual;
            while rem > 0 {
                let step = rem.min(zeros.len());
                self.file.write_all_at(&zeros[..step], pos)?;
                pos += step as u64;
                rem -= step;
            }
            Ok(())
        }

        fn file_len(&self) -> io::Result<u64> {
            Ok(self.file.metadata()?.len())
        }

        fn flush(&self) -> io::Result<()> {
            self.file.sync_data()
        }
    }
}

pub fn open_direct_layer_and_map(
    layer_path: &Path,
) -> io::Result<(
    Box<dyn RandomAccessFile>,
    Box<dyn RandomAccessFile>,
    Box<dyn RandomAccessFile>,
)> {
    #[cfg(windows)]
    {
        let fast = os_win::WinOverlappedFile::open(layer_path, false, true, false, false)?;
        let through = os_win::WinOverlappedFile::open(layer_path, false, true, true, false)?;
        let map_path = os_win::allocation_map_path_for_file(layer_path, fast.raw_handle())?;
        if let Some(parent) = map_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let store = os_win::WinOverlappedFile::open(&map_path, true, true, true, true)?;
        Ok((Box::new(fast), Box::new(through), Box::new(store)))
    }
    #[cfg(unix)]
    {
        let fast = os_unix::UnixRandomFile::open(layer_path, false)?;
        let through = os_unix::UnixRandomFile::open(layer_path, false)?;
        let map_path = fast.allocation_map_path(layer_path)?;
        if let Some(parent) = map_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let store = os_unix::UnixRandomFile::open(&map_path, true)?;
        Ok((Box::new(fast), Box::new(through), Box::new(store)))
    }
}
