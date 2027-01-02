use crate::abi::*;
use crate::dataconn::DataConnPool;
use crate::driver::LhStorAdapter;
use crate::lham::{flush_revision_delta_to_disk, DirectHeadLayer, MAP_BLOCK};
use core::mem::size_of;
use core::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::{self, JoinHandle};
#[cfg(windows)]
use std::time::Duration;

#[cfg(windows)]
const RING_WORKERS_PER_DISK: usize = 8;
const ENGINE_CONNS: usize = 4;
const PEER_CONNS: usize = 4;

fn deserialize_null_vec<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LeaseSpec {
    pub engine_addr: String,
    #[serde(default)]
    pub replica_dir: String,
    #[serde(default)]
    pub local_replica_port: Option<u16>,
    pub head_name: String,
    pub has_parent_or_backing: bool,
    #[serde(default, deserialize_with = "deserialize_null_vec")]
    pub remote_write_addrs: Vec<String>,
}

pub struct ActiveLease {
    pub spec: LeaseSpec,
    pub head_path: PathBuf,
    pub head_layer: DirectHeadLayer,
    pub remote_peers: Vec<Arc<DataConnPool>>,
    pub rust_revision_delta: AtomicI64,
    pub rust_direct_reads: AtomicI64,
    pub rust_direct_writes: AtomicI64,
}

enum BackendState {
    DirectLease {
        lease: Arc<ActiveLease>,
        fallback_engine: Option<Arc<DataConnPool>>,
    },
    EngineProxy {
        engine: Arc<DataConnPool>,
    },
    LocalStandalone {
        layer: Arc<DirectHeadLayer>,
    },
    Disconnected,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct VolumeStats {
    pub volume_name: String,
    pub size_bytes: u64,
    pub active_engine_addr: String,
    pub attached: bool,
    pub disk_id: u64,
    pub disk_number: Option<u32>,
    pub mode: String,
    pub direct_read_enabled: bool,
    pub direct_write_enabled: bool,
    pub kernel_direct_reads: i64,
    pub kernel_direct_writes: i64,
    pub ring_requests: i64,
    pub kernel_revision_delta: i64,
    pub rust_direct_reads: i64,
    pub rust_direct_writes: i64,
    pub rust_revision_delta: i64,
}

#[cfg_attr(not(windows), allow(dead_code))]
struct AttachedDiskRuntime {
    disk_id: u64,
    disk_number: u32,
    target_id: u8,
    lun_id: u8,
    serial: String,
    shared_va: u64,
    stop: Arc<AtomicBool>,
    wake_cv: Arc<(Mutex<()>, Condvar)>,
    workers: Vec<JoinHandle<()>>,
}

pub struct VolumeEntry {
    pub volume_name: String,
    pub size_bytes: u64,
    pub active_engine_addr: String,
    pub pending_leases: HashMap<String, LeaseSpec>,
    pub active_lease_spec: Option<LeaseSpec>,
    backend: Arc<RwLock<BackendState>>,
    disk: Option<AttachedDiskRuntime>,
}

/// Node-wide registry managing all Longhorn volumes, kernel `lhstor.sys` virtual disks,
/// Direct-Lease fast-paths, and live engine upgrades.
pub struct DataPlaneRegistry {
    adapter: Option<Arc<LhStorAdapter>>,
    volumes: Mutex<HashMap<String, VolumeEntry>>,
    replica_dirs_by_port: Mutex<HashMap<u16, String>>,
}

fn engine_port_key(addr: &str) -> String {
    let trimmed = addr.trim();
    if let Some((_, port_str)) = trimmed.rsplit_once(':') {
        if let Ok(port) = port_str.parse::<u16>() {
            return port.to_string();
        }
    }
    trimmed.to_string()
}

fn engine_addrs_match(a: &str, b: &str) -> bool {
    let ta = a.trim();
    let tb = b.trim();
    if ta == tb {
        return true;
    }
    if ta.is_empty() || tb.is_empty() {
        return false;
    }
    engine_port_key(ta) == engine_port_key(tb)
}

impl DataPlaneRegistry {
    pub fn new(adapter: Option<Arc<LhStorAdapter>>) -> Self {
        Self {
            adapter,
            volumes: Mutex::new(HashMap::new()),
            replica_dirs_by_port: Mutex::new(HashMap::new()),
        }
    }

    pub fn register_replica(&self, port: u16, replica_dir: &str) {
        self.replica_dirs_by_port
            .lock()
            .unwrap()
            .insert(port, replica_dir.to_string());

        let mut vols = self.volumes.lock().unwrap();
        for entry in vols.values_mut() {
            if entry.active_engine_addr.is_empty() || entry.size_bytes == 0 {
                continue;
            }
            let key = engine_port_key(&entry.active_engine_addr);
            let matches_port = entry
                .pending_leases
                .get(&key)
                .map(|s| s.replica_dir.is_empty() && s.local_replica_port == Some(port))
                .unwrap_or(false);
            if matches_port {
                if let Some(mut pending) = entry.pending_leases.remove(&key) {
                    pending.replica_dir = replica_dir.to_string();
                    let fallback = match &*entry.backend.read().unwrap() {
                        BackendState::EngineProxy { engine } => Some(Arc::clone(engine)),
                        BackendState::DirectLease {
                            fallback_engine, ..
                        } => fallback_engine.clone(),
                        _ => None,
                    };
                    if let Err(e) = self.activate_lease_locked(entry, pending.clone(), fallback) {
                        eprintln!(
                            "WARN: deferred lease activation for {} on replica port {} failed: {}",
                            entry.volume_name, port, e
                        );
                        entry.pending_leases.insert(key, pending);
                    }
                }
            }
        }
    }

    pub fn unregister_replica(&self, port: u16) {
        self.replica_dirs_by_port.lock().unwrap().remove(&port);
    }

