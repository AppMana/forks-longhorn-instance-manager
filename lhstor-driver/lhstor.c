#define _AMD64_
#define AMD64
#define _KERNEL_MODE
#define NTDDI_VERSION 0x0A00000A
#define _WIN32_WINNT  0x0A00

#include <ntifs.h>
#include <storport.h>
#include <srbhelper.h>
#include <ntddscsi.h>

#include "lhstor_abi.h"

#define LHSTOR_POOL_TAG        'rSHL'
#define LHSTOR_DIRECT_WORKERS  8U

#ifndef SCSIOP_UNMAP
#define SCSIOP_UNMAP 0x42
#endif

#ifndef VPD_BLOCK_LIMITS
#define VPD_BLOCK_LIMITS 0xB0
#endif

#ifndef VPD_BLOCK_DEVICE_CHARACTERISTICS
#define VPD_BLOCK_DEVICE_CHARACTERISTICS 0xB1
#endif

#ifndef VPD_LOGICAL_BLOCK_PROVISIONING
#define VPD_LOGICAL_BLOCK_PROVISIONING 0xB2
#endif

typedef struct _LHSTOR_PENDING_SRB {
    BOOLEAN Active;
    UINT64  RequestId;
    PVOID   Srb;
    PVOID   SysVa;
    ULONG   ByteLen;
    USHORT  Opcode;
    USHORT  FirstArenaPage;
    USHORT  ArenaPageCount;
} LHSTOR_PENDING_SRB;

typedef struct _LHSTOR_DISK {
    volatile LONG       InUse;
    volatile LONG       Stopping;
    UINT64              DiskId;
    UCHAR               PathId;
    UCHAR               TargetId;
    UCHAR               LunId;
    ULONG               Flags;
    ULONG               LogicalBlockSize;
    ULONG               PhysicalBlockSize;
    volatile LONGLONG   DiskSizeBytes;
    ULONG               OwnerPid;
    CHAR                VolumeName[128];
    CHAR                SerialNumber[64];
    UCHAR               NaaId[16];

    /* Shared kernel/user section */
    PVOID               SectionObject;
    PVOID               SystemViewBase;
    SIZE_T              SystemViewSize;
    PMDL                LockedMdl;
    LhStorSharedRegion* Shared;

    /* Ring synchronization (DISPATCH_LEVEL safe) */
    KSPIN_LOCK          RingLock;
    KEVENT              SqEvent;
    KEVENT              StopEvent;
    ULONG               Generation;
    UINT64              ArenaBitmap[LHSTOR_ARENA_PAGES / 64];
    LHSTOR_PENDING_SRB  Pending[LHSTOR_RING_CAPACITY];
    EX_RUNDOWN_REF      DiskRundown;

    /* Ring-0 Direct NVMe fast-path */
    EX_RUNDOWN_REF      DirectRundown;
    volatile LONG       DirectReadEnabled;
    volatile LONG       DirectWriteEnabled;
    HANDLE              DirectFileHandle;
} LHSTOR_DISK, *PLHSTOR_DISK;

typedef struct _LHSTOR_DIRECT_ITEM {
    LIST_ENTRY   Link;
    PLHSTOR_DISK Disk;
    PVOID        Srb;
    PVOID        SysVa;
    UINT64       ByteOffset;
    ULONG        ByteLen;
    BOOLEAN      IsWrite;
    BOOLEAN      Fua;
    BOOLEAN      IsFlush;
} LHSTOR_DIRECT_ITEM, *PLHSTOR_DIRECT_ITEM;

typedef struct _LHSTOR_ADAPTER_EXT {
    PDEVICE_OBJECT AdapterDeviceObject;
    PDEVICE_OBJECT PhysicalDeviceObject;
    UNICODE_STRING DeviceInterface;
    BOOLEAN        InterfaceEnabled;
    KSPIN_LOCK     AdapterLock;
    KMUTEX         ControlMutex;
    UINT64         NextDiskSeq;

    /* Ring-0 Direct NVMe worker pool */
    KSPIN_LOCK     DirectQueueLock;
    LIST_ENTRY     DirectQueueHead;
    KSEMAPHORE     DirectQueueSem;
    volatile LONG  ShutdownWorkers;
    PVOID          WorkerThreads[LHSTOR_DIRECT_WORKERS];
    ULONG          WorkerCount;

    LHSTOR_DISK    Disks[LHSTOR_MAX_DISKS];
} LHSTOR_ADAPTER_EXT, *PLHSTOR_ADAPTER_EXT;

static PLHSTOR_ADAPTER_EXT g_AdapterExt = NULL;
static PDRIVER_UNLOAD      g_StorPortUnload = NULL;
NTSTATUS DriverEntry(PDRIVER_OBJECT DriverObject, PUNICODE_STRING RegistryPath);
__attribute__((used)) static void* volatile g_LhStorRelocAnchor = (void*)&DriverEntry;

static FORCEINLINE UINT16 LhBswap16(UINT16 x) {
    return (UINT16)((x >> 8) | (x << 8));
}

static FORCEINLINE UINT32 LhBswap32(UINT32 x) {
    return ((x >> 24) & 0x000000FFU) |
           ((x >> 8)  & 0x0000FF00U) |
           ((x << 8)  & 0x00FF0000U) |
           ((x << 24) & 0xFF000000U);
}

static FORCEINLINE UINT64 LhBswap64(UINT64 x) {
    return ((UINT64)LhBswap32((UINT32)(x & 0xFFFFFFFFULL)) << 32) |
           (UINT64)LhBswap32((UINT32)(x >> 32));
}

static PVOID LhStorGetSrbBuffer(PLHSTOR_ADAPTER_EXT Ext, PVOID Srb) {
    PVOID sysVa = NULL;
    if (StorPortGetSystemAddress(Ext, (PSCSI_REQUEST_BLOCK)Srb, &sysVa) == STOR_STATUS_SUCCESS &&
        sysVa != NULL &&
        ((ULONG_PTR)sysVa >= (ULONG_PTR)MM_SYSTEM_RANGE_START)) {
        return sysVa;
    }
    sysVa = SrbGetDataBuffer(Srb);
    if (sysVa != NULL && ((ULONG_PTR)sysVa >= (ULONG_PTR)MM_SYSTEM_RANGE_START)) {
        return sysVa;
    }
    return NULL;
}

static VOID LhStorSetSense(PVOID Srb, UCHAR SenseKey, UCHAR Asc, UCHAR Ascq) {
    PVOID senseBuf = SrbGetSenseInfoBuffer(Srb);
    UCHAR senseLen = SrbGetSenseInfoBufferLength(Srb);
    SrbSetScsiStatus(Srb, SCSISTAT_CHECK_CONDITION);
    if (senseBuf != NULL && senseLen >= 18) {
        PUCHAR b = (PUCHAR)senseBuf;
        RtlZeroMemory(b, senseLen);
        b[0]  = 0x70;
        b[2]  = SenseKey;
        b[7]  = 0x0A;
        b[12] = Asc;
        b[13] = Ascq;
        SrbSetSrbStatus(Srb, SRB_STATUS_AUTOSENSE_VALID | SRB_STATUS_ERROR);
    } else {
        SrbSetSrbStatus(Srb, SRB_STATUS_ERROR);
    }
}

static PLHSTOR_DISK LhStorFindDiskByAddr(PLHSTOR_ADAPTER_EXT Ext, UCHAR PathId, UCHAR TargetId, UCHAR LunId) {
    ULONG idx;
    if (PathId != 0 || TargetId >= LHSTOR_MAX_TARGETS || LunId >= LHSTOR_MAX_LUNS_PER_TARGET) {
        return NULL;
    }
    idx = ((ULONG)TargetId * LHSTOR_MAX_LUNS_PER_TARGET) + (ULONG)LunId;
    if (InterlockedCompareExchange(&Ext->Disks[idx].InUse, 0, 0) == 0) {
        return NULL;
    }
    if (InterlockedCompareExchange(&Ext->Disks[idx].Stopping, 0, 0) != 0) {
        return NULL;
    }
    return &Ext->Disks[idx];
}

static PLHSTOR_DISK LhStorAcquireDiskById(PLHSTOR_ADAPTER_EXT Ext, UINT64 DiskId) {
    KIRQL        irql;
    ULONG        i;
    PLHSTOR_DISK found = NULL;

    KeAcquireSpinLock(&Ext->AdapterLock, &irql);
    for (i = 0; i < LHSTOR_MAX_DISKS; i++) {
        if (Ext->Disks[i].InUse != 0 &&
            Ext->Disks[i].Stopping == 0 &&
            Ext->Disks[i].DiskId == DiskId) {
            if (ExAcquireRundownProtection(&Ext->Disks[i].DiskRundown)) {
                found = &Ext->Disks[i];
            }
            break;
        }
    }
    KeReleaseSpinLock(&Ext->AdapterLock, irql);
    return found;
}

static BOOLEAN LhStorBitmapAllSet(LhStorSharedRegion* Shared, UINT64 ByteOffset, ULONG ByteLen) {
    UINT64 firstBlock = ByteOffset / LHSTOR_BLOCK_BYTES;
    UINT64 lastBlock  = (ByteOffset + (UINT64)ByteLen - 1ULL) / LHSTOR_BLOCK_BYTES;
    UINT64 validLimit = (UINT64)Shared->bitmap_valid_blocks;
    UINT64 maxBits    = (UINT64)LHSTOR_BITMAP_MAX_BYTES * 8ULL;
    UINT64 b;

    if (lastBlock >= validLimit || lastBlock >= maxBits) {
        return FALSE;
    }
    for (b = firstBlock; b <= lastBlock; b++) {
        UCHAR byteVal = Shared->alloc_bitmap[b >> 3];
        if ((byteVal & (UCHAR)(1U << (b & 7ULL))) == 0) {
            return FALSE;
        }
    }
    return TRUE;
}

static VOID LhStorBitmapClearRange(LhStorSharedRegion* Shared, UINT64 ByteOffset, UINT64 ByteLen) {
    UINT64 firstBlock, endOffset, lastBlock, maxBits, b;
    if (ByteLen == 0) {
        return;
    }
    firstBlock = ByteOffset / LHSTOR_BLOCK_BYTES;
    endOffset  = ByteOffset + ByteLen;
    lastBlock  = (endOffset - 1ULL) / LHSTOR_BLOCK_BYTES;
    maxBits    = (UINT64)LHSTOR_BITMAP_MAX_BYTES * 8ULL;
    if (firstBlock >= maxBits) {
        return;
    }
    if (lastBlock >= maxBits) {
        lastBlock = maxBits - 1ULL;
    }
    for (b = firstBlock; b <= lastBlock; b++) {
        Shared->alloc_bitmap[b >> 3] &= (UCHAR)~(1U << (b & 7ULL));
    }
}

static BOOLEAN LhStorAllocArenaPages(PLHSTOR_DISK Disk, USHORT PageCount, PUSHORT OutFirstPage) {
    USHORT run = 0;
    USHORT start = 0;
    USHORT p;
    if (PageCount == 0) {
        *OutFirstPage = 0;
        return TRUE;
    }
    if (PageCount > LHSTOR_ARENA_PAGES) {
        return FALSE;
    }
    for (p = 0; p < LHSTOR_ARENA_PAGES; p++) {
        UINT64 word = Disk->ArenaBitmap[p >> 6];
        BOOLEAN used = (word & (1ULL << (p & 63))) != 0;
        if (!used) {
            if (run == 0) {
                start = p;
            }
            run++;
            if (run == PageCount) {
                USHORT k;
                for (k = start; k < start + PageCount; k++) {
                    Disk->ArenaBitmap[k >> 6] |= (1ULL << (k & 63));
                }
                *OutFirstPage = start;
                return TRUE;
            }
        } else {
            run = 0;
        }
    }
    return FALSE;
}

static VOID LhStorFreeArenaPages(PLHSTOR_DISK Disk, USHORT FirstPage, USHORT PageCount) {
    USHORT k;
    for (k = FirstPage; k < FirstPage + PageCount && k < LHSTOR_ARENA_PAGES; k++) {
        Disk->ArenaBitmap[k >> 6] &= ~(1ULL << (k & 63));
    }
}

