use crate::volume::{DataPlaneRegistry, LeaseSpec, VolumeStats};
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, BufReader, Write};
use std::sync::Arc;
use std::thread;

pub const DEFAULT_PIPE_PATH: &str = r"\\.\pipe\longhorn-lhstor-dataplane";

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ControlRequest {
    Ping,
    RegisterReplica {
        port: u16,
        replica_dir: String,
    },
    UnregisterReplica {
        port: u16,
    },
    RegisterVolume {
        volume_name: String,
        size_bytes: u64,
        engine_addr: String,
    },
    SwitchEngine {
        volume_name: String,
        new_engine_addr: String,
    },
    UnregisterVolume {
        volume_name: String,
    },
    AttachDisk {
        volume_name: String,
        #[serde(default)]
        readonly: bool,
    },
    DetachDisk {
        volume_name: String,
    },
    ResizeDisk {
        volume_name: String,
        new_size_bytes: u64,
    },
    GrantLease {
        volume_name: String,
        lease: LeaseSpec,
    },
    RevokeLease {
        volume_name: String,
        #[serde(default)]
        engine_addr: String,
    },
    QueryStats {
        #[serde(default)]
        volume_name: Option<String>,
    },
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ControlResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kernel_driver_ready: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_number: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_activated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision_delta: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stats: Option<Vec<VolumeStats>>,
}

impl ControlResponse {
    fn success() -> Self {
        Self {
            ok: true,
            ..Self::default()
        }
    }

    fn err(e: impl ToString) -> Self {
        Self {
            ok: false,
            error: Some(e.to_string()),
            ..Self::default()
        }
    }
}

pub fn dispatch_request(reg: &DataPlaneRegistry, req: ControlRequest) -> ControlResponse {
    match req {
        ControlRequest::Ping => {
            let mut resp = ControlResponse::success();
            #[cfg(windows)]
            {
                resp.kernel_driver_ready = Some(reg.ping_driver().is_ok());
            }
            #[cfg(not(windows))]
            {
                resp.kernel_driver_ready = Some(reg.has_kernel_adapter());
            }
            resp
        }
        ControlRequest::RegisterReplica { port, replica_dir } => {
            reg.register_replica(port, &replica_dir);
            ControlResponse::success()
        }
        ControlRequest::UnregisterReplica { port } => {
            reg.unregister_replica(port);
            ControlResponse::success()
        }
        ControlRequest::RegisterVolume {
            volume_name,
            size_bytes,
            engine_addr,
        } => match reg.register_volume(&volume_name, size_bytes, &engine_addr) {
            Ok(()) => ControlResponse::success(),
            Err(e) => ControlResponse::err(e),
        },
        ControlRequest::SwitchEngine {
            volume_name,
            new_engine_addr,
        } => match reg.switch_engine(&volume_name, &new_engine_addr) {
            Ok(rev) => {
                let mut r = ControlResponse::success();
                r.revision_delta = Some(rev);
                r
            }
            Err(e) => ControlResponse::err(e),
        },
        ControlRequest::UnregisterVolume { volume_name } => {
            match reg.unregister_volume(&volume_name) {
                Ok(()) => ControlResponse::success(),
                Err(e) => ControlResponse::err(e),
            }
        }
        ControlRequest::AttachDisk {
            volume_name,
            readonly,
        } => match reg.attach_disk(&volume_name, readonly) {
            Ok(disk_num) => {
                let mut r = ControlResponse::success();
                r.disk_number = Some(disk_num);
                r
            }
            Err(e) => ControlResponse::err(e),
        },
        ControlRequest::DetachDisk { volume_name } => match reg.detach_disk(&volume_name) {
            Ok(()) => ControlResponse::success(),
            Err(e) => ControlResponse::err(e),
        },
        ControlRequest::ResizeDisk {
            volume_name,
            new_size_bytes,
        } => match reg.resize_disk(&volume_name, new_size_bytes) {
            Ok(()) => ControlResponse::success(),
            Err(e) => ControlResponse::err(e),
        },
        ControlRequest::GrantLease { volume_name, lease } => {
            match reg.grant_lease(&volume_name, lease) {
                Ok(activated) => {
                    let mut r = ControlResponse::success();
                    r.lease_activated = Some(activated);
                    r
                }
                Err(e) => ControlResponse::err(e),
            }
        }
        ControlRequest::RevokeLease {
            volume_name,
            engine_addr,
        } => match reg.revoke_lease(&volume_name, &engine_addr) {
            Ok(delta) => {
                let mut r = ControlResponse::success();
                r.revision_delta = Some(delta);
                r
            }
            Err(e) => ControlResponse::err(e),
        },
        ControlRequest::QueryStats { volume_name } => {
            let mut r = ControlResponse::success();
            r.stats = Some(reg.query_stats(volume_name.as_deref()));
            r
        }
    }
}

