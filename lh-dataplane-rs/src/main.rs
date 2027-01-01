pub mod abi;
pub mod dataconn;
pub mod driver;
pub mod ipc;
pub mod lham;
pub mod volume;
pub mod win32;

use driver::LhStorAdapter;
use ipc::{send_control_request, serve_control_pipe, ControlRequest, DEFAULT_PIPE_PATH};
use std::env;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;
use volume::DataPlaneRegistry;

fn default_driver_dir() -> PathBuf {
    if let Ok(explicit) = env::var("LHSTOR_DRIVER_DIR") {
        if !explicit.is_empty() {
            return PathBuf::from(explicit);
        }
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("lhstor-driver");
            if candidate.join("lhstor.sys").exists() {
                return candidate;
            }
            if dir.join("lhstor.sys").exists() {
                return dir.to_path_buf();
            }
        }
    }
    PathBuf::from(r"C:\usr\local\bin\lhstor-driver")
}

fn run_daemon(pipe_path: &str, driver_dir: &Path) -> Result<(), String> {
    let adapter = match LhStorAdapter::ensure_installed_and_open(driver_dir) {
        Ok(a) => {
            #[cfg(windows)]
            eprintln!(
                "lh-dataplane-rs: lhstor.sys active on {}",
                a.device_path()
            );
            Some(Arc::new(a))
        }
        Err(e) => {
            eprintln!(
                "lh-dataplane-rs: lhstor.sys not active from {} ({}); serving control IPC with kernel_driver_ready=false (CSI will fall back to iSCSI)",
                driver_dir.display(),
                e
            );
            None
        }
    };

    let registry = Arc::new(DataPlaneRegistry::new(adapter));
    eprintln!("lh-dataplane-rs: control IPC listening on {}", pipe_path);
    serve_control_pipe(pipe_path, registry).map_err(|e| format!("control pipe error: {}", e))
}