static VOID LhStorDirectWorkerThread(PVOID Context) {
    PLHSTOR_ADAPTER_EXT Ext = (PLHSTOR_ADAPTER_EXT)Context;
    HANDLE              evHandle = NULL;
    OBJECT_ATTRIBUTES   evOa;
    PVOID               bounceBuf = NULL;

    InitializeObjectAttributes(&evOa, NULL, OBJ_KERNEL_HANDLE, NULL, NULL);
    if (!NT_SUCCESS(ZwCreateEvent(&evHandle, EVENT_ALL_ACCESS, &evOa, SynchronizationEvent, FALSE))) {
        PsTerminateSystemThread(STATUS_INSUFFICIENT_RESOURCES);
        return;
    }
    bounceBuf = ExAllocatePool2(POOL_FLAG_NON_PAGED, LHSTOR_MAX_TRANSFER_BYTES, LHSTOR_POOL_TAG);

    for (;;) {
        PLIST_ENTRY         entry;
        PLHSTOR_DIRECT_ITEM item;
        KIRQL               irql;
        NTSTATUS            status;
        IO_STATUS_BLOCK     iosb;
        LARGE_INTEGER       liOff;
        PVOID               ioBuf;
        BOOLEAN             usedBounce = FALSE;

        KeWaitForSingleObject(&Ext->DirectQueueSem, Executive, KernelMode, FALSE, NULL);
        if (InterlockedCompareExchange(&Ext->ShutdownWorkers, 0, 0) != 0) {
            break;
        }

        KeAcquireSpinLock(&Ext->DirectQueueLock, &irql);
        if (IsListEmpty(&Ext->DirectQueueHead)) {
            KeReleaseSpinLock(&Ext->DirectQueueLock, irql);
            continue;
        }
        entry = RemoveHeadList(&Ext->DirectQueueHead);
        KeReleaseSpinLock(&Ext->DirectQueueLock, irql);

        item = CONTAINING_RECORD(entry, LHSTOR_DIRECT_ITEM, Link);
        liOff.QuadPart = (LONGLONG)item->ByteOffset;
        RtlZeroMemory(&iosb, sizeof(iosb));
        ioBuf = item->SysVa;

        if (item->IsFlush) {
            status = ZwFlushBuffersFile(item->Disk->DirectFileHandle, &iosb);
            if (status == STATUS_PENDING) {
                ZwWaitForSingleObject(evHandle, FALSE, NULL);
                status = iosb.Status;
            }
            if (NT_SUCCESS(status)) {
                SrbSetDataTransferLength(item->Srb, 0);
                SrbSetScsiStatus(item->Srb, SCSISTAT_GOOD);
                SrbSetSrbStatus(item->Srb, SRB_STATUS_SUCCESS);
            } else {
                SrbSetDataTransferLength(item->Srb, 0);
                LhStorSetSense(item->Srb, SCSI_SENSE_MEDIUM_ERROR, 0x0C, 0x00);
            }
            StorPortNotification(RequestComplete, Ext, item->Srb);
            ExReleaseRundownProtection(&item->Disk->DirectRundown);
            ExReleaseRundownProtection(&item->Disk->DiskRundown);
            ExFreePoolWithTag(item, LHSTOR_POOL_TAG);
            continue;
        }

        if ((((ULONG_PTR)ioBuf & 0xFFFULL) != 0) && bounceBuf != NULL && item->ByteLen <= LHSTOR_MAX_TRANSFER_BYTES) {
            usedBounce = TRUE;
            ioBuf = bounceBuf;
            if (item->IsWrite) {
                RtlCopyMemory(bounceBuf, item->SysVa, item->ByteLen);
            }
        }

        if (item->IsWrite) {
            status = ZwWriteFile(
                item->Disk->DirectFileHandle,
                evHandle,
                NULL,
                NULL,
                &iosb,
                ioBuf,
                item->ByteLen,
                &liOff,
                NULL);
        } else {
            status = ZwReadFile(
                item->Disk->DirectFileHandle,
                evHandle,
                NULL,
                NULL,
                &iosb,
                ioBuf,
                item->ByteLen,
                &liOff,
                NULL);
        }
        if (status == STATUS_PENDING) {
            ZwWaitForSingleObject(evHandle, FALSE, NULL);
            status = iosb.Status;
        }
        if (NT_SUCCESS(status) && iosb.Information == item->ByteLen && item->IsWrite && item->Fua) {
            IO_STATUS_BLOCK flushIosb;
            NTSTATUS        flushSt;
            RtlZeroMemory(&flushIosb, sizeof(flushIosb));
            flushSt = ZwFlushBuffersFile(item->Disk->DirectFileHandle, &flushIosb);
            if (flushSt == STATUS_PENDING) {
                ZwWaitForSingleObject(evHandle, FALSE, NULL);
                flushSt = flushIosb.Status;
            }
            if (!NT_SUCCESS(flushSt)) {
                status = flushSt;
            }
        }

        if (NT_SUCCESS(status) && iosb.Information == item->ByteLen) {
            if (!item->IsWrite && usedBounce) {
                RtlCopyMemory(item->SysVa, bounceBuf, item->ByteLen);
            }
            if (item->IsWrite) {
                InterlockedIncrement64(&item->Disk->Shared->kernel_direct_writes);
            } else {
                InterlockedIncrement64(&item->Disk->Shared->kernel_direct_reads);
            }
            SrbSetDataTransferLength(item->Srb, item->ByteLen);
            SrbSetScsiStatus(item->Srb, SCSISTAT_GOOD);
            SrbSetSrbStatus(item->Srb, SRB_STATUS_SUCCESS);
        } else {
            SrbSetDataTransferLength(item->Srb, 0);
            LhStorSetSense(item->Srb, SCSI_SENSE_MEDIUM_ERROR,
                           item->IsWrite ? 0x0C : 0x11, 0x00);
        }

        StorPortNotification(RequestComplete, Ext, item->Srb);
        ExReleaseRundownProtection(&item->Disk->DirectRundown);
        ExReleaseRundownProtection(&item->Disk->DiskRundown);
        ExFreePoolWithTag(item, LHSTOR_POOL_TAG);
    }

    if (bounceBuf != NULL) {
        ExFreePoolWithTag(bounceBuf, LHSTOR_POOL_TAG);
    }
    if (evHandle != NULL) {
        ZwClose(evHandle);
    }
    PsTerminateSystemThread(STATUS_SUCCESS);
}

static BOOLEAN LhStorParseReadWriteCdb(
    PCDB     Cdb,
    PBOOLEAN OutIsWrite,
    PUINT64  OutLba,
    PULONG   OutBlocks,
    PBOOLEAN OutFua)
{
    UCHAR op = Cdb->AsByte[0];
    *OutFua = FALSE;
    switch (op) {
    case SCSIOP_READ6:
    case SCSIOP_WRITE6:
        *OutIsWrite = (op == SCSIOP_WRITE6);
        *OutLba = ((UINT64)(Cdb->AsByte[1] & 0x1F) << 16) |
                  ((UINT64)Cdb->AsByte[2] << 8) |
                  (UINT64)Cdb->AsByte[3];
        *OutBlocks = (Cdb->AsByte[4] == 0) ? 256U : (ULONG)Cdb->AsByte[4];
        return TRUE;
    case SCSIOP_READ:
    case SCSIOP_WRITE:
    case SCSIOP_WRITE_VERIFY:
        *OutIsWrite = (op != SCSIOP_READ);
        *OutFua = (Cdb->AsByte[1] & 0x08) != 0;
        *OutLba = ((UINT64)Cdb->AsByte[2] << 24) |
                  ((UINT64)Cdb->AsByte[3] << 16) |
                  ((UINT64)Cdb->AsByte[4] << 8) |
                  (UINT64)Cdb->AsByte[5];
        *OutBlocks = ((ULONG)Cdb->AsByte[7] << 8) | (ULONG)Cdb->AsByte[8];
        return TRUE;
    case SCSIOP_READ12:
    case SCSIOP_WRITE12:
    case SCSIOP_WRITE_VERIFY12:
        *OutIsWrite = (op != SCSIOP_READ12);
        *OutFua = (Cdb->AsByte[1] & 0x08) != 0;
        *OutLba = ((UINT64)Cdb->AsByte[2] << 24) |
                  ((UINT64)Cdb->AsByte[3] << 16) |
                  ((UINT64)Cdb->AsByte[4] << 8) |
                  (UINT64)Cdb->AsByte[5];
        *OutBlocks = ((ULONG)Cdb->AsByte[6] << 24) |
                     ((ULONG)Cdb->AsByte[7] << 16) |
                     ((ULONG)Cdb->AsByte[8] << 8) |
                     (ULONG)Cdb->AsByte[9];
        return TRUE;
    case SCSIOP_READ16:
    case SCSIOP_WRITE16:
    case SCSIOP_WRITE_VERIFY16:
        *OutIsWrite = (op != SCSIOP_READ16);
        *OutFua = (Cdb->AsByte[1] & 0x08) != 0;
        *OutLba = ((UINT64)Cdb->AsByte[2] << 56) |
                  ((UINT64)Cdb->AsByte[3] << 48) |
                  ((UINT64)Cdb->AsByte[4] << 40) |
                  ((UINT64)Cdb->AsByte[5] << 32) |
                  ((UINT64)Cdb->AsByte[6] << 24) |
                  ((UINT64)Cdb->AsByte[7] << 16) |
                  ((UINT64)Cdb->AsByte[8] << 8) |
                  (UINT64)Cdb->AsByte[9];
        *OutBlocks = ((ULONG)Cdb->AsByte[10] << 24) |
                     ((ULONG)Cdb->AsByte[11] << 16) |
                     ((ULONG)Cdb->AsByte[12] << 8) |
                     (ULONG)Cdb->AsByte[13];
        return TRUE;
    default:
        return FALSE;
    }
}

static UCHAR LhStorHandleInquiry(PLHSTOR_ADAPTER_EXT Ext, PLHSTOR_DISK Disk, PVOID Srb, PCDB Cdb) {
    PVOID  buf = LhStorGetSrbBuffer(Ext, Srb);
    ULONG  bufLen = SrbGetDataTransferLength(Srb);
    if (buf == NULL || bufLen < 4) {
        return SRB_STATUS_INVALID_REQUEST;
    }
    RtlZeroMemory(buf, bufLen);

    if ((Cdb->CDB6INQUIRY3.EnableVitalProductData & 1) == 0) {
        PINQUIRYDATA inq;
        ULONG copyLen;
        if (Cdb->CDB6INQUIRY3.PageCode != 0) {
            LhStorSetSense(Srb, SCSI_SENSE_ILLEGAL_REQUEST, SCSI_ADSENSE_INVALID_CDB, 0);
            return SrbGetSrbStatus(Srb);
        }
        if (bufLen < sizeof(INQUIRYDATA)) {
            INQUIRYDATA tmp = {0};
            tmp.DeviceType = DIRECT_ACCESS_DEVICE;
            tmp.DeviceTypeQualifier = DEVICE_CONNECTED;
            tmp.Versions = 6; /* SPC-4 */
            tmp.ResponseDataFormat = 2;
            tmp.HiSupport = 1;
            tmp.CommandQueue = 1;
            tmp.AdditionalLength = sizeof(INQUIRYDATA) - 5;
            RtlCopyMemory(tmp.VendorId, "LONGHORN", 8);
            RtlCopyMemory(tmp.ProductId, "LHSTOR DIRECT   ", 16);
            RtlCopyMemory(tmp.ProductRevisionLevel, "1.0 ", 4);
            copyLen = bufLen;
            RtlCopyMemory(buf, &tmp, copyLen);
            SrbSetDataTransferLength(Srb, copyLen);
            return SRB_STATUS_SUCCESS;
        }
        inq = (PINQUIRYDATA)buf;
        inq->DeviceType = DIRECT_ACCESS_DEVICE;
        inq->DeviceTypeQualifier = DEVICE_CONNECTED;
        inq->Versions = 6;
        inq->ResponseDataFormat = 2;
        inq->HiSupport = 1;
        inq->CommandQueue = 1;
        inq->AdditionalLength = sizeof(INQUIRYDATA) - 5;
        RtlCopyMemory(inq->VendorId, "LONGHORN", 8);
        RtlCopyMemory(inq->ProductId, "LHSTOR DIRECT   ", 16);
        RtlCopyMemory(inq->ProductRevisionLevel, "1.0 ", 4);
        SrbSetDataTransferLength(Srb, sizeof(INQUIRYDATA));
        return SRB_STATUS_SUCCESS;
    }

    UCHAR  tmp[64];
    ULONG  total = 0;
    ULONG  copyLen;
    RtlZeroMemory(tmp, sizeof(tmp));

    switch (Cdb->CDB6INQUIRY3.PageCode) {
    case VPD_SUPPORTED_PAGES: {
        static const UCHAR pages[] = {
            VPD_SUPPORTED_PAGES,
            VPD_SERIAL_NUMBER,
            VPD_DEVICE_IDENTIFIERS,
            VPD_BLOCK_LIMITS,
            VPD_BLOCK_DEVICE_CHARACTERISTICS,
            VPD_LOGICAL_BLOCK_PROVISIONING
        };
        total = 4U + (ULONG)sizeof(pages);
        tmp[0] = DIRECT_ACCESS_DEVICE;
        tmp[1] = VPD_SUPPORTED_PAGES;
        tmp[3] = (UCHAR)sizeof(pages);
        RtlCopyMemory(&tmp[4], pages, sizeof(pages));
        break;
    }
    case VPD_SERIAL_NUMBER: {
        ULONG slen = 0;
        while (slen < 56U && Disk->SerialNumber[slen] != '\0') {
            slen++;
        }
        if (slen == 0) {
            tmp[4] = '0';
            slen = 1;
        } else {
            RtlCopyMemory(&tmp[4], Disk->SerialNumber, slen);
        }
        total = 4U + slen;
        tmp[0] = DIRECT_ACCESS_DEVICE;
        tmp[1] = VPD_SERIAL_NUMBER;
        tmp[3] = (UCHAR)slen;
        break;
    }
    case VPD_DEVICE_IDENTIFIERS: {
        /* 4-byte VPD header + 4-byte descriptor header + 16-byte NAA-6 ID = 24 bytes */
        total = 24U;
        tmp[0] = DIRECT_ACCESS_DEVICE;
        tmp[1] = VPD_DEVICE_IDENTIFIERS;
        tmp[2] = 0;
        tmp[3] = 20;
        tmp[4] = 0x01; /* Binary code set */
        tmp[5] = 0x03; /* NAA identifier */
        tmp[6] = 0x00;
        tmp[7] = 16;
        RtlCopyMemory(&tmp[8], Disk->NaaId, 16);
        break;
    }
    case VPD_BLOCK_LIMITS: {
        UINT32 maxXferBlocks = LHSTOR_MAX_TRANSFER_BYTES / Disk->LogicalBlockSize;
        UINT32 optXferBlocks = (256U * 1024U) / Disk->LogicalBlockSize;
        UINT32 maxUnmapLba   = (256U * 1024U * 1024U) / Disk->LogicalBlockSize;
        UINT32 maxUnmapDesc  = 64U;
        UINT32 optUnmapGran  = (ULONG)(LHSTOR_BLOCK_BYTES / Disk->LogicalBlockSize);
        total = 64U;
        tmp[0] = DIRECT_ACCESS_DEVICE;
        tmp[1] = VPD_BLOCK_LIMITS;
        tmp[2] = 0;
        tmp[3] = 0x3C;
        *(PUINT16)&tmp[6]  = LhBswap16((UINT16)optUnmapGran);
        *(PUINT32)&tmp[8]  = LhBswap32(maxXferBlocks);
        *(PUINT32)&tmp[12] = LhBswap32(optXferBlocks);
        if (Disk->Flags & LHSTOR_DISK_FLAG_UNMAP) {
            *(PUINT32)&tmp[20] = LhBswap32(maxUnmapLba);
            *(PUINT32)&tmp[24] = LhBswap32(maxUnmapDesc);
            *(PUINT32)&tmp[28] = LhBswap32(optUnmapGran);
        }
        break;
    }
    case VPD_BLOCK_DEVICE_CHARACTERISTICS: {
        total = 64U;
        tmp[0] = DIRECT_ACCESS_DEVICE;
        tmp[1] = VPD_BLOCK_DEVICE_CHARACTERISTICS;
        tmp[2] = 0;
        tmp[3] = 0x3C;
        tmp[4] = 0x00;
        tmp[5] = 0x01; /* Non-rotating SSD (0x0001) */
        if (Disk->Flags & LHSTOR_DISK_FLAG_FUA) {
            tmp[8] = 0x02; /* FUAB */
        }
        break;
    }
    case VPD_LOGICAL_BLOCK_PROVISIONING: {
        total = 8U;
        tmp[0] = DIRECT_ACCESS_DEVICE;
        tmp[1] = VPD_LOGICAL_BLOCK_PROVISIONING;
        tmp[2] = 0;
        tmp[3] = 4;
        if (Disk->Flags & LHSTOR_DISK_FLAG_UNMAP) {
            tmp[5] = 0x84; /* LBPU = 1, LBPRZ = 1 */
            tmp[6] = 0x02; /* Thin provisioned */
        }
        break;
    }
    default:
        LhStorSetSense(Srb, SCSI_SENSE_ILLEGAL_REQUEST, SCSI_ADSENSE_INVALID_CDB, 0);
        return SrbGetSrbStatus(Srb);
    }

    copyLen = (bufLen < total) ? bufLen : total;
    RtlCopyMemory(buf, tmp, copyLen);
    SrbSetDataTransferLength(Srb, copyLen);
    return SRB_STATUS_SUCCESS;
}