    pub fn resolve_replica_dir(&self, spec: &LeaseSpec) -> io::Result<String> {
        if !spec.replica_dir.is_empty() {
            return Ok(spec.replica_dir.clone());
        }
        if let Some(port) = spec.local_replica_port {
            if let Some(dir) = self.replica_dirs_by_port.lock().unwrap().get(&port) {
                return Ok(dir.clone());
            }
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "local replica directory unknown for port {:?}",
                spec.local_replica_port
            ),
        ))
    }

    pub fn has_kernel_adapter(&self) -> bool {
        self.adapter.is_some()
    }

    #[cfg(windows)]
    pub fn ping_driver(&self) -> io::Result<LhStorPingResp> {
        let adapter = self
            .adapter
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "lhstor.sys not loaded"))?;
        adapter.ping()
    }

    pub fn register_volume(
        &self,
        volume_name: &str,
        size_bytes: u64,
        engine_addr: &str,
    ) -> io::Result<()> {
        let pool = Arc::new(DataConnPool::connect(engine_addr, ENGINE_CONNS)?);
        let mut vols = self.volumes.lock().unwrap();
        let entry = vols.entry(volume_name.to_string()).or_insert_with(|| VolumeEntry {
            volume_name: volume_name.to_string(),
            size_bytes,
            active_engine_addr: String::new(),
            pending_leases: HashMap::new(),
            active_lease_spec: None,
            backend: Arc::new(RwLock::new(BackendState::Disconnected)),
            disk: None,
        });
        entry.size_bytes = size_bytes;
        if entry.active_engine_addr.is_empty() {
            entry.active_engine_addr = engine_addr.to_string();
            *entry.backend.write().unwrap() = BackendState::EngineProxy {
                engine: Arc::clone(&pool),
            };
        }

        let key = engine_port_key(&entry.active_engine_addr);
        if let Some(mut pending) = entry.pending_leases.remove(&key) {
            if pending.replica_dir.is_empty() {
                if let Ok(dir) = self.resolve_replica_dir(&pending) {
                    pending.replica_dir = dir;
                }
            }
            if pending.replica_dir.is_empty() {
                entry.pending_leases.insert(key, pending);
            } else if let Err(e) = self.activate_lease_locked(entry, pending.clone(), Some(pool)) {
                eprintln!(
                    "WARN: deferred lease activation for {} on register_volume failed: {}",
                    volume_name, e
                );
                entry.pending_leases.insert(key, pending);
            }
        }
        #[cfg(windows)]
        self.try_reattach_existing_kernel_disk(entry);
        Ok(())
    }

    /// Standalone local file registration used by isolated VM selftest & raw benchmark mode
    /// without needing a separate Go `longhorn-engine.exe` process.
    pub fn register_standalone_file(
        &self,
        volume_name: &str,
        size_bytes: u64,
        head_file: &Path,
    ) -> io::Result<()> {
        if !head_file.exists() {
            if let Some(parent) = head_file.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .open(head_file)?;
            f.set_len(size_bytes)?;
        }
        let layer = Arc::new(DirectHeadLayer::open(head_file)?);
        let replica_dir = head_file
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_string_lossy()
            .to_string();
        let head_name = head_file
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let spec = LeaseSpec {
            engine_addr: "standalone".to_string(),
            replica_dir,
            local_replica_port: None,
            head_name,
            has_parent_or_backing: false,
            remote_write_addrs: Vec::new(),
        };

        let mut vols = self.volumes.lock().unwrap();
        #[allow(unused_mut)]
        let mut entry = VolumeEntry {
            volume_name: volume_name.to_string(),
            size_bytes,
            active_engine_addr: "standalone".to_string(),
            pending_leases: HashMap::new(),
            active_lease_spec: Some(spec),
            backend: Arc::new(RwLock::new(BackendState::LocalStandalone { layer })),
            disk: None,
        };
        #[cfg(windows)]
        self.try_reattach_existing_kernel_disk(&mut entry);
        vols.insert(volume_name.to_string(), entry);
        Ok(())
    }

    pub fn switch_engine(
        &self,
        volume_name: &str,
        new_engine_addr: &str,
    ) -> io::Result<i64> {
        let new_pool = Arc::new(DataConnPool::connect(new_engine_addr, ENGINE_CONNS)?);
        let mut vols = self.volumes.lock().unwrap();
        let entry = vols.get_mut(volume_name).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("volume {} is not registered", volume_name),
            )
        })?;

        let old_dir = entry
            .active_lease_spec
            .as_ref()
            .map(|s| PathBuf::from(&s.replica_dir));
        let flushed = self.revoke_lease_locked(entry, Some(Arc::clone(&new_pool)))?;
        if let Some(dir) = old_dir {
            let _ = flush_revision_delta_to_disk(&dir, flushed);
        }

        entry.active_engine_addr = new_engine_addr.to_string();
        let key = engine_port_key(new_engine_addr);
        if let Some(mut pending) = entry.pending_leases.remove(&key) {
            if pending.replica_dir.is_empty() {
                if let Ok(dir) = self.resolve_replica_dir(&pending) {
                    pending.replica_dir = dir;
                }
            }
            if !pending.replica_dir.is_empty() {
                let _ = self.activate_lease_locked(entry, pending, Some(new_pool));
            } else {
                entry.pending_leases.insert(key, pending);
                *entry.backend.write().unwrap() = BackendState::EngineProxy { engine: new_pool };
            }
        } else {
            *entry.backend.write().unwrap() = BackendState::EngineProxy { engine: new_pool };
        }
        Ok(flushed)
    }

    pub fn unregister_volume(&self, volume_name: &str) -> io::Result<()> {
        let mut vols = self.volumes.lock().unwrap();
        if let Some(mut entry) = vols.remove(volume_name) {
            let _ = self.revoke_lease_inner(&mut entry, None, false);
            if entry.disk.is_some() {
                let _ = self.detach_disk_locked(&mut entry);
            }
            *entry.backend.write().unwrap() = BackendState::Disconnected;
        }
        Ok(())
    }

    pub fn grant_lease(&self, volume_name: &str, mut spec: LeaseSpec) -> io::Result<bool> {
        if spec.replica_dir.is_empty() {
            if let Ok(dir) = self.resolve_replica_dir(&spec) {
                spec.replica_dir = dir;
            }
        }
        let mut vols = self.volumes.lock().unwrap();
        let entry = vols.entry(volume_name.to_string()).or_insert_with(|| VolumeEntry {
            volume_name: volume_name.to_string(),
            size_bytes: 0,
            active_engine_addr: String::new(),
            pending_leases: HashMap::new(),
            active_lease_spec: None,
            backend: Arc::new(RwLock::new(BackendState::Disconnected)),
            disk: None,
        });

        let key = engine_port_key(&spec.engine_addr);
        if entry.active_engine_addr.is_empty()
            || entry.size_bytes == 0
            || !engine_addrs_match(&entry.active_engine_addr, &spec.engine_addr)
            || spec.replica_dir.is_empty()
        {
            entry.pending_leases.insert(key, spec);
            return Ok(false);
        }

        let fallback = match &*entry.backend.read().unwrap() {
            BackendState::EngineProxy { engine } => Some(Arc::clone(engine)),
            BackendState::DirectLease {
                fallback_engine, ..
            } => fallback_engine.clone(),
            _ => DataConnPool::connect(&entry.active_engine_addr, ENGINE_CONNS)
                .ok()
                .map(Arc::new),
        };
        self.activate_lease_locked(entry, spec, fallback)?;
        Ok(true)
    }

    pub fn revoke_lease(&self, volume_name: &str, engine_addr: &str) -> io::Result<i64> {
        let mut vols = self.volumes.lock().unwrap();
        let Some(entry) = vols.get_mut(volume_name) else {
            return Ok(0);
        };
        if !engine_addr.is_empty() && !engine_addrs_match(&entry.active_engine_addr, engine_addr) {
            entry.pending_leases.remove(&engine_port_key(engine_addr));
            return Ok(0);
        }
        let fallback = match &*entry.backend.read().unwrap() {
            BackendState::DirectLease {
                fallback_engine, ..
            } => fallback_engine.clone(),
            BackendState::EngineProxy { engine } => Some(Arc::clone(engine)),
            _ => None,
        };
        self.revoke_lease_locked(entry, fallback)
    }

    fn activate_lease_locked(
        &self,
        entry: &mut VolumeEntry,
        spec: LeaseSpec,
        fallback_engine: Option<Arc<DataConnPool>>,
    ) -> io::Result<()> {
        let _ = self.revoke_lease_locked(entry, fallback_engine.clone())?;

        let head_path = Path::new(&spec.replica_dir).join(&spec.head_name);
        let head_layer = DirectHeadLayer::open(&head_path)?;
        let mut remote_peers = Vec::with_capacity(spec.remote_write_addrs.len());
        for addr in &spec.remote_write_addrs {
            remote_peers.push(Arc::new(DataConnPool::connect(addr, PEER_CONNS)?));
        }

        let enable_direct_read = true;
        let enable_direct_write = remote_peers.is_empty();

        let lease = Arc::new(ActiveLease {
            spec: spec.clone(),
            head_path: head_path.clone(),
            head_layer,
            remote_peers,
            rust_revision_delta: AtomicI64::new(0),
            rust_direct_reads: AtomicI64::new(0),
            rust_direct_writes: AtomicI64::new(0),
        });

        #[cfg(windows)]
        if let (Some(adapter), Some(disk)) = (&self.adapter, &entry.disk) {
            let shared = unsafe { &*(disk.shared_va as usize as *const LhStorSharedRegion) };
            let valid_blocks = lease
                .head_layer
                .export_to_kernel_bitmap(&shared.alloc_bitmap, entry.size_bytes)?;
            adapter.bind_direct(
                disk.disk_id,
                &head_path,
                enable_direct_read,
                enable_direct_write,
                valid_blocks,
            )?;
        }
        #[cfg(not(windows))]
        let _ = (enable_direct_read, enable_direct_write);

        *entry.backend.write().unwrap() = BackendState::DirectLease {
            lease,
            fallback_engine,
        };
        entry.active_lease_spec = Some(spec);
        Ok(())
    }

    fn revoke_lease_locked(
        &self,
        entry: &mut VolumeEntry,
        fallback_engine: Option<Arc<DataConnPool>>,
    ) -> io::Result<i64> {
        self.revoke_lease_inner(entry, fallback_engine, true)
    }

    fn revoke_lease_inner(
        &self,
        entry: &mut VolumeEntry,
        fallback_engine: Option<Arc<DataConnPool>>,
        reconnect_engine: bool,
    ) -> io::Result<i64> {
        #[cfg(windows)]
        let kernel_delta = if let (Some(adapter), Some(disk)) = (&self.adapter, &entry.disk) {
            adapter.unbind_direct(disk.disk_id).unwrap_or(0)
        } else {
            0
        };
        #[cfg(not(windows))]
        let kernel_delta = 0i64;

        let mut guard = entry.backend.write().unwrap();
        let rust_delta = match &*guard {
            BackendState::DirectLease { lease, .. } => {
                let _ = lease.head_layer.flush();
                lease.rust_revision_delta.swap(0, Ordering::AcqRel)
            }
            _ => 0,
        };

        let next_engine = fallback_engine.or_else(|| {
            if reconnect_engine
                && !entry.active_engine_addr.is_empty()
                && entry.active_engine_addr != "standalone"
            {
                DataConnPool::connect(&entry.active_engine_addr, ENGINE_CONNS)
                    .ok()
                    .map(Arc::new)
            } else {
                None
            }
        });

        *guard = match next_engine {
            Some(engine) => BackendState::EngineProxy { engine },
            None => BackendState::Disconnected,
        };
        entry.active_lease_spec = None;
        Ok(kernel_delta + rust_delta)
    }

    #[cfg(windows)]
    fn spawn_attached_disk_runtime(
        &self,
        adapter: &Arc<LhStorAdapter>,
        entry: &VolumeEntry,
        resp: LhStorCreateDiskResp,
        serial: String,
        wait_timeout: Duration,
    ) -> io::Result<AttachedDiskRuntime> {
        if resp.shared_user_va == 0
            || (resp.shared_byte_len as usize) < size_of::<LhStorSharedRegion>()
        {
            let _ = adapter.remove_disk(resp.disk_id, resp.shared_user_va);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid shared region returned by lhstor.sys",
            ));
        }

        let stop = Arc::new(AtomicBool::new(false));
        let wake_cv = Arc::new((Mutex::new(()), Condvar::new()));
        let sq_pop_lock = Arc::new(Mutex::new(()));
        let cq_push_lock = Arc::new(Mutex::new(()));
        let mut workers = Vec::with_capacity(RING_WORKERS_PER_DISK + 1);

        {
            let adapter_cl = adapter
                .reopen()
                .map(Arc::new)
                .unwrap_or_else(|_| Arc::clone(adapter));
            let stop_cl = Arc::clone(&stop);
            let wake_cl = Arc::clone(&wake_cv);
            let disk_id = resp.disk_id;
            let shared_va = resp.shared_user_va;
            workers.push(
                thread::Builder::new()
                    .name(format!("lhstor-poll-{}", disk_id))
                    .spawn(move || {
                        poller_thread_loop(adapter_cl, disk_id, shared_va, stop_cl, wake_cl)
                    })?,
            );
        }

        for w in 0..RING_WORKERS_PER_DISK {
            let adapter_cl = adapter
                .reopen()
                .map(Arc::new)
                .unwrap_or_else(|_| Arc::clone(adapter));
            let backend_cl = Arc::clone(&entry.backend);
            let stop_cl = Arc::clone(&stop);
            let wake_cl = Arc::clone(&wake_cv);
            let sq_lock_cl = Arc::clone(&sq_pop_lock);
            let cq_lock_cl = Arc::clone(&cq_push_lock);
            let disk_id = resp.disk_id;
            let shared_va = resp.shared_user_va;
            workers.push(
                thread::Builder::new()
                    .name(format!("lhstor-io-{}-{}", disk_id, w))
                    .spawn(move || {
                        ring_worker_loop(
                            adapter_cl,
                            backend_cl,
                            disk_id,
                            shared_va,
                            stop_cl,
                            wake_cl,
                            sq_lock_cl,
                            cq_lock_cl,
                        )
                    })?,
            );
        }

        let bind_res: io::Result<()> = (|| {
            let shared = unsafe { &*(resp.shared_user_va as usize as *const LhStorSharedRegion) };
            let guard = entry.backend.read().unwrap();
            match &*guard {
                BackendState::DirectLease { lease, .. } => {
                    let valid = lease
                        .head_layer
                        .export_to_kernel_bitmap(&shared.alloc_bitmap, entry.size_bytes)?;
                    adapter.bind_direct(
                        resp.disk_id,
                        &lease.head_path,
                        true,
                        lease.remote_peers.is_empty(),
                        valid,
                    )?;
                }
                BackendState::LocalStandalone { layer } => {
                    if let Some(spec) = &entry.active_lease_spec {
                        let hp = Path::new(&spec.replica_dir).join(&spec.head_name);
                        let valid =
                            layer.export_to_kernel_bitmap(&shared.alloc_bitmap, entry.size_bytes)?;
                        adapter.bind_direct(resp.disk_id, &hp, true, true, valid)?;
                    }
                }
                _ => {}
            }
            Ok(())
        })();
        if let Err(e) = bind_res {
            eprintln!("WARN: direct bind skipped for {}: {}", entry.volume_name, e);
        }

        let disk_number = match adapter.wait_for_disk_number(
            &serial,
            resp.target_id,
            resp.lun_id,
            wait_timeout,
        ) {
            Ok(num) => num,
            Err(e) => {
                stop.store(true, Ordering::Release);
                wake_cv.1.notify_all();
                unsafe {
                    crate::win32::os_win::UnmapViewOfFile(
                        resp.shared_user_va as usize as *const core::ffi::c_void,
                    );
                }
                for h in workers {
                    let _ = h.join();
                }
                return Err(e);
            }
        };

        Ok(AttachedDiskRuntime {
            disk_id: resp.disk_id,
            disk_number,
            target_id: resp.target_id,
            lun_id: resp.lun_id,
            serial,
            shared_va: resp.shared_user_va,
            stop,
            wake_cv,
            workers,
        })
    }

    #[cfg(windows)]
    fn try_reattach_existing_kernel_disk(&self, entry: &mut VolumeEntry) {
        if entry.disk.is_some() || entry.size_bytes == 0 {
            return;
        }
        let Some(adapter) = &self.adapter else {
            return;
        };
        match adapter.try_reattach_disk(&entry.volume_name, entry.size_bytes) {
            Ok(Some((resp, serial))) => {
                match self.spawn_attached_disk_runtime(
                    adapter,
                    entry,
                    resp,
                    serial,
                    Duration::from_secs(5),
                ) {
                    Ok(rt) => {
                        eprintln!(
                            "lh-dataplane-rs: reattached existing kernel disk PhysicalDrive{} (disk_id={}) for volume {}",
                            rt.disk_number, rt.disk_id, entry.volume_name
                        );
                        entry.disk = Some(rt);
                    }
                    Err(e) => {
                        eprintln!(
                            "WARN: reattach kernel disk runtime for {} failed: {}",
                            entry.volume_name, e
                        );
                    }
                }
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!(
                    "WARN: probe existing kernel disk for {} failed: {}",
                    entry.volume_name, e
                );
            }
        }
    }

    #[cfg(windows)]
    pub fn simulate_abrupt_daemon_drop_for_test(&self, volume_name: &str) -> io::Result<()> {
        let mut vols = self.volumes.lock().unwrap();
        let Some(entry) = vols.get_mut(volume_name) else {
            return Ok(());
        };
        if let Some(disk) = entry.disk.take() {
            disk.stop.store(true, Ordering::Release);
            disk.wake_cv.1.notify_all();
            for h in disk.workers {
                let _ = h.join();
            }
            if disk.shared_va != 0 {
                unsafe {
                    crate::win32::os_win::UnmapViewOfFile(
                        disk.shared_va as usize as *const core::ffi::c_void,
                    );
                }
            }
        }
        Ok(())
    }

    #[cfg(windows)]
    pub fn attach_disk(&self, volume_name: &str, readonly: bool) -> io::Result<u32> {
        let adapter = self
            .adapter
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "lhstor.sys not loaded"))?;

        let mut vols = self.volumes.lock().unwrap();
        let entry = vols.get_mut(volume_name).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("volume {} is not registered", volume_name),
            )
        })?;

        if let Some(existing) = &entry.disk {
            return Ok(existing.disk_number);
        }

        let (resp, serial) = adapter.create_disk(volume_name, entry.size_bytes, readonly)?;
        let rt = match self.spawn_attached_disk_runtime(
            adapter,
            entry,
            resp,
            serial,
            Duration::from_secs(15),
        ) {
            Ok(rt) => rt,
            Err(e) => {
                let _ = adapter.remove_disk(resp.disk_id, 0);
                return Err(e);
            }
        };
        let disk_number = rt.disk_number;
        entry.disk = Some(rt);
        Ok(disk_number)
    }

    #[cfg(not(windows))]
    pub fn attach_disk(&self, _volume_name: &str, _readonly: bool) -> io::Result<u32> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "attach_disk requires Windows lhstor.sys",
        ))
    }

    pub fn detach_disk(&self, volume_name: &str) -> io::Result<()> {
        let mut vols = self.volumes.lock().unwrap();
        let Some(entry) = vols.get_mut(volume_name) else {
            return Ok(());
        };
        self.detach_disk_locked(entry)
    }

    fn detach_disk_locked(&self, entry: &mut VolumeEntry) -> io::Result<()> {
        let Some(disk) = entry.disk.take() else {
            return Ok(());
        };
        disk.stop.store(true, Ordering::Release);
        disk.wake_cv.1.notify_all();

        // Stop ring & unmap kernel section FIRST (setting Disk->Stopping & waking RING_ENTER),
        // wait for worker threads to finish touching shared_va, then unmap user view!
        #[cfg(windows)]
        let mut flushed_rev = 0i64;
        #[cfg(windows)]
        if let Some(adapter) = &self.adapter {
            flushed_rev = adapter.remove_disk(disk.disk_id, 0).unwrap_or(0);
        }

        for h in disk.workers {
            let _ = h.join();
        }

        #[cfg(windows)]
        {
            if disk.shared_va != 0 {
                unsafe {
                    crate::win32::os_win::UnmapViewOfFile(
                        disk.shared_va as usize as *const core::ffi::c_void,
                    );
                }
            }
            if flushed_rev > 0 {
                if let Some(spec) = &entry.active_lease_spec {
                    let _ = flush_revision_delta_to_disk(Path::new(&spec.replica_dir), flushed_rev);
                }
            }
        }
        let _ = (disk.target_id, disk.lun_id, &disk.serial, disk.shared_va);
        Ok(())
    }

    pub fn resize_disk(&self, volume_name: &str, new_size_bytes: u64) -> io::Result<()> {
        let mut vols = self.volumes.lock().unwrap();
        let entry = vols.get_mut(volume_name).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("volume {} is not registered", volume_name),
            )
        })?;
        entry.size_bytes = new_size_bytes;
        #[cfg(windows)]
        if let (Some(adapter), Some(disk)) = (&self.adapter, &entry.disk) {
            adapter.resize_disk(disk.disk_id, new_size_bytes)?;
        }
        Ok(())
    }

    pub fn query_stats(&self, volume_name: Option<&str>) -> Vec<VolumeStats> {
        let vols = self.volumes.lock().unwrap();
        let mut out = Vec::new();
        for (name, entry) in vols.iter() {
            if let Some(filter) = volume_name {
                if !filter.is_empty() && filter != name {
                    continue;
                }
            }
            let guard = entry.backend.read().unwrap();
            let (mode, r_rd, r_wr, r_rev) = match &*guard {
                BackendState::DirectLease { lease, .. } => (
                    if lease.remote_peers.is_empty() {
                        "direct_lease_1rep".to_string()
                    } else {
                        format!("direct_lease_ha_{}peers", lease.remote_peers.len())
                    },
                    lease.rust_direct_reads.load(Ordering::Relaxed),
                    lease.rust_direct_writes.load(Ordering::Relaxed),
                    lease.rust_revision_delta.load(Ordering::Relaxed),
                ),
                BackendState::EngineProxy { .. } => ("engine_proxy".to_string(), 0, 0, 0),
                BackendState::LocalStandalone { .. } => ("standalone_direct".to_string(), 0, 0, 0),
                BackendState::Disconnected => ("disconnected".to_string(), 0, 0, 0),
            };

            #[allow(unused_mut)]
            let mut st = VolumeStats {
                volume_name: name.clone(),
                size_bytes: entry.size_bytes,
                active_engine_addr: entry.active_engine_addr.clone(),
                attached: entry.disk.is_some(),
                disk_id: entry.disk.as_ref().map(|d| d.disk_id).unwrap_or(0),
                disk_number: entry.disk.as_ref().map(|d| d.disk_number),
                mode,
                rust_direct_reads: r_rd,
                rust_direct_writes: r_wr,
                rust_revision_delta: r_rev,
                ..VolumeStats::default()
            };

            #[cfg(windows)]
            if let (Some(adapter), Some(disk)) = (&self.adapter, &entry.disk) {
                if let Ok(q) = adapter.query_disk(disk.disk_id) {
                    st.direct_read_enabled = q.direct_read_enabled != 0;
                    st.direct_write_enabled = q.direct_write_enabled != 0;
                    st.kernel_direct_reads = q.kernel_direct_reads;
                    st.kernel_direct_writes = q.kernel_direct_writes;
                    st.ring_requests = q.ring_requests;
                    st.kernel_revision_delta = q.kernel_revision_delta;
                }
            }
            out.push(st);
        }
        out
    }
}