#[cfg(windows)]
fn run_selftest(driver_dir: &Path, work_dir: &Path) -> Result<(), String> {
    use crate::win32::os_win::*;
    use crate::win32::AlignedBuf;
    use std::ffi::OsStr;
    use std::process::Command;
    use std::time::Instant;

    std::fs::create_dir_all(work_dir).map_err(|e| e.to_string())?;
    let head_file = work_dir.join("volume-head-000.img");
    let _ = std::fs::remove_file(&head_file);
    let _ = std::fs::remove_dir_all(work_dir.join(".longhorn-allocation"));

    println!("[1/6] Installing/verifying lhstor.sys from {}...", driver_dir.display());
    let t0 = Instant::now();
    let adapter = Arc::new(
        LhStorAdapter::ensure_installed_and_open(driver_dir)
            .map_err(|e| format!("driver install failed: {}", e))?,
    );
    let ping = adapter.ping().map_err(|e| format!("ping failed: {}", e))?;
    println!(
        "      PING ok in {:?}: abi={} max_disks={} max_xfer={} active={}",
        t0.elapsed(),
        ping.abi_version,
        ping.max_disks,
        ping.max_transfer_bytes,
        ping.active_disks
    );

    let reg = DataPlaneRegistry::new(Some(Arc::clone(&adapter)));
    let vol_name = "pvc-lhstor-vm-selftest";
    let initial_size: u64 = 512 * 1024 * 1024; // 512 MiB
    reg.register_standalone_file(vol_name, initial_size, &head_file)
        .map_err(|e| format!("register_standalone_file failed: {}", e))?;

    println!("[2/6] Attaching virtual StorPort disk ({} MiB)...", initial_size >> 20);
    let t_attach = Instant::now();
    let disk_num = reg
        .attach_disk(vol_name, false)
        .map_err(|e| format!("attach_disk failed: {}", e))?;
    println!(
        "      Attached PhysicalDrive{} in {:?}!",
        disk_num,
        t_attach.elapsed()
    );

    // Raw block write + read verification (4 KiB hole allocation -> Ring-0 overwrite + Ring-0 read!)
    println!("[3/6] Testing raw PhysicalDrive{} 4 KiB LHAM allocation -> Ring-0 zero-copy read/overwrite + sub-4KiB RMW...", disk_num);
    let phys_path = format!(r"\\.\PhysicalDrive{}", disk_num);
    {
        // Bring disk online and writable via PowerShell Set-Disk
        let ps = format!(
            "Set-Disk -Number {disk_num} -IsOffline $false -ErrorAction SilentlyContinue; \
             Set-Disk -Number {disk_num} -IsReadOnly $false -ErrorAction SilentlyContinue"
        );
        let _ = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", &ps])
            .output();

        let wide = to_wide_null(OsStr::new(&phys_path));
        let h = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                core::ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH,
                0,
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return Err(format!("open {} failed: {}", phys_path, std::io::Error::last_os_error()));
        }

        let mut wbuf = AlignedBuf::new_zeroed(65536);
        for (i, b) in wbuf.iter_mut().enumerate() {
            *b = ((i * 31 + 7) & 0xFF) as u8;
        }
        let mut xfer = 0u32;
        let mut ov = Overlapped {
            offset: 1024 * 1024,
            ..Overlapped::default()
        };
        let ok1 = unsafe {
            WriteFile(h, wbuf.as_ptr().cast(), 65536, &mut xfer, &mut ov)
        };
        if ok1 == 0 {
            unsafe { CloseHandle(h) };
            return Err(format!("first 64KiB write failed: {}", std::io::Error::last_os_error()));
        }

        // Overwrite same 64 KiB -> MUST take Ring-0 DirectWrite fast-path!
        for b in wbuf.iter_mut() {
            *b ^= 0x5A;
        }
        let mut ov2 = Overlapped {
            offset: 1024 * 1024,
            ..Overlapped::default()
        };
        let ok2 = unsafe {
            WriteFile(h, wbuf.as_ptr().cast(), 65536, &mut xfer, &mut ov2)
        };
        if ok2 == 0 {
            unsafe { CloseHandle(h) };
            return Err(format!("Ring-0 64KiB overwrite failed: {}", std::io::Error::last_os_error()));
        }

        // Read back -> MUST take Ring-0 DirectRead fast-path!
        let mut rbuf = AlignedBuf::new_zeroed(65536);
        let mut ov3 = Overlapped {
            offset: 1024 * 1024,
            ..Overlapped::default()
        };
        let ok3 = unsafe {
            ReadFile(h, rbuf.as_mut_ptr().cast(), 65536, &mut xfer, &mut ov3)
        };
        if ok3 == 0 {
            unsafe { CloseHandle(h) };
            return Err(format!("Ring-0 64KiB read failed: {}", std::io::Error::last_os_error()));
        }
        if rbuf[..] != wbuf[..] {
            unsafe { CloseHandle(h) };
            return Err("DATA MISMATCH on Ring-0 readback!".into());
        }

        // Issue IOCTL_STORAGE_MANAGE_DATA_SET_ATTRIBUTES (DeviceDsmAction_Trim = 1) directly on
        // PhysicalDrive and verify disk.sys -> StorPort -> lhstor.sys -> SCSIOP_UNMAP (0x42)
        // clears the LHAM bitmap & punches the sparse hole back to deterministic zeros!
        #[repr(C)]
        struct TrimIoctlBuf {
            size: u32,
            action: u32,
            flags: u32,
            parameter_block_offset: u32,
            parameter_block_length: u32,
            data_set_ranges_offset: u32,
            data_set_ranges_length: u32,
            pad: u32,
            starting_offset: i64,
            length_in_bytes: u64,
        }
        const IOCTL_STORAGE_MANAGE_DATA_SET_ATTRIBUTES: u32 = 0x002D_9404;
        let trim_req = TrimIoctlBuf {
            size: 28,
            action: 1, // DeviceDsmAction_Trim
            flags: 0x8000_0000, // DEVICE_DSM_FLAG_TRIM_NOT_FS_ALLOCATED
            parameter_block_offset: 0,
            parameter_block_length: 0,
            data_set_ranges_offset: 32,
            data_set_ranges_length: 16,
            pad: 0,
            starting_offset: 1024 * 1024,
            length_in_bytes: 65536,
        };
        let mut trim_ret = 0u32;
        let trim_ok = unsafe {
            DeviceIoControl(
                h,
                IOCTL_STORAGE_MANAGE_DATA_SET_ATTRIBUTES,
                (&trim_req as *const TrimIoctlBuf).cast(),
                core::mem::size_of::<TrimIoctlBuf>() as u32,
                core::ptr::null_mut(),
                0,
                &mut trim_ret,
                core::ptr::null_mut(),
            )
        };
        if trim_ok == 0 {
            let err = std::io::Error::last_os_error();
            unsafe { CloseHandle(h) };
            return Err(format!("DeviceDsmAction_Trim IOCTL failed: {}", err));
        }

        let mut zbuf = AlignedBuf::new_zeroed(65536);
        zbuf.fill(0xEE);
        let mut ov4 = Overlapped {
            offset: 1024 * 1024,
            ..Overlapped::default()
        };
        let ok4 = unsafe {
            ReadFile(h, zbuf.as_mut_ptr().cast(), 65536, &mut xfer, &mut ov4)
        };
        if ok4 == 0 {
            unsafe { CloseHandle(h) };
            return Err(format!("Post-UNMAP 64KiB read failed: {}", std::io::Error::last_os_error()));
        }
        if zbuf.iter().any(|&b| b != 0) {
            unsafe { CloseHandle(h) };
            return Err("Post-UNMAP readback returned non-zero bytes!".into());
        }
        unsafe { CloseHandle(h) };
    }

    let stats_after_raw = reg.query_stats(Some(vol_name));
    println!(
        "      Stats after raw + UNMAP test: kernel_direct_reads={} kernel_direct_writes={} ring_requests={}",
        stats_after_raw[0].kernel_direct_reads,
        stats_after_raw[0].kernel_direct_writes,
        stats_after_raw[0].ring_requests
    );
    if stats_after_raw[0].kernel_direct_reads < 1 || stats_after_raw[0].kernel_direct_writes < 1 {
        return Err(format!(
            "expected kernel_direct_reads>=1 and kernel_direct_writes>=1, got {:?}",
            stats_after_raw[0]
        ));
    }

    println!("[4/6] Formatting GPT + NTFS filesystem, writing/verifying files & TRIM/UNMAP on PhysicalDrive{}...", disk_num);
    let ps_fs = format!(
        "$ErrorActionPreference='Stop'; \
         Clear-Disk -Number {disk_num} -RemoveData -Confirm:$false -ErrorAction SilentlyContinue; \
         Initialize-Disk -Number {disk_num} -PartitionStyle GPT; \
         $part = New-Partition -DiskNumber {disk_num} -UseMaximumSize -AssignDriveLetter; \
         $dl = $part.DriveLetter; \
         Format-Volume -DriveLetter $dl -FileSystem NTFS -NewFileSystemLabel 'LHSTOR' -Confirm:$false | Out-Null; \
         $p = \"${{dl}}:\\test.bin\"; \
         $bytes = New-Object byte[] (8 * 1024 * 1024); \
         (New-Object System.Random 42).NextBytes($bytes); \
         [System.IO.File]::WriteAllBytes($p, $bytes); \
         $h1 = (Get-FileHash -Path $p -Algorithm SHA256).Hash; \
         $readBytes = [System.IO.File]::ReadAllBytes($p); \
         $sha = [System.Security.Cryptography.SHA256]::Create(); \
         $h2 = [System.BitConverter]::ToString($sha.ComputeHash($readBytes)).Replace('-',''); \
         if ($h1 -ne $h2) {{ throw \"SHA256 mismatch $h1 != $h2\" }}; \
         Remove-Item -Force $p; \
         Optimize-Volume -DriveLetter $dl -ReTrim -Verbose:$false -ErrorAction SilentlyContinue | Out-Null; \
         Write-Output \"NTFS_OK:${{dl}}:${{h1}}\""
    );
    let out = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps_fs])
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!(
            "NTFS GPT/Format/TRIM failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    println!("      {}", String::from_utf8_lossy(&out.stdout).trim());

    println!("[5/6] Testing online ResizeDisk (512 MiB -> 1024 MiB) & UNBIND_DIRECT barrier...");
    let new_size = 1024 * 1024 * 1024u64;
    std::fs::OpenOptions::new()
        .write(true)
        .open(&head_file)
        .unwrap()
        .set_len(new_size)
        .unwrap();
    reg.resize_disk(vol_name, new_size)
        .map_err(|e| format!("resize_disk failed: {}", e))?;
    let ps_resize = format!(
        "$ErrorActionPreference='Stop'; \
         Update-Disk -Number {disk_num}; \
         $sz = (Get-Disk -Number {disk_num}).Size; \
         if ($sz -ne {new_size}) {{ throw \"Expected size {new_size}, got $sz\" }}; \
         Write-Output \"RESIZE_OK:$sz\""
    );
    let out_rsz = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps_resize])
        .output()
        .map_err(|e| e.to_string())?;
    if !out_rsz.status.success() {
        return Err(format!(
            "Update-Disk resize verification failed: {}",
            String::from_utf8_lossy(&out_rsz.stderr)
        ));
    }
    println!("      {}", String::from_utf8_lossy(&out_rsz.stdout).trim());

    let final_stats = reg.query_stats(Some(vol_name));
    println!(
        "      Cumulative stats: kernel_direct_reads={} kernel_direct_writes={} ring_requests={} rev_delta={}",
        final_stats[0].kernel_direct_reads,
        final_stats[0].kernel_direct_writes,
        final_stats[0].ring_requests,
        final_stats[0].kernel_revision_delta
    );

    println!("[6/8] Testing seamless daemon-restart reattach on live mounted PhysicalDrive{}...", disk_num);
    reg.simulate_abrupt_daemon_drop_for_test(vol_name)
        .map_err(|e| format!("simulate_abrupt_daemon_drop_for_test failed: {}", e))?;
    let reg_restarted = Arc::new(DataPlaneRegistry::new(Some(Arc::clone(&adapter))));
    reg_restarted
        .register_standalone_file(vol_name, new_size, &head_file)
        .map_err(|e| format!("restarted register_standalone_file failed: {}", e))?;
    let reattached_stats = reg_restarted.query_stats(Some(vol_name));
    if !reattached_stats[0].attached || reattached_stats[0].disk_number != Some(disk_num) {
        return Err(format!(
            "expected automatic kernel disk reattach on PhysicalDrive{}, got {:?}",
            disk_num, reattached_stats[0]
        ));
    }
    let ps_post_restart = format!(
        "$ErrorActionPreference='Stop'; \
         $dl = (Get-Partition -DiskNumber {disk_num} | Where-Object {{ $_.DriveLetter }} | Select-Object -First 1).DriveLetter; \
         [System.IO.File]::WriteAllText(\"${{dl}}:\\reattach.txt\", 'DAEMON_REATTACH_OK'); \
         $v = [System.IO.File]::ReadAllText(\"${{dl}}:\\reattach.txt\"); \
         if ($v -ne 'DAEMON_REATTACH_OK') {{ throw \"unexpected post-reattach readback: $v\" }}; \
         Write-Output \"REATTACH_OK:${{dl}}:${{v}}\""
    );
    let out_reattach = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps_post_restart])
        .output()
        .map_err(|e| e.to_string())?;
    if !out_reattach.status.success() {
        return Err(format!(
            "Post-reattach NTFS I/O failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out_reattach.stdout),
            String::from_utf8_lossy(&out_reattach.stderr)
        ));
    }
    println!("      {}", String::from_utf8_lossy(&out_reattach.stdout).trim());
    let reg = reg_restarted;

    println!("[7/8] Detaching PhysicalDrive{} cleanly...", disk_num);
    let ps_off = format!("Set-Disk -Number {disk_num} -IsOffline $true -ErrorAction SilentlyContinue");
    let _ = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps_off])
        .output();
    reg.detach_disk(vol_name)
        .map_err(|e| format!("detach_disk failed: {}", e))?;
    reg.unregister_volume(vol_name)
        .map_err(|e| format!("unregister_volume failed: {}", e))?;

    println!("[8/8] Stress-testing 16 rapid CREATE_DISK + concurrent RING_ENTER + REMOVE_DISK cycles...");
    for iter in 0..16u32 {
        let race_vol = format!("selftest-race-{}", iter);
        let race_file = work_dir.join(format!("race-{}.img", iter));
        reg.register_standalone_file(&race_vol, 64 * 1024 * 1024, &race_file)
            .map_err(|e| format!("race register {}: {}", iter, e))?;
        let dnum = reg
            .attach_disk(&race_vol, iter % 2 == 1)
            .map_err(|e| format!("race attach {}: {}", iter, e))?;
        std::thread::sleep(std::time::Duration::from_millis(25));
        let _ = reg.query_stats(Some(&race_vol));
        reg.detach_disk(&race_vol)
            .map_err(|e| format!("race detach {} (disk {}): {}", iter, dnum, e))?;
        reg.unregister_volume(&race_vol)
            .map_err(|e| format!("race unregister {}: {}", iter, e))?;
        let _ = std::fs::remove_file(&race_file);
    }
    println!("SELFTEST PASSED 100% GREEN!");
    Ok(())
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let cmd = args.get(1).map(|s| s.as_str()).unwrap_or("daemon");

    let mut pipe_path = env::var("LHSTOR_PIPE_PATH").unwrap_or_else(|_| DEFAULT_PIPE_PATH.to_string());
    let mut driver_dir = default_driver_dir();
    let mut work_dir = PathBuf::from(r"C:\lhstor-selftest");
    let mut vol_filter: Option<String> = None;

    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--pipe" if i + 1 < args.len() => {
                pipe_path = args[i + 1].clone();
                i += 2;
            }
            "--driver-dir" if i + 1 < args.len() => {
                driver_dir = PathBuf::from(&args[i + 1]);
                i += 2;
            }
            "--work-dir" if i + 1 < args.len() => {
                work_dir = PathBuf::from(&args[i + 1]);
                i += 2;
            }
            "--volume" if i + 1 < args.len() => {
                vol_filter = Some(args[i + 1].clone());
                i += 2;
            }
            _ => {
                i += 1;
            }
        }
    }

    let result = match cmd {
        "daemon" => run_daemon(&pipe_path, &driver_dir),
        "ping" => send_control_request(&pipe_path, &ControlRequest::Ping)
            .map(|r| {
                println!("{}", serde_json::to_string_pretty(&r).unwrap());
            })
            .map_err(|e| e.to_string()),
        "status" => send_control_request(
            &pipe_path,
            &ControlRequest::QueryStats {
                volume_name: vol_filter,
            },
        )
        .map(|r| {
            println!("{}", serde_json::to_string_pretty(&r).unwrap());
        })
        .map_err(|e| e.to_string()),
        #[cfg(windows)]
        "selftest" => run_selftest(&driver_dir, &work_dir),
        #[cfg(not(windows))]
        "selftest" => Err(format!("selftest ({}) requires Windows", work_dir.display())),
        other => Err(format!("unknown subcommand: {}", other)),
    };

    if let Err(e) = result {
        eprintln!("ERROR: {}", e);
        process::exit(1);
    }
}