static UCHAR LhStorHandleReadCapacity(PLHSTOR_ADAPTER_EXT Ext, PLHSTOR_DISK Disk, PVOID Srb, PCDB Cdb) {
    PVOID  buf = LhStorGetSrbBuffer(Ext, Srb);
    ULONG  bufLen = SrbGetDataTransferLength(Srb);
    UINT64 diskBytes = (UINT64)InterlockedCompareExchange64(&Disk->DiskSizeBytes, 0, 0);
    UINT64 blocks = diskBytes / Disk->LogicalBlockSize;
    UINT64 maxLba = (blocks > 0) ? (blocks - 1ULL) : 0ULL;
    PUCHAR p = (PUCHAR)buf;

    if (buf == NULL || blocks == 0) {
        return SRB_STATUS_INVALID_REQUEST;
    }
    RtlZeroMemory(buf, bufLen);

    if (Cdb->AsByte[0] == SCSIOP_READ_CAPACITY) {
        if (bufLen < 8) {
            return SRB_STATUS_INVALID_REQUEST;
        }
        *(PUINT32)&p[0] = LhBswap32((maxLba >= 0xFFFFFFFFULL) ? 0xFFFFFFFFU : (UINT32)maxLba);
        *(PUINT32)&p[4] = LhBswap32(Disk->LogicalBlockSize);
        SrbSetDataTransferLength(Srb, 8);
        return SRB_STATUS_SUCCESS;
    }

    if (Cdb->AsByte[0] == SCSIOP_READ_CAPACITY16) {
        UCHAR sa = (UCHAR)(Cdb->AsByte[1] & 0x1F);
        ULONG retLen;
        if (sa == SERVICE_ACTION_GET_LBA_STATUS) {
            UINT64 startLba = ((UINT64)Cdb->AsByte[2] << 56) |
                              ((UINT64)Cdb->AsByte[3] << 48) |
                              ((UINT64)Cdb->AsByte[4] << 40) |
                              ((UINT64)Cdb->AsByte[5] << 32) |
                              ((UINT64)Cdb->AsByte[6] << 24) |
                              ((UINT64)Cdb->AsByte[7] << 16) |
                              ((UINT64)Cdb->AsByte[8] << 8) |
                              (UINT64)Cdb->AsByte[9];
            UINT64 rem;
            if (startLba >= blocks) {
                LhStorSetSense(Srb, SCSI_SENSE_ILLEGAL_REQUEST, SCSI_ADSENSE_ILLEGAL_BLOCK, 0);
                return SrbGetSrbStatus(Srb);
            }
            if (bufLen < 8) {
                return SRB_STATUS_INVALID_REQUEST;
            }
            rem = blocks - startLba;
            *(PUINT32)&p[0] = LhBswap32(20U);
            if (bufLen >= 24) {
                *(PUINT64)&p[8]  = LhBswap64(startLba);
                *(PUINT32)&p[16] = LhBswap32((rem > 0xFFFFFFFFULL) ? 0xFFFFFFFFU : (UINT32)rem);
                p[20] = 0x00;
            }
            retLen = (bufLen >= 24) ? 24 : bufLen;
            SrbSetDataTransferLength(Srb, retLen);
            return SRB_STATUS_SUCCESS;
        }
        if (sa != SERVICE_ACTION_READ_CAPACITY16 || bufLen < 12) {
            LhStorSetSense(Srb, SCSI_SENSE_ILLEGAL_REQUEST, SCSI_ADSENSE_INVALID_CDB, 0);
            return SrbGetSrbStatus(Srb);
        }
        *(PUINT64)&p[0] = LhBswap64(maxLba);
        *(PUINT32)&p[8] = LhBswap32(Disk->LogicalBlockSize);
        if (bufLen >= 16) {
            p[13] = 3; /* 2^3 * 512 = 4096 physical sector size */
            if (Disk->Flags & LHSTOR_DISK_FLAG_UNMAP) {
                p[14] = 0xC0; /* LBPME = 1, LBPRZ = 1 */
            }
        }
        retLen = (bufLen >= 32) ? 32 : bufLen;
        SrbSetDataTransferLength(Srb, retLen);
        return SRB_STATUS_SUCCESS;
    }

    return SRB_STATUS_INVALID_REQUEST;
}

static UCHAR LhStorHandleModeSense(PLHSTOR_ADAPTER_EXT Ext, PLHSTOR_DISK Disk, PVOID Srb, PCDB Cdb) {
    PVOID   buf = LhStorGetSrbBuffer(Ext, Srb);
    ULONG   bufLen = SrbGetDataTransferLength(Srb);
    BOOLEAN is10 = (Cdb->AsByte[0] == SCSIOP_MODE_SENSE10);
    UCHAR   pageCode = Cdb->AsByte[2] & 0x3F;
    UCHAR   pc = (Cdb->AsByte[2] >> 6) & 0x03;
    UCHAR   devSpec = 0;
    UCHAR   tmp[36];
    ULONG   hdrLen = is10 ? 8U : 4U;
    ULONG   pageLen = 0;
    ULONG   total, copyLen;

    if (buf == NULL || bufLen == 0) {
        return SRB_STATUS_INVALID_REQUEST;
    }
    if (pc == 1 || (pageCode != 0x00 && pageCode != 0x08 && pageCode != 0x3F && pageCode != 0x1C)) {
        LhStorSetSense(Srb, SCSI_SENSE_ILLEGAL_REQUEST, SCSI_ADSENSE_INVALID_CDB, 0);
        return SrbGetSrbStatus(Srb);
    }
    RtlZeroMemory(tmp, sizeof(tmp));
    RtlZeroMemory(buf, bufLen);

    if (Disk->Flags & LHSTOR_DISK_FLAG_READONLY) {
        devSpec |= 0x80;
    }
    if (Disk->Flags & LHSTOR_DISK_FLAG_FUA) {
        devSpec |= 0x10; /* DPOFUA */
    }

    if (pageCode == 0x08 || pageCode == 0x3F) {
        PUCHAR cp = tmp + hdrLen;
        cp[0] = 0x08;
        cp[1] = 0x12;
        if ((Disk->Flags & LHSTOR_DISK_FLAG_FLUSH) && pc != 1) {
            cp[2] = 0x04; /* WCE = 1 */
        }
        pageLen = 20U;
    }

    if (is10) {
        UINT16 mdLen = (UINT16)(6U + pageLen);
        *(PUINT16)&tmp[0] = LhBswap16(mdLen);
        tmp[3] = devSpec;
    } else {
        tmp[0] = (UCHAR)(3U + pageLen);
        tmp[2] = devSpec;
    }

    total   = hdrLen + pageLen;
    copyLen = (bufLen < total) ? bufLen : total;
    RtlCopyMemory(buf, tmp, copyLen);
    SrbSetDataTransferLength(Srb, copyLen);
    return SRB_STATUS_SUCCESS;
}

static UCHAR LhStorEnqueueRingRequest(
    PLHSTOR_ADAPTER_EXT Ext,
    PLHSTOR_DISK        Disk,
    PVOID               Srb,
    USHORT              Opcode,
    USHORT              ReqFlags,
    UINT64              ByteOffset,
    ULONG               ByteLen,
    PVOID               PayloadIn,
    ULONG               ArenaBytesNeeded)
{
    KIRQL               irql;
    USHORT              pagesNeeded = (USHORT)((ArenaBytesNeeded + LHSTOR_ARENA_PAGE_BYTES - 1U) / LHSTOR_ARENA_PAGE_BYTES);
    USHORT              firstPage = 0;
    ULONG               slotIdx = 0xFFFFFFFFU;
    ULONG               i;
    LhStorSharedRegion* shared = Disk->Shared;
    UINT32              sqTail, sqHead;

    if (shared == NULL) {
        return SRB_STATUS_NO_DEVICE;
    }

    KeAcquireSpinLock(&Disk->RingLock, &irql);
    if (Disk->Stopping || shared->stopping) {
        KeReleaseSpinLock(&Disk->RingLock, irql);
        return SRB_STATUS_NO_DEVICE;
    }

    sqTail = shared->sq_tail;
    sqHead = shared->sq_head;
    if ((sqTail - sqHead) >= LHSTOR_RING_CAPACITY) {
        KeReleaseSpinLock(&Disk->RingLock, irql);
        return SRB_STATUS_BUSY;
    }

    for (i = 0; i < LHSTOR_RING_CAPACITY; i++) {
        if (!Disk->Pending[i].Active) {
            slotIdx = i;
            break;
        }
    }
    if (slotIdx == 0xFFFFFFFFU) {
        KeReleaseSpinLock(&Disk->RingLock, irql);
        return SRB_STATUS_BUSY;
    }

    if (!LhStorAllocArenaPages(Disk, pagesNeeded, &firstPage)) {
        KeReleaseSpinLock(&Disk->RingLock, irql);
        return SRB_STATUS_BUSY;
    }

    ULONG arenaOffset = (ULONG)firstPage * LHSTOR_ARENA_PAGE_BYTES;
    if (Opcode == LHSTOR_REQ_WRITE && PayloadIn != NULL && ByteLen > 0) {
        RtlCopyMemory(&shared->arena[arenaOffset], PayloadIn, ByteLen);
    } else if (Opcode == LHSTOR_REQ_UNMAP && PayloadIn != NULL && ArenaBytesNeeded > 0) {
        RtlCopyMemory(&shared->arena[arenaOffset], PayloadIn, ArenaBytesNeeded);
    }

    Disk->Generation++;
    UINT64 reqId = ((UINT64)Disk->Generation << 16) | (UINT64)slotIdx;
    Disk->Pending[slotIdx].Active         = TRUE;
    Disk->Pending[slotIdx].RequestId      = reqId;
    Disk->Pending[slotIdx].Srb            = Srb;
    Disk->Pending[slotIdx].SysVa          = PayloadIn;
    Disk->Pending[slotIdx].ByteLen        = ByteLen;
    Disk->Pending[slotIdx].Opcode         = Opcode;
    Disk->Pending[slotIdx].FirstArenaPage = firstPage;
    Disk->Pending[slotIdx].ArenaPageCount = pagesNeeded;

    LhStorSqEntry* sqe = &shared->sq[sqTail & LHSTOR_RING_MASK];
    sqe->request_id   = reqId;
    sqe->byte_offset  = ByteOffset;
    sqe->byte_length  = (Opcode == LHSTOR_REQ_UNMAP) ? ArenaBytesNeeded : ByteLen;
    sqe->arena_offset = arenaOffset;
    sqe->opcode       = Opcode;
    sqe->flags        = ReqFlags;
    sqe->reserved     = 0;

    MemoryBarrier();
    shared->sq_tail = sqTail + 1U;
    InterlockedIncrement64(&shared->ring_requests);

    KeSetEvent(&Disk->SqEvent, IO_NO_INCREMENT, FALSE);
    KeReleaseSpinLock(&Disk->RingLock, irql);
    UNREFERENCED_PARAMETER(Ext);
    return SRB_STATUS_PENDING;
}