#[cfg(windows)]
fn poller_thread_loop(
    adapter: Arc<LhStorAdapter>,
    disk_id: u64,
    shared_va: u64,
    stop: Arc<AtomicBool>,
    wake_cv: Arc<(Mutex<()>, Condvar)>,
) {
    let shared = unsafe { &*(shared_va as usize as *const LhStorSharedRegion) };
    while !stop.load(Ordering::Acquire) && shared.stopping.load(Ordering::Acquire) == 0 {
        let sq_avail = shared
            .sq_tail
            .load(Ordering::Acquire)
            .wrapping_sub(shared.sq_head.load(Ordering::Acquire));
        if sq_avail > 0 {
            wake_cv.1.notify_all();
        }
        match adapter.ring_enter(disk_id, sq_avail == 0, 50) {
            Ok(resp) => {
                if resp.stopping != 0 {
                    break;
                }
                if resp.sq_available > 0 {
                    wake_cv.1.notify_all();
                }
            }
            Err(_) => break,
        }
    }
    stop.store(true, Ordering::Release);
    wake_cv.1.notify_all();
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn ring_worker_loop(
    adapter: Arc<LhStorAdapter>,
    backend: Arc<RwLock<BackendState>>,
    disk_id: u64,
    shared_va: u64,
    stop: Arc<AtomicBool>,
    wake_cv: Arc<(Mutex<()>, Condvar)>,
    sq_pop_lock: Arc<Mutex<()>>,
    cq_push_lock: Arc<Mutex<()>>,
) {
    let shared = unsafe { &*(shared_va as usize as *const LhStorSharedRegion) };
    let arena_base = shared.arena.get() as *mut u8;

    while !stop.load(Ordering::Acquire) && shared.stopping.load(Ordering::Acquire) == 0 {
        let maybe_sqe = {
            let _g = sq_pop_lock.lock().unwrap();
            let head = shared.sq_head.load(Ordering::Relaxed);
            let tail = shared.sq_tail.load(Ordering::Acquire);
            if head == tail {
                None
            } else {
                let sqe = shared.sq[(head as usize) & LHSTOR_RING_MASK];
                shared.sq_head.store(head.wrapping_add(1), Ordering::Release);
                Some(sqe)
            }
        };

        let Some(sqe) = maybe_sqe else {
            let (mu, cv) = &*wake_cv;
            let guard = mu.lock().unwrap();
            let head = shared.sq_head.load(Ordering::Acquire);
            let tail = shared.sq_tail.load(Ordering::Acquire);
            if head == tail && !stop.load(Ordering::Acquire) && shared.stopping.load(Ordering::Acquire) == 0 {
                let _ = cv.wait_timeout(guard, Duration::from_millis(20));
            }
            continue;
        };

        let cqe = execute_ring_sqe(&backend, shared, arena_base, sqe);

        {
            let _g = cq_push_lock.lock().unwrap();
            let cq_tail = shared.cq_tail.load(Ordering::Relaxed);
            let cqe_ptr = shared.cq[(cq_tail as usize) & LHSTOR_RING_MASK].get();
            unsafe {
                core::ptr::write_volatile(cqe_ptr, cqe);
            }
            shared
                .cq_tail
                .store(cq_tail.wrapping_add(1), Ordering::Release);
        }

        // Complete the SRB inside storport.sys immediately and wake peers if new SQ items arrived!
        if let Ok(resp) = adapter.ring_enter(disk_id, false, 0) {
            if resp.sq_available > 0 {
                wake_cv.1.notify_one();
            }
        }
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn execute_ring_sqe(
    backend: &RwLock<BackendState>,
    shared: &LhStorSharedRegion,
    arena_base: *mut u8,
    sqe: LhStorSqEntry,
) -> LhStorCqEntry {
    let arena_off = sqe.arena_offset as usize;
    let byte_len = sqe.byte_length as usize;
    if arena_off.saturating_add(byte_len) > LHSTOR_ARENA_BYTES {
        return cqe_error(sqe.request_id, 0x05, 0x24, 0x00);
    }

    let arena_slice = unsafe { core::slice::from_raw_parts_mut(arena_base.add(arena_off), byte_len) };
    let guard = backend.read().unwrap();

    let res: io::Result<u32> = match &*guard {
        BackendState::DirectLease {
            lease,
            fallback_engine,
        } => execute_direct_lease(lease, fallback_engine.as_ref(), shared, sqe, arena_slice),
        BackendState::EngineProxy { engine } => execute_engine_proxy(engine, sqe, arena_slice),
        BackendState::LocalStandalone { layer } => {
            execute_standalone_local(layer, shared, sqe, arena_slice)
        }
        BackendState::Disconnected => Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "volume backend disconnected",
        )),
    };

    match res {
        Ok(transferred) => LhStorCqEntry {
            request_id: sqe.request_id,
            bytes_transferred: transferred,
            scsi_status: 0,
            sense_key: 0,
            asc: 0,
            ascq: 0,
        },
        Err(e) => {
            if e.kind() == io::ErrorKind::StorageFull {
                // SPACE ALLOCATION FAILED WRITE PROTECT (0x07 / 0x27 / 0x07)
                cqe_error(sqe.request_id, 0x07, 0x27, 0x07)
            } else {
                // MEDIUM ERROR (0x03 / 0x11 or 0x0C)
                let asc = if sqe.opcode == LHSTOR_REQ_WRITE {
                    0x0C
                } else {
                    0x11
                };
                cqe_error(sqe.request_id, 0x03, asc, 0x00)
            }
        }
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn cqe_error(request_id: u64, sense_key: u8, asc: u8, ascq: u8) -> LhStorCqEntry {
    LhStorCqEntry {
        request_id,
        bytes_transferred: 0,
        scsi_status: 0x02, // SCSISTAT_CHECK_CONDITION
        sense_key,
        asc,
        ascq,
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn execute_direct_lease(
    lease: &ActiveLease,
    fallback_engine: Option<&Arc<DataConnPool>>,
    shared: &LhStorSharedRegion,
    sqe: LhStorSqEntry,
    arena_slice: &mut [u8],
) -> io::Result<u32> {
    match sqe.opcode {
        LHSTOR_REQ_FLUSH => {
            lease.head_layer.flush()?;
            Ok(0)
        }
        LHSTOR_REQ_READ => {
            if arena_slice.is_empty() {
                return Ok(0);
            }
            let off = sqe.byte_offset;
            let len = arena_slice.len() as u64;
            let aligned_4k = (off & 0xFFF) == 0 && (len & 0xFFF) == 0;
            let first = off / MAP_BLOCK;
            let last = (off + len - 1) / MAP_BLOCK;

            if aligned_4k && lease.head_layer.all_blocks_set(first, last)? {
                lease.head_layer.read_allocated_aligned(arena_slice, off)?;
                lease.rust_direct_reads.fetch_add(1, Ordering::Relaxed);
                return Ok(sqe.byte_length);
            }
            if !lease.spec.has_parent_or_backing {
                // Sparse head with no parent snapshot or BackingImage: read allocated blocks, zero holes!
                read_sparse_head_with_zero_holes(&lease.head_layer, arena_slice, off)?;
                lease.rust_direct_reads.fetch_add(1, Ordering::Relaxed);
                return Ok(sqe.byte_length);
            }
            let eng = fallback_engine.ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotConnected, "fallback engine unavailable")
            })?;
            eng.read_at(arena_slice, off)?;
            Ok(sqe.byte_length)
        }
        LHSTOR_REQ_WRITE => {
            if arena_slice.is_empty() {
                return Ok(0);
            }
            let off = sqe.byte_offset;
            let len = arena_slice.len() as u64;
            let aligned_4k = (off & 0xFFF) == 0 && (len & 0xFFF) == 0;

            if aligned_4k {
                // Parallel local LHAM NVMe write + zero-copy remote dataconn fan-out!
                if lease.remote_peers.is_empty() {
                    lease.head_layer.write_aligned_4k(
                        arena_slice,
                        off,
                        Some(&shared.alloc_bitmap),
                    )?;
                } else {
                    let payload: &[u8] = arena_slice;
                    thread::scope(|s| -> io::Result<()> {
                        let mut peer_handles = Vec::with_capacity(lease.remote_peers.len());
                        for peer in &lease.remote_peers {
                            peer_handles.push(s.spawn(move || peer.write_at(payload, off)));
                        }
                        let local_res = lease.head_layer.write_aligned_4k(
                            payload,
                            off,
                            Some(&shared.alloc_bitmap),
                        );
                        for h in peer_handles {
                            h.join().unwrap()?;
                        }
                        local_res
                    })?;
                }
                if (sqe.flags & LHSTOR_REQ_FLAG_FUA) != 0 {
                    lease.head_layer.flush()?;
                }
                lease.rust_direct_writes.fetch_add(1, Ordering::Relaxed);
                lease.rust_revision_delta.fetch_add(1, Ordering::Relaxed);
                return Ok(sqe.byte_length);
            }

            // Sub-4KiB write (e.g. 512-byte GPT partition table update):
            write_sub_4k_rmw(
                &lease.head_layer,
                if lease.spec.has_parent_or_backing {
                    fallback_engine
                } else {
                    None
                },
                &lease.remote_peers,
                Some(&shared.alloc_bitmap),
                arena_slice,
                off,
            )?;
            if (sqe.flags & LHSTOR_REQ_FLAG_FUA) != 0 {
                lease.head_layer.flush()?;
            }
            lease.rust_direct_writes.fetch_add(1, Ordering::Relaxed);
            lease.rust_revision_delta.fetch_add(1, Ordering::Relaxed);
            Ok(sqe.byte_length)
        }
        LHSTOR_REQ_UNMAP => {
            let count = arena_slice.len() / size_of::<LhStorUnmapRange>();
            let ranges = unsafe {
                core::slice::from_raw_parts(
                    arena_slice.as_ptr() as *const LhStorUnmapRange,
                    count,
                )
            };
            if !lease.spec.has_parent_or_backing {
                for r in ranges {
                    if r.byte_length == 0 {
                        continue;
                    }
                    lease.head_layer.punch_hole(
                        r.byte_offset,
                        r.byte_length,
                        Some(&shared.alloc_bitmap),
                    )?;
                    for peer in &lease.remote_peers {
                        unmap_peer_chunked(peer, r.byte_offset, r.byte_length)?;
                    }
                }
                return Ok(0);
            }
            if let Some(eng) = fallback_engine {
                for r in ranges {
                    let _ = lease.head_layer.punch_hole(
                        r.byte_offset,
                        r.byte_length,
                        Some(&shared.alloc_bitmap),
                    );
                    unmap_peer_chunked(eng, r.byte_offset, r.byte_length)?;
                }
            }
            Ok(0)
        }
        _ => Err(io::Error::new(io::ErrorKind::InvalidInput, "unknown opcode")),
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn execute_engine_proxy(
    engine: &DataConnPool,
    sqe: LhStorSqEntry,
    arena_slice: &mut [u8],
) -> io::Result<u32> {
    match sqe.opcode {
        LHSTOR_REQ_FLUSH => Ok(0),
        LHSTOR_REQ_READ => {
            engine.read_at(arena_slice, sqe.byte_offset)?;
            Ok(sqe.byte_length)
        }
        LHSTOR_REQ_WRITE => {
            engine.write_at(arena_slice, sqe.byte_offset)?;
            Ok(sqe.byte_length)
        }
        LHSTOR_REQ_UNMAP => {
            let count = arena_slice.len() / size_of::<LhStorUnmapRange>();
            let ranges = unsafe {
                core::slice::from_raw_parts(
                    arena_slice.as_ptr() as *const LhStorUnmapRange,
                    count,
                )
            };
            for r in ranges {
                unmap_peer_chunked(engine, r.byte_offset, r.byte_length)?;
            }
            Ok(0)
        }
        _ => Err(io::Error::new(io::ErrorKind::InvalidInput, "unknown opcode")),
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn execute_standalone_local(
    layer: &DirectHeadLayer,
    shared: &LhStorSharedRegion,
    sqe: LhStorSqEntry,
    arena_slice: &mut [u8],
) -> io::Result<u32> {
    match sqe.opcode {
        LHSTOR_REQ_FLUSH => {
            layer.flush()?;
            Ok(0)
        }
        LHSTOR_REQ_READ => {
            read_sparse_head_with_zero_holes(layer, arena_slice, sqe.byte_offset)?;
            Ok(sqe.byte_length)
        }
        LHSTOR_REQ_WRITE => {
            let off = sqe.byte_offset;
            let len = arena_slice.len() as u64;
            if (off & 0xFFF) == 0 && (len & 0xFFF) == 0 {
                layer.write_aligned_4k(arena_slice, off, Some(&shared.alloc_bitmap))?;
            } else {
                write_sub_4k_rmw(layer, None, &[], Some(&shared.alloc_bitmap), arena_slice, off)?;
            }
            if (sqe.flags & LHSTOR_REQ_FLAG_FUA) != 0 {
                layer.flush()?;
            }
            Ok(sqe.byte_length)
        }
        LHSTOR_REQ_UNMAP => {
            let count = arena_slice.len() / size_of::<LhStorUnmapRange>();
            let ranges = unsafe {
                core::slice::from_raw_parts(
                    arena_slice.as_ptr() as *const LhStorUnmapRange,
                    count,
                )
            };
            for r in ranges {
                layer.punch_hole(r.byte_offset, r.byte_length, Some(&shared.alloc_bitmap))?;
            }
            Ok(0)
        }
        _ => Err(io::Error::new(io::ErrorKind::InvalidInput, "unknown opcode")),
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn read_sparse_head_with_zero_holes(
    layer: &DirectHeadLayer,
    dst: &mut [u8],
    offset: u64,
) -> io::Result<()> {
    if dst.is_empty() {
        return Ok(());
    }
    let end = offset + (dst.len() as u64);
    let first_blk = offset / MAP_BLOCK;
    let last_blk = (end - 1) / MAP_BLOCK;

    if (offset & 0xFFF) == 0 && (dst.len() & 0xFFF) == 0 && layer.all_blocks_set(first_blk, last_blk)? {
        return layer.read_allocated_aligned(dst, offset);
    }

    let mut tmp = [0u8; 4096];
    for b in first_blk..=last_blk {
        let blk_start = b * MAP_BLOCK;
        let lo = offset.max(blk_start);
        let hi = end.min(blk_start + MAP_BLOCK);
        let dst_lo = (lo - offset) as usize;
        let dst_hi = (hi - offset) as usize;
        if layer.is_block_set(b)? {
            layer.read_allocated_aligned(&mut tmp, blk_start)?;
            let src_lo = (lo - blk_start) as usize;
            let src_hi = (hi - blk_start) as usize;
            dst[dst_lo..dst_hi].copy_from_slice(&tmp[src_lo..src_hi]);
        } else {
            dst[dst_lo..dst_hi].fill(0);
        }
    }
    Ok(())
}

#[cfg_attr(not(windows), allow(dead_code))]
fn write_sub_4k_rmw(
    layer: &DirectHeadLayer,
    fallback_engine: Option<&Arc<DataConnPool>>,
    remote_peers: &[Arc<DataConnPool>],
    kernel_bitmap: Option<&[core::sync::atomic::AtomicU8; LHSTOR_BITMAP_MAX_BYTES]>,
    src: &[u8],
    offset: u64,
) -> io::Result<()> {
    if src.is_empty() {
        return Ok(());
    }
    let end = offset + (src.len() as u64);
    let first_blk = offset / MAP_BLOCK;
    let last_blk = (end - 1) / MAP_BLOCK;
    let span_off = first_blk * MAP_BLOCK;
    let span_len = ((last_blk - first_blk + 1) * MAP_BLOCK) as usize;
    let mut span = vec![0u8; span_len];

    // Populate partial edge blocks
    let mut edge_blks = vec![first_blk];
    if last_blk != first_blk {
        edge_blks.push(last_blk);
    }
    for b in edge_blks {
        let blk_off = b * MAP_BLOCK;
        if blk_off < offset || blk_off + MAP_BLOCK > end {
            let slot_off = ((b - first_blk) * MAP_BLOCK) as usize;
            if layer.is_block_set(b)? {
                layer.read_allocated_aligned(&mut span[slot_off..slot_off + 4096], blk_off)?;
            } else if let Some(eng) = fallback_engine {
                eng.read_at(&mut span[slot_off..slot_off + 4096], blk_off)?;
            }
        }
    }

    let cut = (offset - span_off) as usize;
    span[cut..cut + src.len()].copy_from_slice(src);

    if remote_peers.is_empty() {
        layer.write_aligned_4k(&span, span_off, kernel_bitmap)?;
    } else {
        let span_ref: &[u8] = &span;
        thread::scope(|s| -> io::Result<()> {
            let mut handles = Vec::with_capacity(remote_peers.len());
            for peer in remote_peers {
                handles.push(s.spawn(move || peer.write_at(span_ref, span_off)));
            }
            let local_res = layer.write_aligned_4k(span_ref, span_off, kernel_bitmap);
            for h in handles {
                h.join().unwrap()?;
            }
            local_res
        })?;
    }
    Ok(())
}

#[cfg_attr(not(windows), allow(dead_code))]
fn unmap_peer_chunked(peer: &DataConnPool, mut offset: u64, mut length: u64) -> io::Result<()> {
    while length > 0 {
        let chunk = length.min(u32::MAX as u64) as u32;
        peer.unmap_at(chunk, offset)?;
        offset += chunk as u64;
        length -= chunk as u64;
    }
    Ok(())
}