pub fn handle_stream_lines<R: io::Read, W: Write>(
    reg: &DataPlaneRegistry,
    reader: R,
    mut writer: W,
) -> io::Result<()> {
    let buf_reader = BufReader::new(reader);
    for line_res in buf_reader.lines() {
        let line = line_res?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<ControlRequest>(trimmed) {
            Ok(req) => dispatch_request(reg, req),
            Err(e) => ControlResponse::err(format!("invalid JSON request: {}", e)),
        };
        let mut encoded = serde_json::to_vec(&resp)?;
        encoded.push(b'\n');
        writer.write_all(&encoded)?;
        writer.flush()?;
    }
    Ok(())
}

#[cfg(windows)]
pub fn serve_control_pipe(pipe_path: &str, reg: Arc<DataPlaneRegistry>) -> io::Result<()> {
    use crate::win32::os_win::*;
    use std::ffi::OsStr;
    use std::os::windows::io::{FromRawHandle, RawHandle};

    let wide = to_wide_null(OsStr::new(pipe_path));
    loop {
        let h = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                PIPE_UNLIMITED_INSTANCES,
                65536,
                65536,
                0,
                core::ptr::null(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }

        let connected = unsafe { ConnectNamedPipe(h, core::ptr::null_mut()) };
        if connected == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(ERROR_PIPE_CONNECTED) {
                unsafe {
                    CloseHandle(h);
                }
                continue;
            }
        }

        let reg_cl = Arc::clone(&reg);
        thread::spawn(move || {
            let f_in = unsafe { std::fs::File::from_raw_handle(h as RawHandle) };
            if let Ok(f_out) = f_in.try_clone() {
                let _ = handle_stream_lines(&reg_cl, f_in, f_out);
            }
        });
    }
}

#[cfg(unix)]
pub fn serve_control_pipe(sock_path: &str, reg: Arc<DataPlaneRegistry>) -> io::Result<()> {
    use std::os::unix::net::UnixListener;
    let _ = std::fs::remove_file(sock_path);
    let listener = UnixListener::bind(sock_path)?;
    for conn in listener.incoming() {
        if let Ok(stream) = conn {
            let reg_cl = Arc::clone(&reg);
            thread::spawn(move || {
                if let Ok(writer) = stream.try_clone() {
                    let _ = handle_stream_lines(&reg_cl, stream, writer);
                }
            });
        }
    }
    Ok(())
}