static VOID LhStorDrainPendingRingSrbs(PLHSTOR_ADAPTER_EXT Ext, PLHSTOR_DISK Disk, UCHAR SrbStatus) {
    KIRQL irql;
    ULONG i;
    PVOID toComplete[LHSTOR_RING_CAPACITY];
    ULONG count = 0;

    KeAcquireSpinLock(&Disk->RingLock, &irql);
    for (i = 0; i < LHSTOR_RING_CAPACITY; i++) {
        if (Disk->Pending[i].Active) {
            toComplete[count++] = Disk->Pending[i].Srb;
            LhStorFreeArenaPages(Disk, Disk->Pending[i].FirstArenaPage, Disk->Pending[i].ArenaPageCount);
            Disk->Pending[i].Active = FALSE;
            Disk->Pending[i].Srb    = NULL;
        }
    }
    Disk->Generation += 257;
    KeReleaseSpinLock(&Disk->RingLock, irql);

    for (i = 0; i < count; i++) {
        SrbSetDataTransferLength(toComplete[i], 0);
        SrbSetSrbStatus(toComplete[i], SrbStatus);
        StorPortNotification(RequestComplete, Ext, toComplete[i]);
        ExReleaseRundownProtection(&Disk->DiskRundown);
    }
}

static VOID LhStorDrainBusRingSrbs(PLHSTOR_ADAPTER_EXT Ext, UCHAR PathId, UCHAR SrbStatus) {
    ULONG i;
    for (i = 0; i < LHSTOR_MAX_DISKS; i++) {
        PLHSTOR_DISK disk = &Ext->Disks[i];
        if (InterlockedCompareExchange(&disk->InUse, 0, 0) != 0 && disk->PathId == PathId) {
            LhStorDrainPendingRingSrbs(Ext, disk, SrbStatus);
        }
    }
}

static ULONG LhStorCompleteReadyCq(PLHSTOR_ADAPTER_EXT Ext, PLHSTOR_DISK Disk) {
    KIRQL               irql;
    LhStorSharedRegion* shared = Disk->Shared;
    ULONG               completed = 0;

    if (shared == NULL) {
        return 0;
    }

    for (;;) {
        PVOID         srb = NULL;
        LhStorCqEntry cqe;
        ULONG         slotIdx;

        KeAcquireSpinLock(&Disk->RingLock, &irql);
        UINT32 cqHead = shared->cq_head;
        UINT32 cqTail = shared->cq_tail;
        if (cqHead == cqTail) {
            KeReleaseSpinLock(&Disk->RingLock, irql);
            break;
        }
        MemoryBarrier();
        cqe = shared->cq[cqHead & LHSTOR_RING_MASK];
        shared->cq_head = cqHead + 1U;

        slotIdx = (ULONG)(cqe.request_id & 0xFFFFULL);
        if (slotIdx < LHSTOR_RING_CAPACITY &&
            Disk->Pending[slotIdx].Active &&
            Disk->Pending[slotIdx].RequestId == cqe.request_id) {
            LHSTOR_PENDING_SRB* pend = &Disk->Pending[slotIdx];
            srb = pend->Srb;
            if (cqe.scsi_status == 0 && pend->Opcode == LHSTOR_REQ_READ && pend->SysVa != NULL && pend->ByteLen > 0) {
                ULONG arenaOff = (ULONG)pend->FirstArenaPage * LHSTOR_ARENA_PAGE_BYTES;
                ULONG copyBytes = (cqe.bytes_transferred <= pend->ByteLen) ? cqe.bytes_transferred : pend->ByteLen;
                RtlCopyMemory(pend->SysVa, &shared->arena[arenaOff], copyBytes);
            }
            LhStorFreeArenaPages(Disk, pend->FirstArenaPage, pend->ArenaPageCount);
            pend->Active = FALSE;
            pend->Srb    = NULL;
        }
        KeReleaseSpinLock(&Disk->RingLock, irql);

        if (srb != NULL) {
            if (cqe.scsi_status == 0) {
                SrbSetDataTransferLength(srb, cqe.bytes_transferred);
                SrbSetScsiStatus(srb, SCSISTAT_GOOD);
                SrbSetSrbStatus(srb, SRB_STATUS_SUCCESS);
            } else {
                SrbSetDataTransferLength(srb, 0);
                LhStorSetSense(srb, cqe.sense_key ? cqe.sense_key : SCSI_SENSE_MEDIUM_ERROR,
                               cqe.asc, cqe.ascq);
            }
            StorPortNotification(RequestComplete, Ext, srb);
            ExReleaseRundownProtection(&Disk->DiskRundown);
            completed++;
        }
    }
    return completed;
}

