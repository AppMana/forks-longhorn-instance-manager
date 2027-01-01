use core::cell::UnsafeCell;
use core::mem::{offset_of, size_of};
use core::sync::atomic::{AtomicI64, AtomicU32, AtomicU8};

pub const LHSTOR_HARDWARE_ID: &str = "root\\lhstor";
pub const LHSTOR_MAGIC: u32 = 0x5254_5348; // 'HSTR'
pub const LHSTOR_ABI_VERSION: u32 = 1;
pub const LHSTOR_DRIVER_REVISION: u32 = 3;

pub const LHSTOR_MAX_TARGETS: usize = 8;
pub const LHSTOR_MAX_LUNS_PER_TARGET: usize = 8;
pub const LHSTOR_MAX_DISKS: usize = LHSTOR_MAX_TARGETS * LHSTOR_MAX_LUNS_PER_TARGET;

pub const LHSTOR_MAX_TRANSFER_BYTES: usize = 2 * 1024 * 1024;
pub const LHSTOR_RING_CAPACITY: usize = 256;
pub const LHSTOR_RING_MASK: usize = LHSTOR_RING_CAPACITY - 1;

pub const LHSTOR_ARENA_PAGE_BYTES: usize = 64 * 1024;
pub const LHSTOR_ARENA_PAGES: usize = 256;
pub const LHSTOR_ARENA_BYTES: usize = LHSTOR_ARENA_PAGE_BYTES * LHSTOR_ARENA_PAGES;

pub const LHSTOR_BITMAP_MAX_BYTES: usize = 1024 * 1024;
pub const LHSTOR_BLOCK_BYTES: u64 = 4096;

pub const LHSTOR_DISK_FLAG_READONLY: u32 = 1 << 0;
pub const LHSTOR_DISK_FLAG_FLUSH: u32 = 1 << 1;
pub const LHSTOR_DISK_FLAG_FUA: u32 = 1 << 2;
pub const LHSTOR_DISK_FLAG_UNMAP: u32 = 1 << 3;
pub const LHSTOR_DISK_FLAG_REATTACH_ONLY: u32 = 1 << 4;

pub const LHSTOR_OP_PING: u32 = 1;
pub const LHSTOR_OP_CREATE_DISK: u32 = 2;
pub const LHSTOR_OP_REMOVE_DISK: u32 = 3;
pub const LHSTOR_OP_BIND_DIRECT: u32 = 4;
pub const LHSTOR_OP_UNBIND_DIRECT: u32 = 5;
pub const LHSTOR_OP_RING_ENTER: u32 = 6;
pub const LHSTOR_OP_RESIZE_DISK: u32 = 7;
pub const LHSTOR_OP_QUERY_DISK: u32 = 8;

pub const LHSTOR_REQ_READ: u16 = 1;
pub const LHSTOR_REQ_WRITE: u16 = 2;
pub const LHSTOR_REQ_FLUSH: u16 = 3;
pub const LHSTOR_REQ_UNMAP: u16 = 4;

pub const LHSTOR_REQ_FLAG_FUA: u16 = 1 << 0;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Guid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

pub const LHSTOR_ADAPTER_GUID: Guid = Guid {
    data1: 0x7b2d_49a1,
    data2: 0x91e4,
    data3: 0x4c6f,
    data4: [0xa8, 0xe2, 0x3c, 0x90, 0xf4, 0x1b, 0x77, 0xd2],
};

pub const GUID_DEVINTERFACE_DISK: Guid = Guid {
    data1: 0x53f5_6307,
    data2: 0xb6bf,
    data3: 0x11d0,
    data4: [0x94, 0xf2, 0x00, 0xa0, 0xc9, 0x1e, 0xfb, 0x8b],
};

