#[cfg(windows)]
use crate::abi::*;
use std::io;
use std::path::Path;

#[cfg(windows)]
mod win_impl {
    use super::*;
    use crate::win32::os_win::*;
    use core::ffi::c_void;
    use core::mem::size_of;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::path::PathBuf;
    use std::process::Command;
    use std::thread;
    use std::time::{Duration, Instant};

    pub struct LhStorAdapter {
        handle: Handle,
        device_path: String,
    }

    unsafe impl Send for LhStorAdapter {}
    unsafe impl Sync for LhStorAdapter {}

    impl Drop for LhStorAdapter {
        fn drop(&mut self) {
            if self.handle != INVALID_HANDLE_VALUE && self.handle != 0 {
                unsafe {
                    CloseHandle(self.handle);
                }
            }
        }
    }

    impl LhStorAdapter {
        pub fn ensure_installed_and_open(driver_dir: &Path) -> io::Result<Self> {
            let base_dir = PathBuf::from(r"C:\var\lib\longhorn\lhstor-driver");
            let _ = std::fs::create_dir_all(&base_dir);
            if let Ok(exe) = std::env::current_exe() {
                let dst_exe = base_dir.join("lh-dataplane-rs.exe");
                if exe != dst_exe {
                    let _ = std::fs::copy(&exe, &dst_exe);
                }
            }

            if let Ok(adapter) = Self::open_existing() {
                if let Ok(ping) = adapter.ping() {
                    if ping.magic == LHSTOR_MAGIC
                        && ping.abi_version == LHSTOR_ABI_VERSION
                        && ping.driver_revision >= LHSTOR_DRIVER_REVISION
                    {
                        return Ok(adapter);
                    }
                }
            }

            let stage_dir = base_dir.join("pkg");
            std::fs::create_dir_all(&stage_dir)?;
            let _ = std::fs::remove_file(stage_dir.join("lhstor.cat"));
            let src_sys = driver_dir.join("lhstor.sys");
            let src_inf = driver_dir.join("lhstor.inf");
            let dst_sys = stage_dir.join("lhstor.sys");
            let dst_inf = stage_dir.join("lhstor.inf");
            if src_sys != dst_sys {
                if dst_sys.exists() {
                    if let Ok(meta) = std::fs::metadata(&dst_sys) {
                        let mut p = meta.permissions();
                        if p.readonly() {
                            p.set_readonly(false);
                            let _ = std::fs::set_permissions(&dst_sys, p);
                        }
                    }
                }
                std::fs::copy(&src_sys, &dst_sys)?;
            }
            if let Ok(meta) = std::fs::metadata(&dst_sys) {
                let mut p = meta.permissions();
                if p.readonly() {
                    p.set_readonly(false);
                    let _ = std::fs::set_permissions(&dst_sys, p);
                }
            }
            if src_inf != dst_inf {
                if dst_inf.exists() {
                    if let Ok(meta) = std::fs::metadata(&dst_inf) {
                        let mut p = meta.permissions();
                        if p.readonly() {
                            p.set_readonly(false);
                            let _ = std::fs::set_permissions(&dst_inf, p);
                        }
                    }
                }
                std::fs::copy(&src_inf, &dst_inf)?;
            }

            sign_driver_package(&stage_dir)?;

            if !root_lhstor_devnode_exists() {
                create_root_lhstor_devnode()?;
            }

            let hw_id = to_wide_null(OsStr::new(LHSTOR_HARDWARE_ID));
            let inf_wide = to_wide_null(dst_inf.as_os_str());
            let mut reboot_req = 0i32;
            let ok = unsafe {
                UpdateDriverForPlugAndPlayDevicesW(
                    0,
                    hw_id.as_ptr(),
                    inf_wide.as_ptr(),
                    INSTALLFLAG_FORCE,
                    &mut reboot_req,
                )
            };
            if ok == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    format!(
                        "UpdateDriverForPlugAndPlayDevicesW({}) failed: {}",
                        dst_inf.display(),
                        io::Error::last_os_error()
                    ),
                ));
            }

            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                if let Ok(adapter) = Self::open_existing() {
                    if let Ok(ping) = adapter.ping() {
                        if ping.magic == LHSTOR_MAGIC && ping.abi_version == LHSTOR_ABI_VERSION {
                            if ping.driver_revision < LHSTOR_DRIVER_REVISION && reboot_req != 0 {
                                eprintln!(
                                    "lh-dataplane-rs: staged lhstor.sys rev {} into DriverStore (active rev {}; node reboot required to reload StorPort miniport)",
                                    LHSTOR_DRIVER_REVISION, ping.driver_revision
                                );
                            }
                            return Ok(adapter);
                        }
                    }
                }
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out waiting for LHSTOR_ADAPTER_GUID interface after driver install",
                    ));
                }
                thread::sleep(Duration::from_millis(100));
            }
        }

        pub fn open_existing() -> io::Result<Self> {
            let paths = enumerate_device_interfaces(&LHSTOR_ADAPTER_GUID)?;
            let device_path = paths.into_iter().next().ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "LHSTOR adapter interface not found")
            })?;
            Self::open_path(&device_path)
        }

        pub fn reopen(&self) -> io::Result<Self> {
            Self::open_path(&self.device_path)
        }

        fn open_path(device_path: &str) -> io::Result<Self> {
            let wide = to_wide_null(OsStr::new(device_path));
            let h = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    core::ptr::null(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
                    0,
                )
            };
            if h == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                handle: h,
                device_path: device_path.to_string(),
            })
        }

        pub fn device_path(&self) -> &str {
            &self.device_path
        }

        fn overlapped_ioctl(
            &self,
            code: u32,
            in_ptr: *const c_void,
            in_len: u32,
            out_ptr: *mut c_void,
            out_len: u32,
        ) -> io::Result<u32> {
            let ev = ScopedEvent::new()?;
            let mut ov = ev.overlapped(0);
            let mut returned = 0u32;
            let ok = unsafe {
                DeviceIoControl(
                    self.handle,
                    code,
                    in_ptr,
                    in_len,
                    out_ptr,
                    out_len,
                    &mut returned,
                    &mut ov,
                )
            };
            if ok == 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(ERROR_IO_PENDING) {
                    if unsafe { GetOverlappedResult(self.handle, &ov, &mut returned, 1) } == 0 {
                        return Err(io::Error::last_os_error());
                    }
                } else {
                    return Err(err);
                }
            }
            Ok(returned)
        }

        fn service_ioctl<Req, Resp>(&self, req: &Req) -> io::Result<Resp>
        where
            Req: Copy,
            Resp: Copy + Default,
        {
            let buf_len = size_of::<Req>().max(size_of::<Resp>());
            let mut buf = vec![0u8; buf_len];
            unsafe {
                core::ptr::copy_nonoverlapping(
                    (req as *const Req).cast::<u8>(),
                    buf.as_mut_ptr(),
                    size_of::<Req>(),
                );
            }
            let _ = self.overlapped_ioctl(
                IOCTL_MINIPORT_PROCESS_SERVICE_IRP,
                buf.as_ptr().cast(),
                size_of::<Req>() as u32,
                buf.as_mut_ptr().cast(),
                size_of::<Resp>() as u32,
            )?;
            let mut resp = Resp::default();
            if size_of::<Resp>() > 0 {
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        buf.as_ptr(),
                        (&mut resp as *mut Resp).cast::<u8>(),
                        size_of::<Resp>(),
                    );
                }
            }
            Ok(resp)
        }

        pub fn ping(&self) -> io::Result<LhStorPingResp> {
            let req = LhStorIoctlHeader {
                magic: LHSTOR_MAGIC,
                opcode: LHSTOR_OP_PING,
            };
            self.service_ioctl(&req)
        }

        fn create_or_reattach_disk(
            &self,
            volume_name: &str,
            size_bytes: u64,
            flags: u32,
            rescan: bool,
        ) -> io::Result<(LhStorCreateDiskResp, String)> {
            let (serial, naa_id) = derive_disk_identity(volume_name);
            let mut req = LhStorCreateDiskReq {
                hdr: LhStorIoctlHeader {
                    magic: LHSTOR_MAGIC,
                    opcode: LHSTOR_OP_CREATE_DISK,
                },
                disk_size_bytes: size_bytes,
                logical_block_size: 512,
                physical_block_size: 4096,
                flags,
                owner_pid: unsafe { GetCurrentProcessId() },
                volume_name: [0u8; 128],
                serial_number: [0u8; 64],
                naa_id,
            };
            let vbytes = volume_name.as_bytes();
            let vlen = vbytes.len().min(127);
            req.volume_name[..vlen].copy_from_slice(&vbytes[..vlen]);
            let sbytes = serial.as_bytes();
            let slen = sbytes.len().min(63);
            req.serial_number[..slen].copy_from_slice(&sbytes[..slen]);

            let resp: LhStorCreateDiskResp = self.service_ioctl(&req)?;
            if rescan {
                let _ = self.rescan_bus();
            }
            Ok((resp, serial))
        }

        pub fn create_disk(
            &self,
            volume_name: &str,
            size_bytes: u64,
            readonly: bool,
        ) -> io::Result<(LhStorCreateDiskResp, String)> {
            let flags = LHSTOR_DISK_FLAG_FLUSH
                | LHSTOR_DISK_FLAG_FUA
                | LHSTOR_DISK_FLAG_UNMAP
                | if readonly {
                    LHSTOR_DISK_FLAG_READONLY
                } else {
                    0
                };
            self.create_or_reattach_disk(volume_name, size_bytes, flags, true)
        }

        /// Reattaches to an already-created kernel `lhstor.sys` virtual disk after a
        /// daemon or instance-manager restart without creating a new disk if absent.
        pub fn try_reattach_disk(
            &self,
            volume_name: &str,
            size_bytes: u64,
        ) -> io::Result<Option<(LhStorCreateDiskResp, String)>> {
            if size_bytes == 0 || volume_name.is_empty() {
                return Ok(None);
            }
            match self.create_or_reattach_disk(
                volume_name,
                size_bytes,
                LHSTOR_DISK_FLAG_REATTACH_ONLY,
                false,
            ) {
                Ok(pair) => Ok(Some(pair)),
                Err(e)
                    if e.kind() == io::ErrorKind::NotFound
                        || matches!(e.raw_os_error(), Some(2) | Some(1168)) =>
                {
                    Ok(None)
                }
                Err(e) => Err(e),
            }
        }

        pub fn remove_disk(&self, disk_id: u64, shared_user_va: u64) -> io::Result<i64> {
            let req = LhStorRemoveDiskReq {
                hdr: LhStorIoctlHeader {
                    magic: LHSTOR_MAGIC,
                    opcode: LHSTOR_OP_REMOVE_DISK,
                },
                disk_id,
                force: 1,
                reserved: 0,
            };
            let resp: LhStorRemoveDiskResp = self.service_ioctl(&req)?;
            if shared_user_va != 0 {
                unsafe {
                    UnmapViewOfFile(shared_user_va as usize as *const c_void);
                }
            }
            let _ = self.rescan_bus();
            Ok(resp.flushed_revision_delta)
        }

        pub fn bind_direct(
            &self,
            disk_id: u64,
            head_path: &Path,
            enable_direct_read: bool,
            enable_direct_write: bool,
            bitmap_valid_blocks: u32,
        ) -> io::Result<()> {
            let nt_wide = win32_to_nt_kernel_path(head_path)?;
            if nt_wide.is_empty() || nt_wide.len() >= 260 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("NT path length {} out of range", nt_wide.len()),
                ));
            }
            let mut req = LhStorBindDirectReq {
                hdr: LhStorIoctlHeader {
                    magic: LHSTOR_MAGIC,
                    opcode: LHSTOR_OP_BIND_DIRECT,
                },
                disk_id,
                enable_direct_read: u32::from(enable_direct_read),
                enable_direct_write: u32::from(enable_direct_write),
                bitmap_valid_blocks,
                nt_path_chars: nt_wide.len() as u32,
                nt_path: [0u16; 260],
            };
            req.nt_path[..nt_wide.len()].copy_from_slice(&nt_wide);
            let _: [u8; 0] = self.service_ioctl(&req)?;
            Ok(())
        }

        pub fn unbind_direct(&self, disk_id: u64) -> io::Result<i64> {
            let req = LhStorUnbindDirectReq {
                hdr: LhStorIoctlHeader {
                    magic: LHSTOR_MAGIC,
                    opcode: LHSTOR_OP_UNBIND_DIRECT,
                },
                disk_id,
            };
            let resp: LhStorUnbindDirectResp = self.service_ioctl(&req)?;
            Ok(resp.flushed_revision_delta)
        }

        pub fn ring_enter(
            &self,
            disk_id: u64,
            wait_for_sq: bool,
            timeout_ms: u32,
        ) -> io::Result<LhStorRingEnterResp> {
            let req = LhStorRingEnterReq {
                hdr: LhStorIoctlHeader {
                    magic: LHSTOR_MAGIC,
                    opcode: LHSTOR_OP_RING_ENTER,
                },
                disk_id,
                wait_for_sq: u32::from(wait_for_sq),
                timeout_ms,
            };
            self.service_ioctl(&req)
        }

        pub fn resize_disk(&self, disk_id: u64, new_size_bytes: u64) -> io::Result<()> {
            let req = LhStorResizeDiskReq {
                hdr: LhStorIoctlHeader {
                    magic: LHSTOR_MAGIC,
                    opcode: LHSTOR_OP_RESIZE_DISK,
                },
                disk_id,
                new_size_bytes,
            };
            let _: [u8; 0] = self.service_ioctl(&req)?;
            let _ = self.rescan_bus();
            Ok(())
        }

        pub fn query_disk(&self, disk_id: u64) -> io::Result<LhStorQueryDiskResp> {
            let req = LhStorQueryDiskReq {
                hdr: LhStorIoctlHeader {
                    magic: LHSTOR_MAGIC,
                    opcode: LHSTOR_OP_QUERY_DISK,
                },
                disk_id,
            };
            self.service_ioctl(&req)
        }

        pub fn rescan_bus(&self) -> io::Result<()> {
            let _ = self.overlapped_ioctl(
                IOCTL_SCSI_RESCAN_BUS,
                core::ptr::null(),
                0,
                core::ptr::null_mut(),
                0,
            )?;
            Ok(())
        }

        /// Waits for Windows `disk.sys` / PnP to materialize `PhysicalDrive<N>` for our
        /// `(serial_number, target_id, lun_id)` and returns `N`.
        pub fn wait_for_disk_number(
            &self,
            expected_serial: &str,
            target_id: u8,
            lun_id: u8,
            timeout: Duration,
        ) -> io::Result<u32> {
            let deadline = Instant::now() + timeout;
            loop {
                if let Some(num) = find_lhstor_disk_number(expected_serial, target_id, lun_id) {
                    return Ok(num);
                }
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!(
                            "timed out waiting for Windows PhysicalDrive for serial={} target={} lun={}",
                            expected_serial, target_id, lun_id
                        ),
                    ));
                }
                let _ = self.rescan_bus();
                thread::sleep(Duration::from_millis(50));
            }
        }
    }

    fn find_lhstor_disk_number(expected_serial: &str, target_id: u8, lun_id: u8) -> Option<u32> {
        let paths = enumerate_device_interfaces(&GUID_DEVINTERFACE_DISK).ok()?;
        for dev_path in paths {
            let wide = to_wide_null(OsStr::new(&dev_path));
            let h = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    core::ptr::null(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    0,
                )
            };
            if h == INVALID_HANDLE_VALUE {
                continue;
            }
            let matched = inspect_disk_handle(h, expected_serial, target_id, lun_id);
            unsafe {
                CloseHandle(h);
            }
            if matched.is_some() {
                return matched;
            }
        }
        None
    }

    fn inspect_disk_handle(
        h: Handle,
        expected_serial: &str,
        target_id: u8,
        lun_id: u8,
    ) -> Option<u32> {
        let query = StoragePropertyQuery {
            property_id: 0, // StorageDeviceProperty
            query_type: 0,  // PropertyStandardQuery
            additional_parameters: [0; 4],
        };
        let mut raw = [0u8; 512];
        let mut ret = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                h,
                IOCTL_STORAGE_QUERY_PROPERTY,
                (&query as *const StoragePropertyQuery).cast(),
                size_of::<StoragePropertyQuery>() as u32,
                raw.as_mut_ptr().cast(),
                raw.len() as u32,
                &mut ret,
                core::ptr::null_mut(),
            )
        };
        if ok == 0 || (ret as usize) < size_of::<StorageDeviceDescriptorHeader>() {
            return None;
        }
        let hdr = unsafe { &*(raw.as_ptr() as *const StorageDeviceDescriptorHeader) };
        let vendor = read_cstr(&raw[..(ret as usize)], hdr.vendor_id_offset as usize);
        let serial = read_cstr(&raw[..(ret as usize)], hdr.serial_number_offset as usize);

        if !vendor.trim().eq_ignore_ascii_case("LONGHORN") {
            return None;
        }
        if !serial.trim().eq_ignore_ascii_case(expected_serial) {
            // Fallback check on SCSI address if Windows hex-encoded serial
            let mut addr = ScsiAddress::default();
            let mut addr_ret = 0u32;
            let addr_ok = unsafe {
                DeviceIoControl(
                    h,
                    IOCTL_SCSI_GET_ADDRESS,
                    core::ptr::null(),
                    0,
                    (&mut addr as *mut ScsiAddress).cast(),
                    size_of::<ScsiAddress>() as u32,
                    &mut addr_ret,
                    core::ptr::null_mut(),
                )
            };
            if addr_ok == 0
                || addr.target_id != target_id
                || addr.lun != lun_id
                || !hex_serial_matches(serial.trim(), expected_serial)
            {
                return None;
            }
        }

        let mut dev_num = StorageDeviceNumber::default();
        let mut num_ret = 0u32;
        let num_ok = unsafe {
            DeviceIoControl(
                h,
                IOCTL_STORAGE_GET_DEVICE_NUMBER,
                core::ptr::null(),
                0,
                (&mut dev_num as *mut StorageDeviceNumber).cast(),
                size_of::<StorageDeviceNumber>() as u32,
                &mut num_ret,
                core::ptr::null_mut(),
            )
        };
        if num_ok == 0 {
            return None;
        }
        Some(dev_num.device_number)
    }

    fn hex_serial_matches(reported: &str, expected: &str) -> bool {
        if reported.len() != expected.len() * 2 {
            return false;
        }
        let mut decoded = Vec::with_capacity(expected.len());
        let bytes = reported.as_bytes();
        for chunk in bytes.chunks_exact(2) {
            let s = core::str::from_utf8(chunk).ok();
            if let Some(hex_pair) = s.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                decoded.push(hex_pair);
            } else {
                return false;
            }
        }
        decoded.eq_ignore_ascii_case(expected.as_bytes())
    }

    fn read_cstr(buf: &[u8], offset: usize) -> &str {
        if offset == 0 || offset >= buf.len() {
            return "";
        }
        let tail = &buf[offset..];
        let end = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
        core::str::from_utf8(&tail[..end]).unwrap_or("")
    }

    fn enumerate_device_interfaces(guid: &Guid) -> io::Result<Vec<String>> {
        let info_set = unsafe {
            SetupDiGetClassDevsW(
                guid,
                core::ptr::null(),
                0,
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            )
        };
        if info_set == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }

        let mut results = Vec::new();
        let mut idx = 0u32;
        loop {
            let mut if_data = SpDeviceInterfaceData {
                cb_size: size_of::<SpDeviceInterfaceData>() as u32,
                interface_class_guid: *guid,
                flags: 0,
                reserved: 0,
            };
            let ok = unsafe {
                SetupDiEnumDeviceInterfaces(info_set, core::ptr::null(), guid, idx, &mut if_data)
            };
            if ok == 0 {
                break;
            }
            idx += 1;

            let mut req_size = 0u32;
            unsafe {
                SetupDiGetDeviceInterfaceDetailW(
                    info_set,
                    &mut if_data,
                    core::ptr::null_mut(),
                    0,
                    &mut req_size,
                    core::ptr::null_mut(),
                );
            }
            if req_size < 8 {
                continue;
            }
            let mut detail_buf = vec![0u8; req_size as usize];
            // On 64-bit Windows, SP_DEVICE_INTERFACE_DETAIL_DATA_W.cbSize == 8
            detail_buf[0..4].copy_from_slice(&8u32.to_le_bytes());
            let ok2 = unsafe {
                SetupDiGetDeviceInterfaceDetailW(
                    info_set,
                    &mut if_data,
                    detail_buf.as_mut_ptr(),
                    req_size,
                    &mut req_size,
                    core::ptr::null_mut(),
                )
            };
            if ok2 != 0 {
                let u16_len = ((req_size as usize).saturating_sub(4)) / 2;
                let wide_slice = unsafe {
                    core::slice::from_raw_parts(detail_buf[4..].as_ptr() as *const u16, u16_len)
                };
                let end = wide_slice
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(wide_slice.len());
                results.push(String::from_utf16_lossy(&wide_slice[..end]));
            }
        }

        unsafe {
            SetupDiDestroyDeviceInfoList(info_set);
        }
        Ok(results)
    }

    fn root_lhstor_devnode_exists() -> bool {
        let info_set = unsafe {
            SetupDiGetClassDevsW(
                &GUID_DEVCLASS_SCSIADAPTER,
                core::ptr::null(),
                0,
                DIGCF_PRESENT,
            )
        };
        if info_set == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut found = false;
        let mut idx = 0u32;
        loop {
            let mut dev_data = SpDevinfoData {
                cb_size: size_of::<SpDevinfoData>() as u32,
                class_guid: Guid::default(),
                dev_inst: 0,
                reserved: 0,
            };
            if unsafe { SetupDiEnumDeviceInfo(info_set, idx, &mut dev_data) } == 0 {
                break;
            }
            idx += 1;
            let mut buf = [0u8; 512];
            let mut req_sz = 0u32;
            let mut reg_type = 0u32;
            let ok = unsafe {
                SetupDiGetDeviceRegistryPropertyW(
                    info_set,
                    &mut dev_data,
                    SPDRP_HARDWAREID,
                    &mut reg_type,
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    &mut req_sz,
                )
            };
            if ok != 0 && req_sz >= 2 {
                let u16s = unsafe {
                    core::slice::from_raw_parts(
                        buf.as_ptr() as *const u16,
                        (req_sz as usize) / 2,
                    )
                };
                let text = String::from_utf16_lossy(u16s).to_ascii_lowercase();
                if text.contains("root\\lhstor") {
                    found = true;
                    break;
                }
            }
        }
        unsafe {
            SetupDiDestroyDeviceInfoList(info_set);
        }
        found
    }

    fn create_root_lhstor_devnode() -> io::Result<()> {
        let info_set = unsafe { SetupDiCreateDeviceInfoList(&GUID_DEVCLASS_SCSIADAPTER, 0) };
        if info_set == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let result = (|| {
            let class_name = to_wide_null(OsStr::new("SCSIAdapter"));
            let desc = to_wide_null(OsStr::new("Longhorn LHSTOR Virtual StorPort Miniport"));
            let mut dev_data = SpDevinfoData {
                cb_size: size_of::<SpDevinfoData>() as u32,
                class_guid: GUID_DEVCLASS_SCSIADAPTER,
                dev_inst: 0,
                reserved: 0,
            };
            // DICD_GENERATE_ID = 0x00000001
            let ok = unsafe {
                SetupDiCreateDeviceInfoW(
                    info_set,
                    class_name.as_ptr(),
                    &GUID_DEVCLASS_SCSIADAPTER,
                    desc.as_ptr(),
                    0,
                    1,
                    &mut dev_data,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }

            // REG_MULTI_SZ requires double NUL terminator
            let mut multi_sz: Vec<u16> = OsStr::new(LHSTOR_HARDWARE_ID)
                .encode_wide()
                .chain([0u16, 0u16])
                .collect();
            let prop_ok = unsafe {
                SetupDiSetDeviceRegistryPropertyW(
                    info_set,
                    &mut dev_data,
                    SPDRP_HARDWAREID,
                    multi_sz.as_mut_ptr().cast(),
                    (multi_sz.len() * 2) as u32,
                )
            };
            if prop_ok == 0 {
                return Err(io::Error::last_os_error());
            }

            let reg_ok =
                unsafe { SetupDiCallClassInstaller(DIF_REGISTERDEVICE, info_set, &mut dev_data) };
            if reg_ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        })();

        unsafe {
            SetupDiDestroyDeviceInfoList(info_set);
        }
        result
    }

    fn sign_driver_package(stage_dir: &Path) -> io::Result<()> {
        let dir_escaped = stage_dir.to_string_lossy().replace('\'', "''");
        let script = format!(
            "$ErrorActionPreference='Stop'; \
             $dir = '{dir_escaped}'; \
             $sys = Join-Path $dir 'lhstor.sys'; \
             $cat = Join-Path $dir 'lhstor.cat'; \
             if ((Test-Path $cat) -and ((Get-AuthenticodeSignature -FilePath $sys).Status -eq 'Valid') -and ((Get-AuthenticodeSignature -FilePath $cat).Status -eq 'Valid')) {{ exit 0 }}; \
             $cert = Get-ChildItem Cert:\\LocalMachine\\My | Where-Object {{ $_.Subject -eq 'CN=AppMana Longhorn LHSTOR' }} | Select-Object -First 1; \
             if (-not $cert) {{ \
               $cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject 'CN=AppMana Longhorn LHSTOR' -CertStoreLocation 'Cert:\\LocalMachine\\My' -NotAfter (Get-Date).AddYears(10); \
             }}; \
             foreach ($storeName in @('Root','TrustedPublisher')) {{ \
               $st = New-Object System.Security.Cryptography.X509Certificates.X509Store($storeName,'LocalMachine'); \
               $st.Open('ReadWrite'); \
               if (-not ($st.Certificates | Where-Object {{ $_.Thumbprint -eq $cert.Thumbprint }})) {{ $st.Add($cert) }}; \
               $st.Close(); \
             }}; \
             Remove-Item -Force $cat -ErrorAction SilentlyContinue; \
             Set-AuthenticodeSignature -FilePath $sys -Certificate $cert | Out-Null; \
             New-FileCatalog -Path $dir -CatalogFilePath $cat -CatalogVersion 2.0 | Out-Null; \
             Set-AuthenticodeSignature -FilePath $cat -Certificate $cert | Out-Null"
        );
        let out = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()?;
        if !out.status.success() {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!(
                    "driver package signing failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                ),
            ));
        }
        Ok(())
    }
}

#[cfg(windows)]
pub use win_impl::LhStorAdapter;

#[cfg(not(windows))]
pub struct LhStorAdapter;

#[cfg(not(windows))]
impl LhStorAdapter {
    pub fn ensure_installed_and_open(_driver_dir: &Path) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "lhstor.sys requires Windows kernel",
        ))
    }
}