static BOOLEAN LhStorHwStartIo(PVOID DeviceExtension, PSCSI_REQUEST_BLOCK LegacySrb) {
    PLHSTOR_ADAPTER_EXT Ext = (PLHSTOR_ADAPTER_EXT)DeviceExtension;
    PVOID               Srb = (PVOID)LegacySrb;
    ULONG               fn = SrbGetSrbFunction(Srb);
    UCHAR               pathId = SrbGetPathId(Srb);
    UCHAR               targetId = SrbGetTargetId(Srb);
    UCHAR               lunId = SrbGetLun(Srb);
    PLHSTOR_DISK        disk;

    switch (fn) {
    case SRB_FUNCTION_EXECUTE_SCSI: {
        PCDB  cdb = SrbGetCdb(Srb);
        UCHAR op;
        UCHAR st;

        if (cdb == NULL) {
            SrbSetSrbStatus(Srb, SRB_STATUS_INVALID_REQUEST);
            StorPortNotification(RequestComplete, Ext, Srb);
            return TRUE;
        }
        if (cdb->AsByte[0] == SCSIOP_REPORT_LUNS && pathId == 0 && targetId < LHSTOR_MAX_TARGETS) {
            PVOID  buf = LhStorGetSrbBuffer(Ext, Srb);
            ULONG  bufLen = SrbGetDataTransferLength(Srb);
            ULONG  lunIdx;
            ULONG  lunCount = 0;
            PUCHAR p = (PUCHAR)buf;
            for (lunIdx = 0; lunIdx < LHSTOR_MAX_LUNS_PER_TARGET; lunIdx++) {
                if (LhStorFindDiskByAddr(Ext, 0, targetId, (UCHAR)lunIdx) != NULL) {
                    lunCount++;
                }
            }
            if (lunCount == 0) {
                SrbSetSrbStatus(Srb, SRB_STATUS_NO_DEVICE);
                StorPortNotification(RequestComplete, Ext, Srb);
                return TRUE;
            }
            if (buf == NULL || bufLen < 8) {
                SrbSetSrbStatus(Srb, SRB_STATUS_INVALID_REQUEST);
                StorPortNotification(RequestComplete, Ext, Srb);
                return TRUE;
            }
            RtlZeroMemory(buf, bufLen);
            lunCount = 0;
            for (lunIdx = 0; lunIdx < LHSTOR_MAX_LUNS_PER_TARGET; lunIdx++) {
                if (LhStorFindDiskByAddr(Ext, 0, targetId, (UCHAR)lunIdx) != NULL) {
                    if (8U + (lunCount + 1U) * 8U <= bufLen) {
                        p[8U + lunCount * 8U + 1U] = (UCHAR)lunIdx;
                    }
                    lunCount++;
                }
            }
            *(PUINT32)&p[0] = LhBswap32(lunCount * 8U);
            SrbSetDataTransferLength(Srb, (8U + lunCount * 8U <= bufLen) ? (8U + lunCount * 8U) : bufLen);
            SrbSetScsiStatus(Srb, SCSISTAT_GOOD);
            SrbSetSrbStatus(Srb, SRB_STATUS_SUCCESS);
            StorPortNotification(RequestComplete, Ext, Srb);
            return TRUE;
        }
        disk = LhStorFindDiskByAddr(Ext, pathId, targetId, lunId);
        if (disk == NULL || !ExAcquireRundownProtection(&disk->DiskRundown)) {
            SrbSetSrbStatus(Srb, SRB_STATUS_NO_DEVICE);
            StorPortNotification(RequestComplete, Ext, Srb);
            return TRUE;
        }
        if (InterlockedCompareExchange(&disk->Stopping, 0, 0) != 0 ||
            InterlockedCompareExchange(&disk->InUse, 0, 0) == 0) {
            ExReleaseRundownProtection(&disk->DiskRundown);
            SrbSetSrbStatus(Srb, SRB_STATUS_NO_DEVICE);
            StorPortNotification(RequestComplete, Ext, Srb);
            return TRUE;
        }

        op = cdb->AsByte[0];
        switch (op) {
        case SCSIOP_TEST_UNIT_READY:
        case SCSIOP_VERIFY:
        case SCSIOP_VERIFY12:
        case SCSIOP_VERIFY16:
        case SCSIOP_START_STOP_UNIT:
            SrbSetScsiStatus(Srb, SCSISTAT_GOOD);
            SrbSetSrbStatus(Srb, SRB_STATUS_SUCCESS);
            ExReleaseRundownProtection(&disk->DiskRundown);
            StorPortNotification(RequestComplete, Ext, Srb);
            return TRUE;

        case SCSIOP_INQUIRY:
            st = LhStorHandleInquiry(Ext, disk, Srb, cdb);
            if (st == SRB_STATUS_SUCCESS) {
                SrbSetScsiStatus(Srb, SCSISTAT_GOOD);
            }
            SrbSetSrbStatus(Srb, st);
            ExReleaseRundownProtection(&disk->DiskRundown);
            StorPortNotification(RequestComplete, Ext, Srb);
            return TRUE;

        case SCSIOP_READ_CAPACITY:
        case SCSIOP_READ_CAPACITY16:
            st = LhStorHandleReadCapacity(Ext, disk, Srb, cdb);
            if (st == SRB_STATUS_SUCCESS) {
                SrbSetScsiStatus(Srb, SCSISTAT_GOOD);
            }
            SrbSetSrbStatus(Srb, st);
            ExReleaseRundownProtection(&disk->DiskRundown);
            StorPortNotification(RequestComplete, Ext, Srb);
            return TRUE;

        case SCSIOP_MODE_SENSE:
        case SCSIOP_MODE_SENSE10:
            st = LhStorHandleModeSense(Ext, disk, Srb, cdb);
            if (st == SRB_STATUS_SUCCESS) {
                SrbSetScsiStatus(Srb, SCSISTAT_GOOD);
            }
            SrbSetSrbStatus(Srb, st);
            ExReleaseRundownProtection(&disk->DiskRundown);
            StorPortNotification(RequestComplete, Ext, Srb);
            return TRUE;

        case SCSIOP_SYNCHRONIZE_CACHE:
        case SCSIOP_SYNCHRONIZE_CACHE16:
            if (disk->Flags & LHSTOR_DISK_FLAG_READONLY) {
                SrbSetScsiStatus(Srb, SCSISTAT_GOOD);
                SrbSetSrbStatus(Srb, SRB_STATUS_SUCCESS);
                ExReleaseRundownProtection(&disk->DiskRundown);
                StorPortNotification(RequestComplete, Ext, Srb);
                return TRUE;
            }
            if (InterlockedCompareExchange(&disk->DirectWriteEnabled, 0, 0) != 0 &&
                ExAcquireRundownProtection(&disk->DirectRundown)) {
                BOOLEAN canDirectFlush = FALSE;
                KIRQL   irql;
                KeAcquireSpinLock(&disk->RingLock, &irql);
                if (disk->DirectFileHandle != NULL && disk->DirectWriteEnabled) {
                    canDirectFlush = TRUE;
                }
                KeReleaseSpinLock(&disk->RingLock, irql);
                if (canDirectFlush) {
                    PLHSTOR_DIRECT_ITEM item = (PLHSTOR_DIRECT_ITEM)ExAllocatePool2(
                        POOL_FLAG_NON_PAGED, sizeof(LHSTOR_DIRECT_ITEM), LHSTOR_POOL_TAG);
                    if (item != NULL) {
                        RtlZeroMemory(item, sizeof(*item));
                        item->Disk    = disk;
                        item->Srb     = Srb;
                        item->IsFlush = TRUE;
                        KeAcquireSpinLock(&Ext->DirectQueueLock, &irql);
                        InsertTailList(&Ext->DirectQueueHead, &item->Link);
                        KeReleaseSpinLock(&Ext->DirectQueueLock, irql);
                        KeReleaseSemaphore(&Ext->DirectQueueSem, IO_DISK_INCREMENT, 1, FALSE);
                        return TRUE;
                    }
                }
                ExReleaseRundownProtection(&disk->DirectRundown);
            }
            st = LhStorEnqueueRingRequest(Ext, disk, Srb, LHSTOR_REQ_FLUSH, 0, 0, 0, NULL, 0);
            if (st != SRB_STATUS_PENDING) {
                SrbSetSrbStatus(Srb, st);
                ExReleaseRundownProtection(&disk->DiskRundown);
                StorPortNotification(RequestComplete, Ext, Srb);
            }
            return TRUE;

        case SCSIOP_UNMAP: {
            PVOID  buf = LhStorGetSrbBuffer(Ext, Srb);
            ULONG  bufLen = SrbGetDataTransferLength(Srb);
            PUCHAR p = (PUCHAR)buf;
            ULONG  bdBytes, count, i;
            LhStorUnmapRange ranges[64];

            if (disk->Flags & LHSTOR_DISK_FLAG_READONLY) {
                LhStorSetSense(Srb, SCSI_SENSE_DATA_PROTECT, SCSI_ADSENSE_WRITE_PROTECT, 0);
                ExReleaseRundownProtection(&disk->DiskRundown);
                StorPortNotification(RequestComplete, Ext, Srb);
                return TRUE;
            }
            if (!(disk->Flags & LHSTOR_DISK_FLAG_UNMAP)) {
                LhStorSetSense(Srb, SCSI_SENSE_ILLEGAL_REQUEST, SCSI_ADSENSE_ILLEGAL_COMMAND, 0);
                ExReleaseRundownProtection(&disk->DiskRundown);
                StorPortNotification(RequestComplete, Ext, Srb);
                return TRUE;
            }
            if (buf == NULL || bufLen < 8) {
                SrbSetScsiStatus(Srb, SCSISTAT_GOOD);
                SrbSetSrbStatus(Srb, SRB_STATUS_SUCCESS);
                ExReleaseRundownProtection(&disk->DiskRundown);
                StorPortNotification(RequestComplete, Ext, Srb);
                return TRUE;
            }
            bdBytes = (ULONG)LhBswap16(*(PUINT16)&p[2]);
            if (8U + bdBytes > bufLen) {
                bdBytes = bufLen - 8U;
            }
            count = bdBytes / 16U;
            if (count == 0) {
                SrbSetScsiStatus(Srb, SCSISTAT_GOOD);
                SrbSetSrbStatus(Srb, SRB_STATUS_SUCCESS);
                ExReleaseRundownProtection(&disk->DiskRundown);
                StorPortNotification(RequestComplete, Ext, Srb);
                return TRUE;
            }
            if (count > 64U) {
                LhStorSetSense(Srb, SCSI_SENSE_ILLEGAL_REQUEST, SCSI_ADSENSE_INVALID_FIELD_PARAMETER_LIST, 0);
                ExReleaseRundownProtection(&disk->DiskRundown);
                StorPortNotification(RequestComplete, Ext, Srb);
                return TRUE;
            }
            {
                KIRQL irql;
                KeAcquireSpinLock(&disk->RingLock, &irql);
                for (i = 0; i < count; i++) {
                    PUCHAR d = &p[8U + i * 16U];
                    UINT64 lba = LhBswap64(*(PUINT64)&d[0]);
                    UINT32 blks = LhBswap32(*(PUINT32)&d[8]);
                    ranges[i].byte_offset = lba * disk->LogicalBlockSize;
                    ranges[i].byte_length = (UINT64)blks * disk->LogicalBlockSize;
                    if (disk->Shared != NULL) {
                        LhStorBitmapClearRange(disk->Shared, ranges[i].byte_offset, ranges[i].byte_length);
                    }
                }
                KeReleaseSpinLock(&disk->RingLock, irql);
            }
            st = LhStorEnqueueRingRequest(Ext, disk, Srb, LHSTOR_REQ_UNMAP, 0, 0,
                                          count * sizeof(LhStorUnmapRange), ranges,
                                          count * sizeof(LhStorUnmapRange));
            if (st != SRB_STATUS_PENDING) {
                SrbSetSrbStatus(Srb, st);
                ExReleaseRundownProtection(&disk->DiskRundown);
                StorPortNotification(RequestComplete, Ext, Srb);
            }
            return TRUE;
        }

        default: {
            BOOLEAN isWrite = FALSE, fua = FALSE;
            UINT64  lba = 0;
            ULONG   blocks = 0;
            UINT64  byteOffset, byteEnd, diskBytes;
            ULONG   byteLen;
            PVOID   sysVa;

            if (!LhStorParseReadWriteCdb(cdb, &isWrite, &lba, &blocks, &fua)) {
                LhStorSetSense(Srb, SCSI_SENSE_ILLEGAL_REQUEST, SCSI_ADSENSE_ILLEGAL_COMMAND, 0);
                ExReleaseRundownProtection(&disk->DiskRundown);
                StorPortNotification(RequestComplete, Ext, Srb);
                return TRUE;
            }
            if (isWrite && (disk->Flags & LHSTOR_DISK_FLAG_READONLY)) {
                LhStorSetSense(Srb, SCSI_SENSE_DATA_PROTECT, SCSI_ADSENSE_WRITE_PROTECT, 0);
                ExReleaseRundownProtection(&disk->DiskRundown);
                StorPortNotification(RequestComplete, Ext, Srb);
                return TRUE;
            }

            diskBytes  = (UINT64)InterlockedCompareExchange64(&disk->DiskSizeBytes, 0, 0);
            byteOffset = lba * (UINT64)disk->LogicalBlockSize;
            byteLen    = blocks * disk->LogicalBlockSize;
            byteEnd    = byteOffset + (UINT64)byteLen;

            if (byteEnd < byteOffset || byteEnd > diskBytes) {
                LhStorSetSense(Srb, SCSI_SENSE_ILLEGAL_REQUEST, SCSI_ADSENSE_ILLEGAL_BLOCK, 0);
                ExReleaseRundownProtection(&disk->DiskRundown);
                StorPortNotification(RequestComplete, Ext, Srb);
                return TRUE;
            }
            if (blocks == 0) {
                SrbSetDataTransferLength(Srb, 0);
                SrbSetScsiStatus(Srb, SCSISTAT_GOOD);
                SrbSetSrbStatus(Srb, SRB_STATUS_SUCCESS);
                ExReleaseRundownProtection(&disk->DiskRundown);
                StorPortNotification(RequestComplete, Ext, Srb);
                return TRUE;
            }
            if (byteLen > LHSTOR_MAX_TRANSFER_BYTES || byteLen > SrbGetDataTransferLength(Srb)) {
                SrbSetSrbStatus(Srb, SRB_STATUS_INVALID_REQUEST);
                ExReleaseRundownProtection(&disk->DiskRundown);
                StorPortNotification(RequestComplete, Ext, Srb);
                return TRUE;
            }
            sysVa = LhStorGetSrbBuffer(Ext, Srb);
            if (sysVa == NULL) {
                SrbSetSrbStatus(Srb, SRB_STATUS_INTERNAL_ERROR);
                ExReleaseRundownProtection(&disk->DiskRundown);
                StorPortNotification(RequestComplete, Ext, Srb);
                return TRUE;
            }

            /*
             * Ring-0 Direct NVMe Fast-Path:
             * Eligible when 4 KiB block-aligned (including FUA=1 writes via Ring-0
             * ZwFlushBuffersFile!), DirectRundown is active, DirectFileHandle is open,
             * and every 4 KiB block in [byteOffset, byteEnd) is marked set in the
             * pinned LHAM bitmap.
             */
            if (((byteOffset & 0xFFFULL) == 0) && ((byteLen & 0xFFFU) == 0)) {
                LONG enabled = isWrite
                    ? InterlockedCompareExchange(&disk->DirectWriteEnabled, 0, 0)
                    : InterlockedCompareExchange(&disk->DirectReadEnabled, 0, 0);
                if (enabled != 0 && ExAcquireRundownProtection(&disk->DirectRundown)) {
                    BOOLEAN canDirect = FALSE;
                    KIRQL   irql;
                    KeAcquireSpinLock(&disk->RingLock, &irql);
                    if (disk->DirectFileHandle != NULL &&
                        disk->Shared != NULL &&
                        ((isWrite && disk->DirectWriteEnabled) || (!isWrite && disk->DirectReadEnabled)) &&
                        LhStorBitmapAllSet(disk->Shared, byteOffset, byteLen)) {
                        canDirect = TRUE;
                    }
                    KeReleaseSpinLock(&disk->RingLock, irql);

                    if (canDirect) {
                        PLHSTOR_DIRECT_ITEM item = (PLHSTOR_DIRECT_ITEM)ExAllocatePool2(
                            POOL_FLAG_NON_PAGED, sizeof(LHSTOR_DIRECT_ITEM), LHSTOR_POOL_TAG);
                        if (item != NULL) {
                            RtlZeroMemory(item, sizeof(*item));
                            item->Disk       = disk;
                            item->Srb        = Srb;
                            item->SysVa      = sysVa;
                            item->ByteOffset = byteOffset;
                            item->ByteLen    = byteLen;
                            item->IsWrite    = isWrite;
                            item->Fua        = fua;
                            if (isWrite) {
                                InterlockedIncrement64(&disk->Shared->kernel_revision_delta);
                            }
                            KeAcquireSpinLock(&Ext->DirectQueueLock, &irql);
                            InsertTailList(&Ext->DirectQueueHead, &item->Link);
                            KeReleaseSpinLock(&Ext->DirectQueueLock, irql);
                            KeReleaseSemaphore(&Ext->DirectQueueSem, IO_DISK_INCREMENT, 1, FALSE);
                            return TRUE;
                        }
                    }
                    ExReleaseRundownProtection(&disk->DirectRundown);
                }
            }

            st = LhStorEnqueueRingRequest(
                Ext,
                disk,
                Srb,
                isWrite ? LHSTOR_REQ_WRITE : LHSTOR_REQ_READ,
                fua ? LHSTOR_REQ_FLAG_FUA : 0,
                byteOffset,
                byteLen,
                sysVa,
                byteLen);
            if (st != SRB_STATUS_PENDING) {
                SrbSetSrbStatus(Srb, st);
                ExReleaseRundownProtection(&disk->DiskRundown);
                StorPortNotification(RequestComplete, Ext, Srb);
            }
            return TRUE;
        }
        }
    }

    case SRB_FUNCTION_FLUSH:
    case SRB_FUNCTION_SHUTDOWN:
        SrbSetSrbStatus(Srb, SRB_STATUS_SUCCESS);
        StorPortNotification(RequestComplete, Ext, Srb);
        return TRUE;

    case SRB_FUNCTION_RESET_LOGICAL_UNIT:
    case SRB_FUNCTION_RESET_DEVICE:
        disk = LhStorFindDiskByAddr(Ext, pathId, targetId, lunId);
        if (disk != NULL) {
            LhStorDrainPendingRingSrbs(Ext, disk, SRB_STATUS_BUS_RESET);
        }
        SrbSetSrbStatus(Srb, SRB_STATUS_SUCCESS);
        StorPortNotification(RequestComplete, Ext, Srb);
        return TRUE;

    case SRB_FUNCTION_RESET_BUS:
        LhStorDrainBusRingSrbs(Ext, pathId, SRB_STATUS_BUS_RESET);
        StorPortCompleteRequest(Ext, pathId, SP_UNTAGGED, SP_UNTAGGED, SRB_STATUS_BUS_RESET);
        SrbSetSrbStatus(Srb, SRB_STATUS_SUCCESS);
        StorPortNotification(RequestComplete, Ext, Srb);
        return TRUE;

    case SRB_FUNCTION_PNP:
    case SRB_FUNCTION_POWER:
        SrbSetSrbStatus(Srb, SRB_STATUS_SUCCESS);
        StorPortNotification(RequestComplete, Ext, Srb);
        return TRUE;

    default:
        SrbSetSrbStatus(Srb, SRB_STATUS_INVALID_REQUEST);
        StorPortNotification(RequestComplete, Ext, Srb);
        return TRUE;
    }
}

static INT64 LhStorUnbindDirectInternal(PLHSTOR_DISK Disk) {
    KIRQL  irql;
    HANDLE oldHandle = NULL;
    INT64  flushedRev = 0;

    InterlockedExchange(&Disk->DirectReadEnabled, 0);
    InterlockedExchange(&Disk->DirectWriteEnabled, 0);

    ExWaitForRundownProtectionRelease(&Disk->DirectRundown);

    KeAcquireSpinLock(&Disk->RingLock, &irql);
    oldHandle = Disk->DirectFileHandle;
    Disk->DirectFileHandle = NULL;
    if (Disk->Shared != NULL) {
        Disk->Shared->bitmap_valid_blocks = 0;
        flushedRev = InterlockedExchange64(&Disk->Shared->kernel_revision_delta, 0);
    }
    KeReleaseSpinLock(&Disk->RingLock, irql);

    if (oldHandle != NULL) {
        ZwClose(oldHandle);
    }
    ExReInitializeRundownProtection(&Disk->DirectRundown);
    return flushedRev;
}