pub const GUID_DEVCLASS_SCSIADAPTER: Guid = Guid {
    data1: 0x4d36_e97b,
    data2: 0xe325,
    data3: 0x11ce,
    data4: [0xbf, 0xc1, 0x08, 0x00, 0x2b, 0xe1, 0x03, 0x18],
};

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct LhStorSqEntry {
    pub request_id: u64,
    pub byte_offset: u64,
    pub byte_length: u32,
    pub arena_offset: u32,
    pub opcode: u16,
    pub flags: u16,
    pub reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct LhStorCqEntry {
    pub request_id: u64,
    pub bytes_transferred: u32,
    pub scsi_status: u8,
    pub sense_key: u8,
    pub asc: u8,
    pub ascq: u8,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct LhStorUnmapRange {
    pub byte_offset: u64,
    pub byte_length: u64,
}

const RING_PAD_BYTES: usize =
    0x10000 - 256 - (LHSTOR_RING_CAPACITY * 32) - (LHSTOR_RING_CAPACITY * 16);

#[repr(C)]
pub struct LhStorSharedRegion {
    pub magic: AtomicU32,
    pub abi_version: AtomicU32,
    pub sq_head: AtomicU32,
    pub sq_tail: AtomicU32,
    pub cq_head: AtomicU32,
    pub cq_tail: AtomicU32,
    pub bitmap_valid_blocks: AtomicU32,
    pub stopping: AtomicU32,
    pub kernel_direct_reads: AtomicI64,
    pub kernel_direct_writes: AtomicI64,
    pub ring_requests: AtomicI64,
    pub kernel_revision_delta: AtomicI64,
    pub header_pad: [u8; 192],

    pub sq: [LhStorSqEntry; LHSTOR_RING_CAPACITY],
    pub cq: [UnsafeCell<LhStorCqEntry>; LHSTOR_RING_CAPACITY],
    pub ring_pad: [u8; RING_PAD_BYTES],

    pub alloc_bitmap: [AtomicU8; LHSTOR_BITMAP_MAX_BYTES],
    pub arena: UnsafeCell<[u8; LHSTOR_ARENA_BYTES]>,
}

unsafe impl Sync for LhStorSharedRegion {}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct LhStorIoctlHeader {
    pub magic: u32,
    pub opcode: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct LhStorPingResp {
    pub magic: u32,
    pub abi_version: u32,
    pub max_disks: u32,
    pub max_transfer_bytes: u32,
    pub active_disks: u32,
    pub driver_revision: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct LhStorCreateDiskReq {
    pub hdr: LhStorIoctlHeader,
    pub disk_size_bytes: u64,
    pub logical_block_size: u32,
    pub physical_block_size: u32,
    pub flags: u32,
    pub owner_pid: u32,
    pub volume_name: [u8; 128],
    pub serial_number: [u8; 64],
    pub naa_id: [u8; 16],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct LhStorCreateDiskResp {
    pub disk_id: u64,
    pub shared_user_va: u64,
    pub shared_byte_len: u64,
    pub path_id: u8,
    pub target_id: u8,
    pub lun_id: u8,
    pub reserved: [u8; 5],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct LhStorRemoveDiskReq {
    pub hdr: LhStorIoctlHeader,
    pub disk_id: u64,
    pub force: u32,
    pub reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct LhStorRemoveDiskResp {
    pub flushed_revision_delta: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct LhStorBindDirectReq {
    pub hdr: LhStorIoctlHeader,
    pub disk_id: u64,
    pub enable_direct_read: u32,
    pub enable_direct_write: u32,
    pub bitmap_valid_blocks: u32,
    pub nt_path_chars: u32,
    pub nt_path: [u16; 260],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct LhStorUnbindDirectReq {
    pub hdr: LhStorIoctlHeader,
    pub disk_id: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct LhStorUnbindDirectResp {
    pub flushed_revision_delta: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct LhStorRingEnterReq {
    pub hdr: LhStorIoctlHeader,
    pub disk_id: u64,
    pub wait_for_sq: u32,
    pub timeout_ms: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct LhStorRingEnterResp {
    pub cq_completed: u32,
    pub sq_available: u32,
    pub stopping: u32,
    pub reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct LhStorResizeDiskReq {
    pub hdr: LhStorIoctlHeader,
    pub disk_id: u64,
    pub new_size_bytes: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct LhStorQueryDiskReq {
    pub hdr: LhStorIoctlHeader,
    pub disk_id: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct LhStorQueryDiskResp {
    pub disk_id: u64,
    pub disk_size_bytes: u64,
    pub kernel_direct_reads: i64,
    pub kernel_direct_writes: i64,
    pub ring_requests: i64,
    pub kernel_revision_delta: i64,
    pub path_id: u8,
    pub target_id: u8,
    pub lun_id: u8,
    pub direct_read_enabled: u8,
    pub direct_write_enabled: u8,
    pub reserved: [u8; 3],
}

// Compile-time ABI parity checks against clang-18 / lhstor_abi.h
const _: () = assert!(size_of::<LhStorSqEntry>() == 32);
const _: () = assert!(size_of::<LhStorCqEntry>() == 16);
const _: () = assert!(size_of::<LhStorUnmapRange>() == 16);
const _: () = assert!(size_of::<LhStorSharedRegion>() == 17_891_328);
const _: () = assert!(offset_of!(LhStorSharedRegion, sq) == 256);
const _: () = assert!(offset_of!(LhStorSharedRegion, cq) == 8448);
const _: () = assert!(offset_of!(LhStorSharedRegion, alloc_bitmap) == 65_536);
const _: () = assert!(offset_of!(LhStorSharedRegion, arena) == 1_114_112);
const _: () = assert!(size_of::<LhStorIoctlHeader>() == 8);
const _: () = assert!(size_of::<LhStorPingResp>() == 24);
const _: () = assert!(size_of::<LhStorCreateDiskReq>() == 240);
const _: () = assert!(size_of::<LhStorCreateDiskResp>() == 32);
const _: () = assert!(size_of::<LhStorRemoveDiskReq>() == 24);
const _: () = assert!(size_of::<LhStorRemoveDiskResp>() == 8);
const _: () = assert!(size_of::<LhStorBindDirectReq>() == 552);
const _: () = assert!(size_of::<LhStorUnbindDirectReq>() == 16);
const _: () = assert!(size_of::<LhStorUnbindDirectResp>() == 8);
const _: () = assert!(size_of::<LhStorRingEnterReq>() == 24);
const _: () = assert!(size_of::<LhStorRingEnterResp>() == 16);
const _: () = assert!(size_of::<LhStorResizeDiskReq>() == 24);
const _: () = assert!(size_of::<LhStorQueryDiskReq>() == 16);
const _: () = assert!(size_of::<LhStorQueryDiskResp>() == 56);

/// Deterministically derives a unique 24-hex-char serial number and 16-byte IEEE NAA-6
/// VPD 0x83 identifier from the Longhorn volume name so Windows disk.sys never collides
/// disk signatures across volumes.
pub fn derive_disk_identity(volume_name: &str) -> (String, [u8; 16]) {
    // Two independent FNV-1a 64-bit hashes with domain separation
    let h1 = fnv1a_64(b"lhstor-naa-hi:", volume_name.as_bytes());
    let h2 = fnv1a_64(b"lhstor-naa-lo:", volume_name.as_bytes());

    let serial = format!("LH{:016X}{:06X}", h1, h2 & 0x00FF_FFFF);
    let mut naa = [0u8; 16];
    // NAA = 6 (IEEE Registered Extended), OUI = 0x014050 (private local OUI prefix)
    naa[0] = 0x60 | ((h1 >> 60) as u8 & 0x0F);
    naa[1] = 0x14;
    naa[2] = 0x05;
    naa[3] = (h1 >> 48) as u8;
    naa[4..12].copy_from_slice(&h1.to_be_bytes());
    naa[12..16].copy_from_slice(&(h2 as u32).to_be_bytes());
    (serial, naa)
}

fn fnv1a_64(prefix: &[u8], data: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in prefix.iter().chain(data.iter()) {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_derive_disk_identity_uniqueness() {
        let (s1, n1) = derive_disk_identity("pvc-11111111-2222-3333-4444-555555555555");
        let (s2, n2) = derive_disk_identity("pvc-11111111-2222-3333-4444-555555555556");
        assert_ne!(s1, s2);
        assert_ne!(n1, n2);
        assert_eq!(s1.len(), 24);
        assert_eq!(n1[0] >> 4, 6);
    }
}
