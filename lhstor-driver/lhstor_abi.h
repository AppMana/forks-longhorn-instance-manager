#ifndef LHSTOR_ABI_H
#define LHSTOR_ABI_H

#ifdef _KERNEL_MODE
#include <ntifs.h>
typedef UINT8  lh_u8;
typedef UINT16 lh_u16;
typedef UINT32 lh_u32;
typedef UINT64 lh_u64;
typedef INT64  lh_i64;
#else
#include <stdint.h>
typedef uint8_t  lh_u8;
typedef uint16_t lh_u16;
typedef uint32_t lh_u32;
typedef uint64_t lh_u64;
typedef int64_t  lh_i64;
#endif

/* {7B2D49A1-91E4-4C6F-A8E2-3C90F41B77D2} */
#ifdef _KERNEL_MODE
static const GUID LHSTOR_ADAPTER_GUID = {
    0x7b2d49a1, 0x91e4, 0x4c6f, { 0xa8, 0xe2, 0x3c, 0x90, 0xf4, 0x1b, 0x77, 0xd2 }
};
#endif

#define LHSTOR_HARDWARE_ID            "root\\lhstor"
#define LHSTOR_MAGIC                  0x52545348U /* 'HSTR' */
#define LHSTOR_ABI_VERSION            1U
#define LHSTOR_DRIVER_REVISION        3U

#define LHSTOR_MAX_TARGETS            8U
#define LHSTOR_MAX_LUNS_PER_TARGET    8U
#define LHSTOR_MAX_DISKS              (LHSTOR_MAX_TARGETS * LHSTOR_MAX_LUNS_PER_TARGET)

#define LHSTOR_MAX_TRANSFER_BYTES     (2U * 1024U * 1024U)
#define LHSTOR_RING_CAPACITY          256U
#define LHSTOR_RING_MASK              (LHSTOR_RING_CAPACITY - 1U)

#define LHSTOR_ARENA_PAGE_BYTES       (64U * 1024U)
#define LHSTOR_ARENA_PAGES            256U
#define LHSTOR_ARENA_BYTES            (LHSTOR_ARENA_PAGE_BYTES * LHSTOR_ARENA_PAGES) /* 16 MiB */

/* 1 MiB bitmap = 8,388,608 x 4 KiB blocks = 32 GiB covered directly in ring-0 */
#define LHSTOR_BITMAP_MAX_BYTES       (1024U * 1024U)
#define LHSTOR_BLOCK_BYTES            4096ULL

#define LHSTOR_DISK_FLAG_READONLY      (1U << 0)
#define LHSTOR_DISK_FLAG_FLUSH         (1U << 1)
#define LHSTOR_DISK_FLAG_FUA           (1U << 2)
#define LHSTOR_DISK_FLAG_UNMAP         (1U << 3)
#define LHSTOR_DISK_FLAG_REATTACH_ONLY (1U << 4)

/* Service IRP opcodes (sent via IOCTL_MINIPORT_PROCESS_SERVICE_IRP) */
#define LHSTOR_OP_PING                1U
#define LHSTOR_OP_CREATE_DISK         2U
#define LHSTOR_OP_REMOVE_DISK         3U
#define LHSTOR_OP_BIND_DIRECT         4U
#define LHSTOR_OP_UNBIND_DIRECT       5U
#define LHSTOR_OP_RING_ENTER          6U
#define LHSTOR_OP_RESIZE_DISK         7U
#define LHSTOR_OP_QUERY_DISK          8U

/* Ring request opcodes */
#define LHSTOR_REQ_READ               1U
#define LHSTOR_REQ_WRITE              2U
#define LHSTOR_REQ_FLUSH              3U
#define LHSTOR_REQ_UNMAP              4U

#define LHSTOR_REQ_FLAG_FUA           (1U << 0)

#pragma pack(push, 8)

typedef struct _LhStorSqEntry {
    lh_u64 request_id;
    lh_u64 byte_offset;
    lh_u32 byte_length;
    lh_u32 arena_offset;
    lh_u16 opcode;
    lh_u16 flags;
    lh_u32 reserved;
} LhStorSqEntry; /* 32 bytes */

typedef struct _LhStorCqEntry {
    lh_u64 request_id;
    lh_u32 bytes_transferred;
    lh_u8  scsi_status;
    lh_u8  sense_key;
    lh_u8  asc;
    lh_u8  ascq;
} LhStorCqEntry; /* 16 bytes */

typedef struct _LhStorUnmapRange {
    lh_u64 byte_offset;
    lh_u64 byte_length;
} LhStorUnmapRange; /* 16 bytes */

/*
 * Shared memory region mapped into both kernel non-paged system space and
 * lh-dataplane-rs user space via a SEC_COMMIT section.
 *
 * Layout:
 *   0x000000 .. 0x000100 : Header (cacheline-separated indices & counters)
 *   0x000100 .. 0x002100 : SQ ring (256 * 32 = 8192 bytes)
 *   0x002100 .. 0x003100 : CQ ring (256 * 16 = 4096 bytes)
 *   0x003100 .. 0x010000 : Padding to 64 KiB boundary
 *   0x010000 .. 0x110000 : Ring-0 LHAM 4 KiB set-bitmap (1 MiB -> 32 GiB coverage)
 *   0x110000 .. 0x1110000: 16 MiB 4 KiB-page-aligned I/O data arena
 */