static VOID LhStorCleanupDisk(
    PLHSTOR_ADAPTER_EXT Ext,
    PLHSTOR_DISK        Disk,
    PINT64              OutRevDelta,
    BOOLEAN             NotifyBusChange)
{
    KIRQL irql;
    INT64 rev;

    InterlockedExchange(&Disk->Stopping, 1);
    if (Disk->Shared != NULL) {
        Disk->Shared->stopping = 1;
    }
    KeSetEvent(&Disk->StopEvent, IO_NO_INCREMENT, FALSE);
    KeSetEvent(&Disk->SqEvent, IO_NO_INCREMENT, FALSE);

    rev = LhStorUnbindDirectInternal(Disk);
    if (OutRevDelta != NULL) {
        *OutRevDelta = rev;
    }

    LhStorDrainPendingRingSrbs(Ext, Disk, SRB_STATUS_NO_DEVICE);
    ExWaitForRundownProtectionRelease(&Disk->DiskRundown);

    if (Disk->LockedMdl != NULL) {
        MmUnlockPages(Disk->LockedMdl);
        IoFreeMdl(Disk->LockedMdl);
        Disk->LockedMdl = NULL;
    }
    Disk->Shared = NULL;
    if (Disk->SystemViewBase != NULL) {
        MmUnmapViewInSystemSpace(Disk->SystemViewBase);
        Disk->SystemViewBase = NULL;
    }
    if (Disk->SectionObject != NULL) {
        ObDereferenceObject(Disk->SectionObject);
        Disk->SectionObject = NULL;
    }

    KeAcquireSpinLock(&Ext->AdapterLock, &irql);
    Disk->DiskId = 0;
    InterlockedExchange(&Disk->InUse, 0);
    KeReleaseSpinLock(&Ext->AdapterLock, irql);

    if (NotifyBusChange) {
        StorPortNotification(BusChangeDetected, Ext, 0);
    }
}

static VOID LhStorReleaseFailedSlot(PLHSTOR_ADAPTER_EXT Ext, PLHSTOR_DISK Disk) {
    KIRQL irql;
    KeAcquireSpinLock(&Ext->AdapterLock, &irql);
    Disk->DiskId   = 0;
    Disk->Stopping = 1;
    InterlockedExchange(&Disk->InUse, 0);
    KeReleaseSpinLock(&Ext->AdapterLock, irql);
}