pub fn send_control_request(pipe_path: &str, req: &ControlRequest) -> io::Result<ControlResponse> {
    let mut payload = serde_json::to_vec(req)?;
    payload.push(b'\n');

    #[cfg(windows)]
    {
        use crate::win32::os_win::*;
        use std::ffi::OsStr;
        use std::os::windows::io::{FromRawHandle, RawHandle};
        use std::time::{Duration, Instant};

        let wide = to_wide_null(OsStr::new(pipe_path));
        let deadline = Instant::now() + Duration::from_secs(5);
        let h = loop {
            let handle = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    core::ptr::null(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    0,
                )
            };
            if handle != INVALID_HANDLE_VALUE {
                break handle;
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_PIPE_BUSY) && Instant::now() < deadline {
                unsafe {
                    WaitNamedPipeW(wide.as_ptr(), 200);
                }
                continue;
            }
            return Err(err);
        };
        let mut f = unsafe { std::fs::File::from_raw_handle(h as RawHandle) };
        f.write_all(&payload)?;
        f.flush()?;
        let mut line = String::new();
        BufReader::new(f).read_line(&mut line)?;
        serde_json::from_str(&line).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    #[cfg(unix)]
    {
        use std::os::unix::net::UnixStream;
        let mut stream = UnixStream::connect(pipe_path)?;
        stream.write_all(&payload)?;
        stream.flush()?;
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line)?;
        serde_json::from_str(&line).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn spawn_mock_dataconn_server() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            for s in listener.incoming().flatten() {
                thread::spawn(move || {
                    use std::io::Read;
                    let mut s = s;
                    let mut hdr = [0u8; 26];
                    while s.read_exact(&mut hdr).is_ok() {
                        let seq = u32::from_le_bytes(hdr[2..6].try_into().unwrap());
                        let dlen = u32::from_le_bytes(hdr[22..26].try_into().unwrap()) as usize;
                        if dlen > 0 {
                            let mut d = vec![0u8; dlen];
                            s.read_exact(&mut d).unwrap();
                        }
                        let mut rh = [0u8; 26];
                        rh[0..2].copy_from_slice(&0x1b01u16.to_le_bytes());
                        rh[2..6].copy_from_slice(&seq.to_le_bytes());
                        rh[6..10].copy_from_slice(&2u32.to_le_bytes());
                        if s.write_all(&rh).is_err() {
                            break;
                        }
                    }
                });
            }
        });
        port
    }

    fn prepare_test_replica_dir(tag: &str) -> (std::path::PathBuf, Arc<DataPlaneRegistry>) {
        let dir = std::env::temp_dir().join(format!("{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::File::create(dir.join("volume-head-000.img"))
            .unwrap()
            .set_len(16 * 1024 * 1024)
            .unwrap();
        (dir, Arc::new(DataPlaneRegistry::new(None)))
    }

    #[test]
    fn test_ipc_lifecycle_and_lease_revocation() {
        let engine_addr = format!("127.0.0.1:{}", spawn_mock_dataconn_server());
        let (dir, reg) = prepare_test_replica_dir("lhstor-ipc-test");
        let r1 = dispatch_request(
            &reg,
            ControlRequest::RegisterVolume {
                volume_name: "pvc-test".into(),
                size_bytes: 16 * 1024 * 1024,
                engine_addr: engine_addr.clone(),
            },
        );
        assert!(r1.ok);

        let r_rep = dispatch_request(
            &reg,
            ControlRequest::RegisterReplica {
                port: 10015,
                replica_dir: dir.to_string_lossy().to_string(),
            },
        );
        assert!(r_rep.ok);

        let r2 = dispatch_request(
            &reg,
            ControlRequest::GrantLease {
                volume_name: "pvc-test".into(),
                lease: LeaseSpec {
                    engine_addr: engine_addr.clone(),
                    replica_dir: String::new(),
                    local_replica_port: Some(10015),
                    head_name: "volume-head-000.img".into(),
                    has_parent_or_backing: false,
                    remote_write_addrs: vec![],
                },
            },
        );
        assert!(r2.ok);
        assert_eq!(r2.lease_activated, Some(true));

        let st = dispatch_request(
            &reg,
            ControlRequest::QueryStats {
                volume_name: Some("pvc-test".into()),
            },
        );
        assert_eq!(st.stats.unwrap()[0].mode, "direct_lease_1rep");

        let r3 = dispatch_request(
            &reg,
            ControlRequest::RevokeLease {
                volume_name: "pvc-test".into(),
                engine_addr,
            },
        );
        assert!(r3.ok);
        assert_eq!(r3.revision_delta, Some(0));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_out_of_order_grant_lease_and_node_ip_port_matching() {
        let port = spawn_mock_dataconn_server();
        let loopback_addr = format!("127.0.0.1:{}", port);
        let node_ip_addr = format!("10.2.0.3:{}", port);
        let (dir, reg) = prepare_test_replica_dir("lhstor-ooo-test");

        // 1. GrantLease arrives FIRST from longhorn-engine using node IP (10.2.0.3:<port>)
        // BEFORE RegisterReplica or RegisterVolume!
        let g1 = dispatch_request(
            &reg,
            ControlRequest::GrantLease {
                volume_name: "pvc-ooo".into(),
                lease: LeaseSpec {
                    engine_addr: node_ip_addr.clone(),
                    replica_dir: String::new(),
                    local_replica_port: Some(10088),
                    head_name: "volume-head-000.img".into(),
                    has_parent_or_backing: false,
                    remote_write_addrs: vec![],
                },
            },
        );
        assert!(g1.ok);
        assert_eq!(g1.lease_activated, Some(false));

        // 2. RegisterVolume arrives SECOND from instance-manager using 127.0.0.1:<port>
        let rv = dispatch_request(
            &reg,
            ControlRequest::RegisterVolume {
                volume_name: "pvc-ooo".into(),
                size_bytes: 16 * 1024 * 1024,
                engine_addr: loopback_addr,
            },
        );
        assert!(rv.ok);

        // 3. RegisterReplica arrives THIRD -> MUST automatically activate DirectLease!
        let rr = dispatch_request(
            &reg,
            ControlRequest::RegisterReplica {
                port: 10088,
                replica_dir: dir.to_string_lossy().to_string(),
            },
        );
        assert!(rr.ok);

        let st = dispatch_request(
            &reg,
            ControlRequest::QueryStats {
                volume_name: Some("pvc-ooo".into()),
            },
        );
        assert_eq!(st.stats.unwrap()[0].mode, "direct_lease_1rep");

        // 4. RevokeLease using node_ip_addr MUST match and revoke cleanly!
        let rev = dispatch_request(
            &reg,
            ControlRequest::RevokeLease {
                volume_name: "pvc-ooo".into(),
                engine_addr: node_ip_addr,
            },
        );
        assert!(rev.ok);
        let st2 = dispatch_request(
            &reg,
            ControlRequest::QueryStats {
                volume_name: Some("pvc-ooo".into()),
            },
        );
        assert_eq!(st2.stats.unwrap()[0].mode, "engine_proxy");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_ipc_grant_lease_accepts_go_nil_remote_write_addrs() {
        let reg = DataPlaneRegistry::new(None);
        let input = br#"{"op":"grant_lease","volume_name":"pvc-1rep-nil","lease":{"engine_addr":"127.0.0.1:10070","local_replica_port":10049,"head_name":"volume-head-000.img","has_parent_or_backing":false,"remote_write_addrs":null}}
"#;
        let mut output = Vec::new();
        handle_stream_lines(&reg, &input[..], &mut output).unwrap();
        let resp: ControlResponse =
            serde_json::from_slice(output.trim_ascii_end()).expect("valid JSON response");
        assert!(resp.ok, "grant_lease with null remote_write_addrs failed: {:?}", resp.error);
    }
}