typedef struct _LhStorSharedRegion {
    volatile lh_u32 magic;
    volatile lh_u32 abi_version;
    volatile lh_u32 sq_head;
    volatile lh_u32 sq_tail;
    volatile lh_u32 cq_head;
    volatile lh_u32 cq_tail;
    volatile lh_u32 bitmap_valid_blocks;
    volatile lh_u32 stopping;
    volatile lh_i64 kernel_direct_reads;
    volatile lh_i64 kernel_direct_writes;
    volatile lh_i64 ring_requests;
    volatile lh_i64 kernel_revision_delta;
    lh_u8           header_pad[192];

    LhStorSqEntry   sq[LHSTOR_RING_CAPACITY];
    LhStorCqEntry   cq[LHSTOR_RING_CAPACITY];
    lh_u8           ring_pad[0x10000 - 256 - (LHSTOR_RING_CAPACITY * 32) - (LHSTOR_RING_CAPACITY * 16)];

    lh_u8           alloc_bitmap[LHSTOR_BITMAP_MAX_BYTES];
    lh_u8           arena[LHSTOR_ARENA_BYTES];
} LhStorSharedRegion;

typedef struct _LhStorIoctlHeader {
    lh_u32 magic;
    lh_u32 opcode;
} LhStorIoctlHeader;

typedef struct _LhStorPingResp {
    lh_u32 magic;
    lh_u32 abi_version;
    lh_u32 max_disks;
    lh_u32 max_transfer_bytes;
    lh_u32 active_disks;
    lh_u32 driver_revision;
} LhStorPingResp;

typedef struct _LhStorCreateDiskReq {
    LhStorIoctlHeader hdr;
    lh_u64            disk_size_bytes;
    lh_u32            logical_block_size;
    lh_u32            physical_block_size;
    lh_u32            flags;
    lh_u32            owner_pid;
    char              volume_name[128];
    char              serial_number[64];
    lh_u8             naa_id[16];
} LhStorCreateDiskReq;

typedef struct _LhStorCreateDiskResp {
    lh_u64 disk_id;
    lh_u64 shared_user_va;
    lh_u64 shared_byte_len;
    lh_u8  path_id;
    lh_u8  target_id;
    lh_u8  lun_id;
    lh_u8  reserved[5];
} LhStorCreateDiskResp;

typedef struct _LhStorRemoveDiskReq {
    LhStorIoctlHeader hdr;
    lh_u64            disk_id;
    lh_u32            force;
    lh_u32            reserved;
} LhStorRemoveDiskReq;

typedef struct _LhStorRemoveDiskResp {
    lh_i64 flushed_revision_delta;
} LhStorRemoveDiskResp;

typedef struct _LhStorBindDirectReq {
    LhStorIoctlHeader hdr;
    lh_u64            disk_id;
    lh_u32            enable_direct_read;
    lh_u32            enable_direct_write;
    lh_u32            bitmap_valid_blocks;
    lh_u32            nt_path_chars;
    lh_u16            nt_path[260];
} LhStorBindDirectReq;

typedef struct _LhStorUnbindDirectReq {
    LhStorIoctlHeader hdr;
    lh_u64            disk_id;
} LhStorUnbindDirectReq;

typedef struct _LhStorUnbindDirectResp {
    lh_i64 flushed_revision_delta;
} LhStorUnbindDirectResp;

typedef struct _LhStorRingEnterReq {
    LhStorIoctlHeader hdr;
    lh_u64            disk_id;
    lh_u32            wait_for_sq;
    lh_u32            timeout_ms;
} LhStorRingEnterReq;

typedef struct _LhStorRingEnterResp {
    lh_u32 cq_completed;
    lh_u32 sq_available;
    lh_u32 stopping;
    lh_u32 reserved;
} LhStorRingEnterResp;

typedef struct _LhStorResizeDiskReq {
    LhStorIoctlHeader hdr;
    lh_u64            disk_id;
    lh_u64            new_size_bytes;
} LhStorResizeDiskReq;

typedef struct _LhStorQueryDiskReq {
    LhStorIoctlHeader hdr;
    lh_u64            disk_id;
} LhStorQueryDiskReq;

typedef struct _LhStorQueryDiskResp {
    lh_u64 disk_id;
    lh_u64 disk_size_bytes;
    lh_i64 kernel_direct_reads;
    lh_i64 kernel_direct_writes;
    lh_i64 ring_requests;
    lh_i64 kernel_revision_delta;
    lh_u8  path_id;
    lh_u8  target_id;
    lh_u8  lun_id;
    lh_u8  direct_read_enabled;
    lh_u8  direct_write_enabled;
    lh_u8  reserved[3];
} LhStorQueryDiskResp;

#pragma pack(pop)

#endif /* LHSTOR_ABI_H */