static NTSTATUS LhStorHandleIoctl(
    PLHSTOR_ADAPTER_EXT Ext,
    PVOID               Buf,
    ULONG               InLen,
    ULONG               OutLen,
    PULONG_PTR          OutBytes)
{
    LhStorIoctlHeader* hdr;
    *OutBytes = 0;
    if (Buf == NULL || InLen < sizeof(LhStorIoctlHeader)) {
        return STATUS_BUFFER_TOO_SMALL;
    }
    hdr = (LhStorIoctlHeader*)Buf;
    if (hdr->magic != LHSTOR_MAGIC) {
        return STATUS_INVALID_PARAMETER;
    }

    switch (hdr->opcode) {
    case LHSTOR_OP_PING: {
        LhStorPingResp* resp = (LhStorPingResp*)Buf;
        ULONG active = 0, i;
        if (OutLen < sizeof(LhStorPingResp)) {
            return STATUS_BUFFER_TOO_SMALL;
        }
        for (i = 0; i < LHSTOR_MAX_DISKS; i++) {
            if (InterlockedCompareExchange(&Ext->Disks[i].InUse, 0, 0) != 0) {
                active++;
            }
        }
        RtlZeroMemory(resp, sizeof(*resp));
        resp->magic              = LHSTOR_MAGIC;
        resp->abi_version        = LHSTOR_ABI_VERSION;
        resp->max_disks          = LHSTOR_MAX_DISKS;
        resp->max_transfer_bytes = LHSTOR_MAX_TRANSFER_BYTES;
        resp->active_disks       = active;
        resp->driver_revision    = LHSTOR_DRIVER_REVISION;
        *OutBytes = sizeof(*resp);
        return STATUS_SUCCESS;
    }

    case LHSTOR_OP_CREATE_DISK: {
        LhStorCreateDiskReq  req;
        LhStorCreateDiskResp* resp = (LhStorCreateDiskResp*)Buf;
        KIRQL                irql;
        ULONG                slot = 0xFFFFFFFFU, i;
        PLHSTOR_DISK         disk;
        HANDLE               secHandle = NULL;
        OBJECT_ATTRIBUTES    oa;
        LARGE_INTEGER        secSize;
        NTSTATUS             status;
        PVOID                secObj = NULL;
        PVOID                sysView = NULL;
        SIZE_T               sysViewSize = 0;
        PMDL                 mdl = NULL;
        BOOLEAN              mdlLocked = FALSE;
        PVOID                lockedVa = NULL;
        PVOID                userVa = NULL;
        SIZE_T               userViewSize = 0;

        if (InLen < sizeof(LhStorCreateDiskReq) || OutLen < sizeof(LhStorCreateDiskResp)) {
            return STATUS_BUFFER_TOO_SMALL;
        }
        req = *(LhStorCreateDiskReq*)Buf;
        if (req.disk_size_bytes == 0 || req.logical_block_size == 0 ||
            (req.disk_size_bytes % req.logical_block_size) != 0) {
            return STATUS_INVALID_PARAMETER;
        }

        /* Reattach seamlessly if volume_name already exists (daemon restart recovery) */
        req.volume_name[127]  = '\0';
        req.serial_number[63] = '\0';

        KeWaitForSingleObject(&Ext->ControlMutex, Executive, KernelMode, FALSE, NULL);

        KeAcquireSpinLock(&Ext->AdapterLock, &irql);
        for (i = 0; i < LHSTOR_MAX_DISKS; i++) {
            if (Ext->Disks[i].InUse != 0 && !Ext->Disks[i].Stopping &&
                req.volume_name[0] != '\0' &&
                RtlCompareMemory(Ext->Disks[i].VolumeName, req.volume_name, 128) == 128) {
                disk = &Ext->Disks[i];
                if (!ExAcquireRundownProtection(&disk->DiskRundown)) {
                    KeReleaseSpinLock(&Ext->AdapterLock, irql);
                    KeReleaseMutex(&Ext->ControlMutex, FALSE);
                    return STATUS_DEVICE_NOT_READY;
                }
                KeReleaseSpinLock(&Ext->AdapterLock, irql);

                /*
                 * Daemon restart reattach: complete any orphaned ring SRBs from
                 * the previous daemon with SRB_STATUS_BUS_RESET (retried
                 * transparently by disk.sys) and reset ring/arena indices cleanly.
                 */
                LhStorDrainPendingRingSrbs(Ext, disk, SRB_STATUS_BUS_RESET);
                KeAcquireSpinLock(&disk->RingLock, &irql);
                if (disk->Shared != NULL) {
                    disk->Shared->sq_head  = 0;
                    disk->Shared->sq_tail  = 0;
                    disk->Shared->cq_head  = 0;
                    disk->Shared->cq_tail  = 0;
                    disk->Shared->stopping = 0;
                }
                RtlZeroMemory(disk->ArenaBitmap, sizeof(disk->ArenaBitmap));
                KeClearEvent(&disk->StopEvent);
                KeReleaseSpinLock(&disk->RingLock, irql);

                status = ObOpenObjectByPointer(
                    disk->SectionObject,
                    OBJ_KERNEL_HANDLE,
                    NULL,
                    SECTION_ALL_ACCESS,
                    NULL,
                    KernelMode,
                    &secHandle);
                if (!NT_SUCCESS(status)) {
                    ExReleaseRundownProtection(&disk->DiskRundown);
                    KeReleaseMutex(&Ext->ControlMutex, FALSE);
                    return status;
                }
                userViewSize = sizeof(LhStorSharedRegion);
                status = ZwMapViewOfSection(
                    secHandle,
                    ZwCurrentProcess(),
                    &userVa,
                    0,
                    0,
                    NULL,
                    &userViewSize,
                    ViewUnmap,
                    0,
                    PAGE_READWRITE);
                ZwClose(secHandle);
                if (!NT_SUCCESS(status)) {
                    ExReleaseRundownProtection(&disk->DiskRundown);
                    KeReleaseMutex(&Ext->ControlMutex, FALSE);
                    return status;
                }
                disk->OwnerPid = req.owner_pid;
                if (!(req.flags & LHSTOR_DISK_FLAG_REATTACH_ONLY)) {
                    disk->Flags = req.flags;
                }
                RtlZeroMemory(resp, sizeof(*resp));
                resp->disk_id         = disk->DiskId;
                resp->shared_user_va  = (UINT64)(ULONG_PTR)userVa;
                resp->shared_byte_len = sizeof(LhStorSharedRegion);
                resp->path_id         = disk->PathId;
                resp->target_id       = disk->TargetId;
                resp->lun_id          = disk->LunId;
                *OutBytes = sizeof(*resp);
                ExReleaseRundownProtection(&disk->DiskRundown);
                KeReleaseMutex(&Ext->ControlMutex, FALSE);
                return STATUS_SUCCESS;
            }
        }
        if (req.flags & LHSTOR_DISK_FLAG_REATTACH_ONLY) {
            KeReleaseSpinLock(&Ext->AdapterLock, irql);
            KeReleaseMutex(&Ext->ControlMutex, FALSE);
            return STATUS_NOT_FOUND;
        }
        for (i = 0; i < LHSTOR_MAX_DISKS; i++) {
            if (Ext->Disks[i].InUse == 0) {
                Ext->Disks[i].InUse    = 1;
                Ext->Disks[i].Stopping = 1; /* hold hidden from HwStartIo & IOCTLs until initialized */
                Ext->NextDiskSeq++;
                Ext->Disks[i].DiskId   = (Ext->NextDiskSeq << 8) | (UINT64)i;
                slot = i;
                break;
            }
        }
        KeReleaseSpinLock(&Ext->AdapterLock, irql);

        if (slot == 0xFFFFFFFFU) {
            KeReleaseMutex(&Ext->ControlMutex, FALSE);
            return STATUS_INSUFFICIENT_RESOURCES;
        }
        disk = &Ext->Disks[slot];

        InitializeObjectAttributes(&oa, NULL, OBJ_KERNEL_HANDLE, NULL, NULL);
        secSize.QuadPart = (LONGLONG)sizeof(LhStorSharedRegion);
        status = ZwCreateSection(&secHandle, SECTION_ALL_ACCESS, &oa, &secSize, PAGE_READWRITE, SEC_COMMIT, NULL);
        if (!NT_SUCCESS(status)) {
            LhStorReleaseFailedSlot(Ext, disk);
            KeReleaseMutex(&Ext->ControlMutex, FALSE);
            return status;
        }

        status = ObReferenceObjectByHandle(secHandle, SECTION_ALL_ACCESS, NULL, KernelMode, &secObj, NULL);
        if (!NT_SUCCESS(status)) {
            ZwClose(secHandle);
            LhStorReleaseFailedSlot(Ext, disk);
            KeReleaseMutex(&Ext->ControlMutex, FALSE);
            return status;
        }

        sysViewSize = sizeof(LhStorSharedRegion);
        status = MmMapViewInSystemSpace(secObj, &sysView, &sysViewSize);
        if (!NT_SUCCESS(status)) {
            ObDereferenceObject(secObj);
            ZwClose(secHandle);
            LhStorReleaseFailedSlot(Ext, disk);
            KeReleaseMutex(&Ext->ControlMutex, FALSE);
            return status;
        }

        mdl = IoAllocateMdl(sysView, (ULONG)sizeof(LhStorSharedRegion), FALSE, FALSE, NULL);
        if (mdl == NULL) {
            MmUnmapViewInSystemSpace(sysView);
            ObDereferenceObject(secObj);
            ZwClose(secHandle);
            LhStorReleaseFailedSlot(Ext, disk);
            KeReleaseMutex(&Ext->ControlMutex, FALSE);
            return STATUS_INSUFFICIENT_RESOURCES;
        }

        __try {
            MmProbeAndLockPages(mdl, KernelMode, IoWriteAccess);
            mdlLocked = TRUE;
        } __except (EXCEPTION_EXECUTE_HANDLER) {
            status = GetExceptionCode();
        }
        if (!mdlLocked) {
            IoFreeMdl(mdl);
            MmUnmapViewInSystemSpace(sysView);
            ObDereferenceObject(secObj);
            ZwClose(secHandle);
            LhStorReleaseFailedSlot(Ext, disk);
            KeReleaseMutex(&Ext->ControlMutex, FALSE);
            return NT_SUCCESS(status) ? STATUS_INSUFFICIENT_RESOURCES : status;
        }

        lockedVa = MmGetSystemAddressForMdlSafe(mdl, NormalPagePriority | MdlMappingNoExecute);
        if (lockedVa == NULL) {
            MmUnlockPages(mdl);
            IoFreeMdl(mdl);
            MmUnmapViewInSystemSpace(sysView);
            ObDereferenceObject(secObj);
            ZwClose(secHandle);
            LhStorReleaseFailedSlot(Ext, disk);
            KeReleaseMutex(&Ext->ControlMutex, FALSE);
            return STATUS_INSUFFICIENT_RESOURCES;
        }

        userViewSize = sizeof(LhStorSharedRegion);
        status = ZwMapViewOfSection(
            secHandle,
            ZwCurrentProcess(),
            &userVa,
            0,
            0,
            NULL,
            &userViewSize,
            ViewUnmap,
            0,
            PAGE_READWRITE);
        ZwClose(secHandle);
        if (!NT_SUCCESS(status)) {
            MmUnlockPages(mdl);
            IoFreeMdl(mdl);
            MmUnmapViewInSystemSpace(sysView);
            ObDereferenceObject(secObj);
            LhStorReleaseFailedSlot(Ext, disk);
            KeReleaseMutex(&Ext->ControlMutex, FALSE);
            return status;
        }

        RtlZeroMemory(lockedVa, sizeof(LhStorSharedRegion));
        disk->PathId            = 0;
        disk->TargetId          = (UCHAR)(slot / LHSTOR_MAX_LUNS_PER_TARGET);
        disk->LunId             = (UCHAR)(slot % LHSTOR_MAX_LUNS_PER_TARGET);
        disk->Flags             = req.flags;
        disk->LogicalBlockSize  = req.logical_block_size;
        disk->PhysicalBlockSize = req.physical_block_size ? req.physical_block_size : 4096U;
        disk->DiskSizeBytes     = (LONGLONG)req.disk_size_bytes;
        disk->OwnerPid          = req.owner_pid;
        RtlCopyMemory(disk->VolumeName, req.volume_name, sizeof(disk->VolumeName));
        RtlCopyMemory(disk->SerialNumber, req.serial_number, sizeof(disk->SerialNumber));
        RtlCopyMemory(disk->NaaId, req.naa_id, sizeof(disk->NaaId));

        disk->SectionObject     = secObj;
        disk->SystemViewBase    = sysView;
        disk->SystemViewSize    = sysViewSize;
        disk->LockedMdl         = mdl;
        disk->Shared            = (LhStorSharedRegion*)lockedVa;
        disk->Shared->magic       = LHSTOR_MAGIC;
        disk->Shared->abi_version = LHSTOR_ABI_VERSION;

        KeInitializeSpinLock(&disk->RingLock);
        KeInitializeEvent(&disk->SqEvent, SynchronizationEvent, FALSE);
        KeInitializeEvent(&disk->StopEvent, NotificationEvent, FALSE);
        RtlZeroMemory(disk->ArenaBitmap, sizeof(disk->ArenaBitmap));
        RtlZeroMemory(disk->Pending, sizeof(disk->Pending));
        ExInitializeRundownProtection(&disk->DiskRundown);
        ExInitializeRundownProtection(&disk->DirectRundown);
        disk->DirectReadEnabled  = 0;
        disk->DirectWriteEnabled = 0;
        disk->DirectFileHandle   = NULL;

        MemoryBarrier();
        KeAcquireSpinLock(&Ext->AdapterLock, &irql);
        InterlockedExchange(&disk->Stopping, 0);
        KeReleaseSpinLock(&Ext->AdapterLock, irql);
        KeReleaseMutex(&Ext->ControlMutex, FALSE);

        StorPortNotification(BusChangeDetected, Ext, 0);

        RtlZeroMemory(resp, sizeof(*resp));
        resp->disk_id         = disk->DiskId;
        resp->shared_user_va  = (UINT64)(ULONG_PTR)userVa;
        resp->shared_byte_len = sizeof(LhStorSharedRegion);
        resp->path_id         = disk->PathId;
        resp->target_id       = disk->TargetId;
        resp->lun_id          = disk->LunId;
        *OutBytes = sizeof(*resp);
        return STATUS_SUCCESS;
    }

    case LHSTOR_OP_REMOVE_DISK: {
        LhStorRemoveDiskReq   req;
        LhStorRemoveDiskResp* resp = (LhStorRemoveDiskResp*)Buf;
        PLHSTOR_DISK          disk = NULL;
        KIRQL                 irql;
        ULONG                 i;
        INT64                 rev = 0;

        if (InLen < sizeof(LhStorRemoveDiskReq) || OutLen < sizeof(LhStorRemoveDiskResp)) {
            return STATUS_BUFFER_TOO_SMALL;
        }
        req = *(LhStorRemoveDiskReq*)Buf;

        KeWaitForSingleObject(&Ext->ControlMutex, Executive, KernelMode, FALSE, NULL);
        KeAcquireSpinLock(&Ext->AdapterLock, &irql);
        for (i = 0; i < LHSTOR_MAX_DISKS; i++) {
            if (Ext->Disks[i].InUse != 0 &&
                Ext->Disks[i].Stopping == 0 &&
                Ext->Disks[i].DiskId == req.disk_id) {
                InterlockedExchange(&Ext->Disks[i].Stopping, 1);
                disk = &Ext->Disks[i];
                break;
            }
        }
        KeReleaseSpinLock(&Ext->AdapterLock, irql);

        if (disk == NULL) {
            KeReleaseMutex(&Ext->ControlMutex, FALSE);
            return STATUS_NOT_FOUND;
        }
        LhStorCleanupDisk(Ext, disk, &rev, TRUE);
        KeReleaseMutex(&Ext->ControlMutex, FALSE);

        resp->flushed_revision_delta = rev;
        *OutBytes = sizeof(*resp);
        return STATUS_SUCCESS;
    }

    case LHSTOR_OP_BIND_DIRECT: {
        LhStorBindDirectReq req;
        PLHSTOR_DISK        disk;
        UNICODE_STRING      uPath;
        OBJECT_ATTRIBUTES   oa;
        IO_STATUS_BLOCK     iosb;
        HANDLE              fileHandle = NULL;
        ACCESS_MASK         desiredAccess;
        NTSTATUS            status;
        KIRQL               irql;

        if (InLen < sizeof(LhStorBindDirectReq)) {
            return STATUS_BUFFER_TOO_SMALL;
        }
        req = *(LhStorBindDirectReq*)Buf;
        if (req.nt_path_chars == 0 || req.nt_path_chars >= 260) {
            return STATUS_INVALID_PARAMETER;
        }

        KeWaitForSingleObject(&Ext->ControlMutex, Executive, KernelMode, FALSE, NULL);
        disk = LhStorAcquireDiskById(Ext, req.disk_id);
        if (disk == NULL) {
            KeReleaseMutex(&Ext->ControlMutex, FALSE);
            return STATUS_NOT_FOUND;
        }

        (void)LhStorUnbindDirectInternal(disk);

        uPath.Buffer        = (PWCH)req.nt_path;
        uPath.Length        = (USHORT)(req.nt_path_chars * sizeof(WCHAR));
        uPath.MaximumLength = sizeof(req.nt_path);
        InitializeObjectAttributes(&oa, &uPath, OBJ_KERNEL_HANDLE | OBJ_CASE_INSENSITIVE, NULL, NULL);

        desiredAccess = GENERIC_READ | (req.enable_direct_write ? GENERIC_WRITE : 0);
        RtlZeroMemory(&iosb, sizeof(iosb));
        status = ZwCreateFile(
            &fileHandle,
            desiredAccess,
            &oa,
            &iosb,
            NULL,
            FILE_ATTRIBUTE_NORMAL,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_OPEN,
            FILE_NON_DIRECTORY_FILE | FILE_NO_INTERMEDIATE_BUFFERING,
            NULL,
            0);
        if (!NT_SUCCESS(status)) {
            ExReleaseRundownProtection(&disk->DiskRundown);
            KeReleaseMutex(&Ext->ControlMutex, FALSE);
            return status;
        }

        KeAcquireSpinLock(&disk->RingLock, &irql);
        disk->DirectFileHandle = fileHandle;
        if (disk->Shared != NULL) {
            disk->Shared->bitmap_valid_blocks = req.bitmap_valid_blocks;
        }
        InterlockedExchange(&disk->DirectReadEnabled, req.enable_direct_read ? 1 : 0);
        InterlockedExchange(&disk->DirectWriteEnabled, req.enable_direct_write ? 1 : 0);
        KeReleaseSpinLock(&disk->RingLock, irql);

        ExReleaseRundownProtection(&disk->DiskRundown);
        KeReleaseMutex(&Ext->ControlMutex, FALSE);
        return STATUS_SUCCESS;
    }

    case LHSTOR_OP_UNBIND_DIRECT: {
        LhStorUnbindDirectReq   req;
        LhStorUnbindDirectResp* resp = (LhStorUnbindDirectResp*)Buf;
        PLHSTOR_DISK            disk;
        INT64                   flushed;

        if (InLen < sizeof(LhStorUnbindDirectReq) || OutLen < sizeof(LhStorUnbindDirectResp)) {
            return STATUS_BUFFER_TOO_SMALL;
        }
        req = *(LhStorUnbindDirectReq*)Buf;

        KeWaitForSingleObject(&Ext->ControlMutex, Executive, KernelMode, FALSE, NULL);
        disk = LhStorAcquireDiskById(Ext, req.disk_id);
        if (disk == NULL) {
            KeReleaseMutex(&Ext->ControlMutex, FALSE);
            return STATUS_NOT_FOUND;
        }
        flushed = LhStorUnbindDirectInternal(disk);
        ExReleaseRundownProtection(&disk->DiskRundown);
        KeReleaseMutex(&Ext->ControlMutex, FALSE);

        resp->flushed_revision_delta = flushed;
        *OutBytes = sizeof(*resp);
        return STATUS_SUCCESS;
    }

    case LHSTOR_OP_RING_ENTER: {
        LhStorRingEnterReq   req;
        LhStorRingEnterResp* resp = (LhStorRingEnterResp*)Buf;
        PLHSTOR_DISK         disk;
        LhStorSharedRegion*  shared;
        ULONG                completed;
        UINT32               sqAvail;

        if (InLen < sizeof(LhStorRingEnterReq) || OutLen < sizeof(LhStorRingEnterResp)) {
            return STATUS_BUFFER_TOO_SMALL;
        }
        req = *(LhStorRingEnterReq*)Buf;
        disk = LhStorAcquireDiskById(Ext, req.disk_id);
        if (disk == NULL) {
            return STATUS_NOT_FOUND;
        }
        shared = disk->Shared;
        if (shared == NULL) {
            ExReleaseRundownProtection(&disk->DiskRundown);
            return STATUS_NOT_FOUND;
        }

        completed = LhStorCompleteReadyCq(Ext, disk);
        sqAvail   = shared->sq_tail - shared->sq_head;

        if (sqAvail == 0 && req.wait_for_sq != 0 && InterlockedCompareExchange(&disk->Stopping, 0, 0) == 0) {
            PVOID          waitObjs[2] = { &disk->SqEvent, &disk->StopEvent };
            LARGE_INTEGER  timeout;
            PLARGE_INTEGER pTimeout = NULL;
            if (req.timeout_ms > 0) {
                timeout.QuadPart = -((LONGLONG)req.timeout_ms * 10000LL);
                pTimeout = &timeout;
            }
            KeWaitForMultipleObjects(2, waitObjs, WaitAny, Executive, KernelMode, FALSE, pTimeout, NULL);
            if (InterlockedCompareExchange(&disk->Stopping, 0, 0) == 0) {
                sqAvail = shared->sq_tail - shared->sq_head;
            } else {
                sqAvail = 0;
            }
        }

        RtlZeroMemory(resp, sizeof(*resp));
        resp->cq_completed = completed;
        resp->sq_available = sqAvail;
        resp->stopping     = (InterlockedCompareExchange(&disk->Stopping, 0, 0) != 0) ? 1U : 0U;
        *OutBytes = sizeof(*resp);
        ExReleaseRundownProtection(&disk->DiskRundown);
        return STATUS_SUCCESS;
    }

    case LHSTOR_OP_RESIZE_DISK: {
        LhStorResizeDiskReq req;
        PLHSTOR_DISK        disk;

        if (InLen < sizeof(LhStorResizeDiskReq)) {
            return STATUS_BUFFER_TOO_SMALL;
        }
        req = *(LhStorResizeDiskReq*)Buf;

        KeWaitForSingleObject(&Ext->ControlMutex, Executive, KernelMode, FALSE, NULL);
        disk = LhStorAcquireDiskById(Ext, req.disk_id);
        if (disk == NULL) {
            KeReleaseMutex(&Ext->ControlMutex, FALSE);
            return STATUS_NOT_FOUND;
        }
        if (req.new_size_bytes == 0 || (req.new_size_bytes % disk->LogicalBlockSize) != 0) {
            ExReleaseRundownProtection(&disk->DiskRundown);
            KeReleaseMutex(&Ext->ControlMutex, FALSE);
            return STATUS_INVALID_PARAMETER;
        }
        InterlockedExchange64(&disk->DiskSizeBytes, (LONGLONG)req.new_size_bytes);
        ExReleaseRundownProtection(&disk->DiskRundown);
        KeReleaseMutex(&Ext->ControlMutex, FALSE);

        StorPortNotification(BusChangeDetected, Ext, 0);
        return STATUS_SUCCESS;
    }

    case LHSTOR_OP_QUERY_DISK: {
        LhStorQueryDiskReq   req;
        LhStorQueryDiskResp* resp = (LhStorQueryDiskResp*)Buf;
        PLHSTOR_DISK         disk;
        LhStorSharedRegion*  shared;

        if (InLen < sizeof(LhStorQueryDiskReq) || OutLen < sizeof(LhStorQueryDiskResp)) {
            return STATUS_BUFFER_TOO_SMALL;
        }
        req = *(LhStorQueryDiskReq*)Buf;
        disk = LhStorAcquireDiskById(Ext, req.disk_id);
        if (disk == NULL) {
            return STATUS_NOT_FOUND;
        }
        shared = disk->Shared;
        if (shared == NULL) {
            ExReleaseRundownProtection(&disk->DiskRundown);
            return STATUS_NOT_FOUND;
        }
        RtlZeroMemory(resp, sizeof(*resp));
        resp->disk_id               = disk->DiskId;
        resp->disk_size_bytes       = (UINT64)InterlockedCompareExchange64(&disk->DiskSizeBytes, 0, 0);
        resp->kernel_direct_reads   = shared->kernel_direct_reads;
        resp->kernel_direct_writes  = shared->kernel_direct_writes;
        resp->ring_requests         = shared->ring_requests;
        resp->kernel_revision_delta = shared->kernel_revision_delta;
        resp->path_id               = disk->PathId;
        resp->target_id             = disk->TargetId;
        resp->lun_id                = disk->LunId;
        resp->direct_read_enabled   = (UINT8)(disk->DirectReadEnabled ? 1 : 0);
        resp->direct_write_enabled  = (UINT8)(disk->DirectWriteEnabled ? 1 : 0);
        *OutBytes = sizeof(*resp);
        ExReleaseRundownProtection(&disk->DiskRundown);
        return STATUS_SUCCESS;
    }

    default:
        return STATUS_INVALID_DEVICE_REQUEST;
    }
}

static VOID LhStorHwProcessServiceRequest(PVOID DeviceExtension, PVOID IrpPtr) {
    PLHSTOR_ADAPTER_EXT Ext = (PLHSTOR_ADAPTER_EXT)DeviceExtension;
    PIRP                Irp = (PIRP)IrpPtr;
    PIO_STACK_LOCATION  stack = IoGetCurrentIrpStackLocation(Irp);
    NTSTATUS            status = STATUS_INVALID_DEVICE_REQUEST;
    ULONG_PTR           outBytes = 0;

    if (stack->MajorFunction == IRP_MJ_DEVICE_CONTROL) {
        status = LhStorHandleIoctl(
            Ext,
            Irp->AssociatedIrp.SystemBuffer,
            stack->Parameters.DeviceIoControl.InputBufferLength,
            stack->Parameters.DeviceIoControl.OutputBufferLength,
            &outBytes);
    }

    Irp->IoStatus.Information = outBytes;
    Irp->IoStatus.Status      = status;
    StorPortCompleteServiceIrp(Ext, Irp);
}

static VOID LhStorHwCompleteServiceIrp(PVOID DeviceExtension) {
    PLHSTOR_ADAPTER_EXT Ext = (PLHSTOR_ADAPTER_EXT)DeviceExtension;
    ULONG               i;
    for (i = 0; i < LHSTOR_MAX_DISKS; i++) {
        if (InterlockedCompareExchange(&Ext->Disks[i].InUse, 0, 0) != 0) {
            InterlockedExchange(&Ext->Disks[i].Stopping, 1);
            KeSetEvent(&Ext->Disks[i].StopEvent, IO_NO_INCREMENT, FALSE);
            KeSetEvent(&Ext->Disks[i].SqEvent, IO_NO_INCREMENT, FALSE);
        }
    }
}

static ULONG LhStorHwFindAdapter(
    PVOID                           DeviceExtension,
    PVOID                           HwContext,
    PVOID                           BusInformation,
    PVOID                           LowerDevice,
    PCHAR                           ArgumentString,
    PPORT_CONFIGURATION_INFORMATION ConfigInfo,
    PBOOLEAN                        Again)
{
    PLHSTOR_ADAPTER_EXT Ext = (PLHSTOR_ADAPTER_EXT)DeviceExtension;
    PVOID               adapterDo = NULL, pdo = NULL, lowerDo = NULL;
    NTSTATUS            status;
    ULONG               w;

    UNREFERENCED_PARAMETER(HwContext);
    UNREFERENCED_PARAMETER(BusInformation);
    UNREFERENCED_PARAMETER(LowerDevice);
    UNREFERENCED_PARAMETER(ArgumentString);
    UNREFERENCED_PARAMETER(Again);

    RtlZeroMemory(Ext, sizeof(*Ext));
    if (StorPortGetDeviceObjects(Ext, &adapterDo, &pdo, &lowerDo) != STOR_STATUS_SUCCESS || pdo == NULL) {
        return SP_RETURN_NOT_FOUND;
    }
    Ext->AdapterDeviceObject  = (PDEVICE_OBJECT)adapterDo;
    Ext->PhysicalDeviceObject = (PDEVICE_OBJECT)pdo;
    KeInitializeSpinLock(&Ext->AdapterLock);
    KeInitializeMutex(&Ext->ControlMutex, 0);
    KeInitializeSpinLock(&Ext->DirectQueueLock);
    InitializeListHead(&Ext->DirectQueueHead);
    KeInitializeSemaphore(&Ext->DirectQueueSem, 0, MAXLONG);

    ConfigInfo->VirtualDevice               = TRUE;
    ConfigInfo->MaximumTransferLength       = LHSTOR_MAX_TRANSFER_BYTES;
    ConfigInfo->NumberOfPhysicalBreaks      = (LHSTOR_MAX_TRANSFER_BYTES / PAGE_SIZE) + 1;
    ConfigInfo->AlignmentMask               = FILE_BYTE_ALIGNMENT;
    ConfigInfo->NumberOfBuses               = 1;
    ConfigInfo->CachesData                  = TRUE;
    if (ConfigInfo->Dma64BitAddresses == SCSI_DMA64_SYSTEM_SUPPORTED) {
        ConfigInfo->Dma64BitAddresses       = SCSI_DMA64_MINIPORT_SUPPORTED;
    }
    ConfigInfo->MaximumNumberOfTargets      = LHSTOR_MAX_TARGETS;
    ConfigInfo->MaximumNumberOfLogicalUnits = LHSTOR_MAX_LUNS_PER_TARGET;
    ConfigInfo->WmiDataProvider             = FALSE;
    ConfigInfo->SynchronizationModel        = StorSynchronizeFullDuplex;
    ConfigInfo->MapBuffers                  = STOR_MAP_ALL_BUFFERS_INCLUDING_READ_WRITE;

    status = IoRegisterDeviceInterface(Ext->PhysicalDeviceObject, &LHSTOR_ADAPTER_GUID, NULL, &Ext->DeviceInterface);
    if (!NT_SUCCESS(status)) {
        return SP_RETURN_NOT_FOUND;
    }

    for (w = 0; w < LHSTOR_DIRECT_WORKERS; w++) {
        HANDLE            th = NULL;
        OBJECT_ATTRIBUTES oa;
        InitializeObjectAttributes(&oa, NULL, OBJ_KERNEL_HANDLE, NULL, NULL);
        status = PsCreateSystemThread(&th, THREAD_ALL_ACCESS, &oa, NULL, NULL, LhStorDirectWorkerThread, Ext);
        if (NT_SUCCESS(status)) {
            PVOID threadObj = NULL;
            if (NT_SUCCESS(ObReferenceObjectByHandle(th, SYNCHRONIZE, NULL, KernelMode, &threadObj, NULL))) {
                Ext->WorkerThreads[Ext->WorkerCount++] = threadObj;
            }
            ZwClose(th);
        }
    }

    g_AdapterExt = Ext;
    return SP_RETURN_FOUND;
}

static BOOLEAN LhStorHwInitialize(PVOID DeviceExtension) {
    PLHSTOR_ADAPTER_EXT Ext = (PLHSTOR_ADAPTER_EXT)DeviceExtension;
    if (!Ext->InterfaceEnabled && Ext->DeviceInterface.Buffer != NULL) {
        if (NT_SUCCESS(IoSetDeviceInterfaceState(&Ext->DeviceInterface, TRUE))) {
            Ext->InterfaceEnabled = TRUE;
        }
    }
    return TRUE;
}

static VOID LhStorHwFreeAdapterResources(PVOID DeviceExtension) {
    PLHSTOR_ADAPTER_EXT Ext = (PLHSTOR_ADAPTER_EXT)DeviceExtension;
    ULONG               i;

    if (Ext->InterfaceEnabled) {
        IoSetDeviceInterfaceState(&Ext->DeviceInterface, FALSE);
        Ext->InterfaceEnabled = FALSE;
    }
    if (Ext->DeviceInterface.Buffer != NULL) {
        RtlFreeUnicodeString(&Ext->DeviceInterface);
        RtlZeroMemory(&Ext->DeviceInterface, sizeof(Ext->DeviceInterface));
    }

    for (i = 0; i < LHSTOR_MAX_DISKS; i++) {
        if (InterlockedCompareExchange(&Ext->Disks[i].InUse, 0, 0) != 0) {
            LhStorCleanupDisk(Ext, &Ext->Disks[i], NULL, FALSE);
        }
    }

    InterlockedExchange(&Ext->ShutdownWorkers, 1);
    if (Ext->WorkerCount > 0) {
        KeReleaseSemaphore(&Ext->DirectQueueSem, IO_NO_INCREMENT, (LONG)Ext->WorkerCount, FALSE);
        for (i = 0; i < Ext->WorkerCount; i++) {
            KeWaitForSingleObject(Ext->WorkerThreads[i], Executive, KernelMode, FALSE, NULL);
            ObDereferenceObject(Ext->WorkerThreads[i]);
            Ext->WorkerThreads[i] = NULL;
        }
        Ext->WorkerCount = 0;
    }
    if (g_AdapterExt == Ext) {
        g_AdapterExt = NULL;
    }
}

static BOOLEAN LhStorHwResetBus(PVOID DeviceExtension, ULONG PathId) {
    LhStorDrainBusRingSrbs((PLHSTOR_ADAPTER_EXT)DeviceExtension, (UCHAR)PathId, SRB_STATUS_BUS_RESET);
    StorPortCompleteRequest(DeviceExtension, (UCHAR)PathId, SP_UNTAGGED, SP_UNTAGGED, SRB_STATUS_BUS_RESET);
    return TRUE;
}

static SCSI_ADAPTER_CONTROL_STATUS LhStorHwAdapterControl(
    PVOID                     DeviceExtension,
    SCSI_ADAPTER_CONTROL_TYPE ControlType,
    PVOID                     Parameters)
{
    UNREFERENCED_PARAMETER(DeviceExtension);
    if (ControlType == ScsiQuerySupportedControlTypes) {
        PSCSI_SUPPORTED_CONTROL_TYPE_LIST list = (PSCSI_SUPPORTED_CONTROL_TYPE_LIST)Parameters;
        if (list != NULL) {
            if (ScsiQuerySupportedControlTypes < list->MaxControlType) list->SupportedTypeList[ScsiQuerySupportedControlTypes] = TRUE;
            if (ScsiStopAdapter < list->MaxControlType)                list->SupportedTypeList[ScsiStopAdapter] = TRUE;
            if (ScsiRestartAdapter < list->MaxControlType)             list->SupportedTypeList[ScsiRestartAdapter] = TRUE;
        }
    }
    return ScsiAdapterControlSuccess;
}

static VOID LhStorDriverUnload(PDRIVER_OBJECT DriverObject) {
    if (g_StorPortUnload != NULL) {
        g_StorPortUnload(DriverObject);
    }
}

NTSTATUS DriverEntry(PDRIVER_OBJECT DriverObject, PUNICODE_STRING RegistryPath) {
    VIRTUAL_HW_INITIALIZATION_DATA hw;
    NTSTATUS                       status;

    RtlZeroMemory(&hw, sizeof(hw));

    hw.HwInitializationDataSize = sizeof(VIRTUAL_HW_INITIALIZATION_DATA);
    hw.AdapterInterfaceType     = Internal;
    hw.HwInitialize             = LhStorHwInitialize;
    hw.HwStartIo                = LhStorHwStartIo;
    hw.HwFindAdapter            = LhStorHwFindAdapter;
    hw.HwResetBus               = LhStorHwResetBus;
    hw.HwAdapterControl         = LhStorHwAdapterControl;
    hw.HwFreeAdapterResources   = LhStorHwFreeAdapterResources;
    hw.HwProcessServiceRequest  = LhStorHwProcessServiceRequest;
    hw.HwCompleteServiceIrp     = LhStorHwCompleteServiceIrp;
    hw.DeviceExtensionSize      = sizeof(LHSTOR_ADAPTER_EXT);
    hw.MapBuffers               = STOR_MAP_ALL_BUFFERS_INCLUDING_READ_WRITE;
    hw.TaggedQueuing            = TRUE;
    hw.AutoRequestSense         = TRUE;
    hw.MultipleRequestPerLu     = TRUE;

    status = StorPortInitialize(DriverObject, RegistryPath, (PHW_INITIALIZATION_DATA)&hw, NULL);
    if (NT_SUCCESS(status)) {
        g_StorPortUnload = DriverObject->DriverUnload;
        DriverObject->DriverUnload = LhStorDriverUnload;
    }
    return status;
}
