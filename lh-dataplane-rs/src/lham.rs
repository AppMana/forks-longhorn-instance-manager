use crate::abi::LHSTOR_BITMAP_MAX_BYTES;
use crate::win32::{open_direct_layer_and_map, AlignedBuf, RandomAccessFile};
use core::sync::atomic::{AtomicU8, Ordering};
use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::{Mutex, RwLock};

pub const MAP_BLOCK: u64 = 4096;
pub const MAP_PAGE_SIZE: usize = 4096;
pub const MAP_PAGE_HEADER: usize = 16;
pub const MAP_BITMAP_BYTES: usize = (MAP_PAGE_SIZE - MAP_PAGE_HEADER) / 2; // 2040 bytes
pub const MAP_BLOCKS_PER_PAGE: u64 = (MAP_BITMAP_BYTES * 8) as u64; // 16,320 blocks

const LHAM_MAGIC: [u8; 4] = *b"LHAM";

#[derive(Clone, Debug)]
pub struct MapPage {
    pub index: u32,
    pub set: [u8; MAP_BITMAP_BYTES],
    pub pend: [u8; MAP_BITMAP_BYTES],
}

impl PartialEq for MapPage {
    fn eq(&self, other: &Self) -> bool {
        self.index == other.index && self.set == other.set && self.pend == other.pend
    }
}
impl Eq for MapPage {}

impl MapPage {
    pub fn empty(index: u32) -> Self {
        Self {
            index,
            set: [0u8; MAP_BITMAP_BYTES],
            pend: [0u8; MAP_BITMAP_BYTES],
        }
    }

    #[inline]
    pub fn bit(bitmap: &[u8; MAP_BITMAP_BYTES], idx: usize) -> bool {
        (bitmap[idx >> 3] & (1u8 << (idx & 7))) != 0
    }

    #[inline]
    pub fn set_bit(bitmap: &mut [u8; MAP_BITMAP_BYTES], idx: usize, val: bool) {
        if val {
            bitmap[idx >> 3] |= 1u8 << (idx & 7);
        } else {
            bitmap[idx >> 3] &= !(1u8 << (idx & 7));
        }
    }

    pub fn page_checksum(buf: &[u8]) -> u32 {
        let c = crc32c::crc32c(&buf[0..12]);
        crc32c::crc32c_append(c, &buf[MAP_PAGE_HEADER..MAP_PAGE_SIZE])
    }

    pub fn encode(&self, buf: &mut [u8]) {
        buf[0..4].copy_from_slice(&LHAM_MAGIC);
        buf[4..8].copy_from_slice(&self.index.to_le_bytes());
        buf[8..12].copy_from_slice(&0u32.to_le_bytes());
        buf[MAP_PAGE_HEADER..MAP_PAGE_HEADER + MAP_BITMAP_BYTES].copy_from_slice(&self.set);
        buf[MAP_PAGE_HEADER + MAP_BITMAP_BYTES..MAP_PAGE_SIZE].copy_from_slice(&self.pend);
        let crc = Self::page_checksum(buf);
        buf[12..16].copy_from_slice(&crc.to_le_bytes());
    }

    pub fn decode(buf: &[u8], expected_index: u32) -> io::Result<Self> {
        if buf.len() < MAP_PAGE_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "short LHAM page",
            ));
        }
        if buf[..MAP_PAGE_SIZE].iter().all(|&b| b == 0) {
            return Ok(Self::empty(expected_index));
        }
        if buf[0..4] != LHAM_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "allocation map invalid: bad magic",
            ));
        }
        let idx = u32::from_le_bytes(buf[4..8].try_into().unwrap());
        let stored_crc = u32::from_le_bytes(buf[12..16].try_into().unwrap());
        if idx != expected_index || stored_crc != Self::page_checksum(buf) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("allocation map invalid: page {} fails its check", expected_index),
            ));
        }
        let mut set = [0u8; MAP_BITMAP_BYTES];
        let mut pend = [0u8; MAP_BITMAP_BYTES];
        set.copy_from_slice(&buf[MAP_PAGE_HEADER..MAP_PAGE_HEADER + MAP_BITMAP_BYTES]);
        pend.copy_from_slice(&buf[MAP_PAGE_HEADER + MAP_BITMAP_BYTES..MAP_PAGE_SIZE]);
        for i in 0..MAP_BITMAP_BYTES {
            if (set[i] & pend[i]) != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "allocation map invalid: page {} has blocks both set and pending",
                        expected_index
                    ),
                ));
            }
        }
        Ok(Self {
            index: expected_index,
            set,
            pend,
        })
    }
}

struct MapState {
    cache: HashMap<u32, MapPage>,
    page_buf: AlignedBuf,
    recovered: bool,
}

/// Direct writer/reader for an active Longhorn Windows `volume-head-NNN.img` layer and its
/// `.longhorn-allocation/<volSerial>-<fileID>` LHAM allocation map.
pub struct DirectHeadLayer {
    io_lock: RwLock<()>,
    state: Mutex<MapState>,
    fast_file: Box<dyn RandomAccessFile>,
    through_file: Box<dyn RandomAccessFile>,
    store_file: Box<dyn RandomAccessFile>,
}

impl DirectHeadLayer {
    pub fn open(layer_path: &Path) -> io::Result<Self> {
        let (fast_file, through_file, store_file) = open_direct_layer_and_map(layer_path)?;
        let layer = Self {
            io_lock: RwLock::new(()),
            state: Mutex::new(MapState {
                cache: HashMap::new(),
                page_buf: AlignedBuf::new_zeroed(MAP_PAGE_SIZE),
                recovered: false,
            }),
            fast_file,
            through_file,
            store_file,
        };
        {
            let mut st = layer.state.lock().unwrap();
            layer.recover_locked(&mut st)?;
        }
        Ok(layer)
    }

    fn read_page_locked(&self, st: &mut MapState, index: u32) -> io::Result<MapPage> {
        if let Some(p) = st.cache.get(&index) {
            return Ok(p.clone());
        }
        st.page_buf.fill(0);
        let n = self
            .store_file
            .read_at(&mut st.page_buf, (index as u64) * (MAP_PAGE_SIZE as u64))?;
        let page = if n == 0 {
            MapPage::empty(index)
        } else if n < MAP_PAGE_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("allocation map invalid: page {} is short ({})", index, n),
            ));
        } else {
            MapPage::decode(&st.page_buf, index)?
        };
        st.cache.insert(index, page.clone());
        Ok(page)
    }

    fn write_page_locked(&self, st: &mut MapState, page: &MapPage) -> io::Result<()> {
        page.encode(&mut st.page_buf);
        let n = self
            .store_file
            .write_at(&st.page_buf, (page.index as u64) * (MAP_PAGE_SIZE as u64))?;
        if n != MAP_PAGE_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "short LHAM page write",
            ));
        }
        st.cache.insert(page.index, page.clone());
        Ok(())
    }

    fn recover_locked(&self, st: &mut MapState) -> io::Result<()> {
        if st.recovered {
            return Ok(());
        }
        let size = self.store_file.file_len()?;
        let pages = size.div_ceil(MAP_PAGE_SIZE as u64);
        for p_idx in 0..pages {
            let mut page = self.read_page_locked(st, p_idx as u32)?;
            let mut had_pend = false;
            for bit_idx in 0..(MAP_BLOCKS_PER_PAGE as usize) {
                if MapPage::bit(&page.pend, bit_idx) {
                    had_pend = true;
                    let off = (p_idx * MAP_BLOCKS_PER_PAGE + (bit_idx as u64)) * MAP_BLOCK;
                    self.through_file.set_zero_data(off, MAP_BLOCK)?;
                }
            }
            if had_pend {
                page.pend = [0u8; MAP_BITMAP_BYTES];
                self.write_page_locked(st, &page)?;
            }
        }
        st.recovered = true;
        Ok(())
    }

    fn update_range_locked<F>(&self, st: &mut MapState, first: u64, last: u64, mut f: F) -> io::Result<()>
    where
        F: FnMut(&mut MapPage, usize),
    {
        let start_page = first / MAP_BLOCKS_PER_PAGE;
        let end_page = last / MAP_BLOCKS_PER_PAGE;
        for p_idx in start_page..=end_page {
            let orig = self.read_page_locked(st, p_idx as u32)?;
            let mut next = orig.clone();
            let lo = first.max(p_idx * MAP_BLOCKS_PER_PAGE);
            let hi = last.min((p_idx + 1) * MAP_BLOCKS_PER_PAGE - 1);
            for b in lo..=hi {
                f(&mut next, (b - p_idx * MAP_BLOCKS_PER_PAGE) as usize);
            }
            if next != orig {
                self.write_page_locked(st, &next)?;
            }
        }
        Ok(())
    }

    pub fn all_blocks_set(&self, first: u64, last: u64) -> io::Result<bool> {
        let mut st = self.state.lock().unwrap();
        self.recover_locked(&mut st)?;
        self.all_blocks_set_locked(&mut st, first, last)
    }

    fn all_blocks_set_locked(&self, st: &mut MapState, first: u64, last: u64) -> io::Result<bool> {
        let start_page = first / MAP_BLOCKS_PER_PAGE;
        let end_page = last / MAP_BLOCKS_PER_PAGE;
        for p_idx in start_page..=end_page {
            let page = self.read_page_locked(st, p_idx as u32)?;
            let lo = first.max(p_idx * MAP_BLOCKS_PER_PAGE);
            let hi = last.min((p_idx + 1) * MAP_BLOCKS_PER_PAGE - 1);
            for b in lo..=hi {
                if !MapPage::bit(&page.set, (b - p_idx * MAP_BLOCKS_PER_PAGE) as usize) {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    pub fn is_block_set(&self, block: u64) -> io::Result<bool> {
        self.all_blocks_set(block, block)
    }

    /// Exports the packed `set` bitmap of `volume-head-NNN.img` into `LhStorSharedRegion.alloc_bitmap`
    /// and returns `bitmap_valid_blocks` (capped at `LHSTOR_BITMAP_MAX_BYTES * 8` = 32 GiB).
    pub fn export_to_kernel_bitmap(
        &self,
        kernel_bitmap: &[AtomicU8; LHSTOR_BITMAP_MAX_BYTES],
        disk_size_bytes: u64,
    ) -> io::Result<u32> {
        let mut st = self.state.lock().unwrap();
        self.recover_locked(&mut st)?;

        for slot in kernel_bitmap.iter() {
            slot.store(0, Ordering::Relaxed);
        }

        let max_blocks = (LHSTOR_BITMAP_MAX_BYTES as u64) * 8;
        let total_blocks = (disk_size_bytes / MAP_BLOCK).min(max_blocks);
        let store_len = self.store_file.file_len()?;
        let existing_pages = store_len.div_ceil(MAP_PAGE_SIZE as u64);
        let needed_pages = total_blocks.div_ceil(MAP_BLOCKS_PER_PAGE).min(existing_pages);

        // Because MAP_BLOCKS_PER_PAGE = 16,320 = 2,040 * 8, LHAM set bytes map 1:1 to kernel_bitmap bytes!
        for p_idx in 0..needed_pages {
            let page = self.read_page_locked(&mut st, p_idx as u32)?;
            let dst_start = (p_idx as usize) * MAP_BITMAP_BYTES;
            if dst_start >= LHSTOR_BITMAP_MAX_BYTES {
                break;
            }
            let copy_len = MAP_BITMAP_BYTES.min(LHSTOR_BITMAP_MAX_BYTES - dst_start);
            for i in 0..copy_len {
                if page.set[i] != 0 {
                    kernel_bitmap[dst_start + i].store(page.set[i], Ordering::Relaxed);
                }
            }
        }
        core::sync::atomic::fence(Ordering::Release);
        Ok(total_blocks as u32)
    }

    /// Reads 4 KiB-aligned `buf` from `volume-head-NNN.img` assuming blocks are allocated in head.
    pub fn read_allocated_aligned(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        let _guard = self.io_lock.read().unwrap();
        if ((buf.as_ptr() as usize) & 0xFFF) == 0 && (offset & 0xFFF) == 0 && (buf.len() & 0xFFF) == 0 {
            let n = self.fast_file.read_at(buf, offset)?;
            if n < buf.len() {
                buf[n..].fill(0);
            }
            return Ok(());
        }
        let mut aligned = AlignedBuf::new_zeroed(buf.len().div_ceil(4096) * 4096);
        let n = self.fast_file.read_at(&mut aligned[..buf.len()], offset)?;
        buf[..n].copy_from_slice(&aligned[..n]);
        if n < buf.len() {
            buf[n..].fill(0);
        }
        Ok(())
    }

    /// Crash-safe LHAM write of 4 KiB-aligned `data` at 4 KiB-aligned `offset`, promoting any
    /// newly allocated 4 KiB blocks into `kernel_bitmap` so subsequent reads/overwrites run in Ring-0!
    pub fn write_aligned_4k(
        &self,
        data: &[u8],
        offset: u64,
        kernel_bitmap: Option<&[AtomicU8; LHSTOR_BITMAP_MAX_BYTES]>,
    ) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        debug_assert!((offset & 0xFFF) == 0 && (data.len() & 0xFFF) == 0);
        let first = offset / MAP_BLOCK;
        let last = (offset + (data.len() as u64) - 1) / MAP_BLOCK;

        // Fast-path: concurrent overwrite of already-allocated blocks
        {
            let _r = self.io_lock.read().unwrap();
            let all_set = {
                let mut st = self.state.lock().unwrap();
                self.recover_locked(&mut st)?;
                self.all_blocks_set_locked(&mut st, first, last)?
            };
            if all_set {
                return self.write_raw_no_lock(data, offset, false);
            }
        }

        // Allocation path: pend -> write-through -> set -> promote kernel_bitmap
        let _w = self.io_lock.write().unwrap();
        let mut st = self.state.lock().unwrap();
        self.recover_locked(&mut st)?;
        if self.all_blocks_set_locked(&mut st, first, last)? {
            drop(st);
            return self.write_raw_no_lock(data, offset, false);
        }

        self.update_range_locked(&mut st, first, last, |page, idx| {
            if !MapPage::bit(&page.set, idx) {
                MapPage::set_bit(&mut page.pend, idx, true);
            }
        })?;

        self.write_raw_no_lock(data, offset, true)?;

        self.update_range_locked(&mut st, first, last, |page, idx| {
            if MapPage::bit(&page.pend, idx) {
                MapPage::set_bit(&mut page.pend, idx, false);
                MapPage::set_bit(&mut page.set, idx, true);
            }
        })?;

        if let Some(kb) = kernel_bitmap {
            let max_bits = (LHSTOR_BITMAP_MAX_BYTES as u64) * 8;
            for b in first..=last.min(max_bits.saturating_sub(1)) {
                kb[(b >> 3) as usize].fetch_or(1u8 << (b & 7), Ordering::Release);
            }
        }
        Ok(())
    }

    fn write_raw_no_lock(&self, data: &[u8], offset: u64, write_through: bool) -> io::Result<()> {
        let target = if write_through {
            &self.through_file
        } else {
            &self.fast_file
        };
        if ((data.as_ptr() as usize) & 0xFFF) == 0 {
            let n = target.write_at(data, offset)?;
            if n != data.len() {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "short direct write"));
            }
            return Ok(());
        }
        let mut aligned = AlignedBuf::new_zeroed(data.len());
        aligned.copy_from_slice(data);
        let n = target.write_at(&aligned, offset)?;
        if n != data.len() {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "short direct write"));
        }
        Ok(())
    }

    pub fn punch_hole(
        &self,
        offset: u64,
        length: u64,
        kernel_bitmap: Option<&[AtomicU8; LHSTOR_BITMAP_MAX_BYTES]>,
    ) -> io::Result<()> {
        if length == 0 {
            return Ok(());
        }
        let _w = self.io_lock.write().unwrap();
        let mut st = self.state.lock().unwrap();
        self.recover_locked(&mut st)?;

        let end = offset + length;
        let full0 = offset.div_ceil(MAP_BLOCK);
        let full1 = end / MAP_BLOCK;

        // Zero partial edge blocks if allocated in head
        let mut edges = vec![offset / MAP_BLOCK];
        let last_edge = (end - 1) / MAP_BLOCK;
        if last_edge != edges[0] {
            edges.push(last_edge);
        }
        for b in edges {
            let lo = offset.max(b * MAP_BLOCK);
            let hi = end.min((b + 1) * MAP_BLOCK);
            if lo == b * MAP_BLOCK && hi == (b + 1) * MAP_BLOCK {
                continue;
            }
            if self.all_blocks_set_locked(&mut st, b, b)? {
                let mut blk = AlignedBuf::new_zeroed(MAP_BLOCK as usize);
                let _ = self.through_file.read_at(&mut blk, b * MAP_BLOCK)?;
                let s = (lo - b * MAP_BLOCK) as usize;
                let e = (hi - b * MAP_BLOCK) as usize;
                blk[s..e].fill(0);
                self.through_file.write_at(&blk, b * MAP_BLOCK)?;
            }
        }

        if full0 >= full1 {
            return Ok(());
        }

        if let Some(kb) = kernel_bitmap {
            let max_bits = (LHSTOR_BITMAP_MAX_BYTES as u64) * 8;
            for b in full0..full1.min(max_bits) {
                kb[(b >> 3) as usize].fetch_and(!(1u8 << (b & 7)), Ordering::Release);
            }
        }

        self.update_range_locked(&mut st, full0, full1 - 1, |page, idx| {
            if MapPage::bit(&page.set, idx) {
                MapPage::set_bit(&mut page.set, idx, false);
                MapPage::set_bit(&mut page.pend, idx, true);
            }
        })?;

        self.through_file
            .set_zero_data(full0 * MAP_BLOCK, (full1 - full0) * MAP_BLOCK)?;

        self.update_range_locked(&mut st, full0, full1 - 1, |page, idx| {
            MapPage::set_bit(&mut page.pend, idx, false);
        })?;
        Ok(())
    }

    pub fn flush(&self) -> io::Result<()> {
        self.fast_file.flush()
    }
}

/// Atomically increments `revision.counter` on disk if present (used during live engine SwitchOver).
pub fn flush_revision_delta_to_disk(replica_dir: &Path, delta: i64) -> io::Result<i64> {
    if delta <= 0 {
        return Ok(0);
    }
    let rev_path = replica_dir.join("revision.counter");
    if !rev_path.exists() {
        return Ok(0);
    }
    let raw = std::fs::read(&rev_path)?;
    let trimmed = String::from_utf8_lossy(&raw)
        .trim_matches(char::from(0))
        .trim()
        .to_string();
    let cur: i64 = trimmed.parse().unwrap_or(0);
    let next = cur + delta;
    let mut out = AlignedBuf::new_zeroed(4096);
    let text = next.to_string();
    out[..text.len()].copy_from_slice(text.as_bytes());
    #[cfg(windows)]
    {
        let f = crate::win32::os_win::WinOverlappedFile::open(&rev_path, false, true, true, false)?;
        f.write_at(&out, 0)?;
    }
    #[cfg(unix)]
    {
        std::fs::write(&rev_path, &out[..])?;
    }
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lham_page_encode_decode_go_parity() {
        let mut p = MapPage::empty(3);
        MapPage::set_bit(&mut p.set, 0, true);
        MapPage::set_bit(&mut p.set, 17, true);
        MapPage::set_bit(&mut p.set, 16319, true);

        let mut buf = vec![0u8; MAP_PAGE_SIZE];
        p.encode(&mut buf);
        assert_eq!(&buf[0..4], b"LHAM");
        assert_eq!(u32::from_le_bytes(buf[4..8].try_into().unwrap()), 3);

        let decoded = MapPage::decode(&buf, 3).expect("valid LHAM page");
        assert_eq!(decoded, p);

        // Corrupt 1 bit -> CRC-32C Castagnoli must reject
        buf[500] ^= 0x01;
        assert!(MapPage::decode(&buf, 3).is_err());
    }

    #[test]
    fn test_direct_head_layer_write_export_and_punch() {
        let dir = std::env::temp_dir().join(format!("lhstor-lham-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let img = dir.join("volume-head-000.img");
        {
            let f = std::fs::File::create(&img).unwrap();
            f.set_len(64 * 1024 * 1024).unwrap();
        }

        let layer = DirectHeadLayer::open(&img).unwrap();
        let kb: Box<[AtomicU8; LHSTOR_BITMAP_MAX_BYTES]> =
            unsafe { Box::from_raw(Box::into_raw(vec![0u8; LHSTOR_BITMAP_MAX_BYTES].into_boxed_slice()) as *mut _) };

        let valid = layer.export_to_kernel_bitmap(&kb, 64 * 1024 * 1024).unwrap();
        assert_eq!(valid, 16384);
        assert_eq!(kb[0].load(Ordering::Relaxed), 0);

        // Write 8 KiB across blocks 2 and 3 (offset 8192)
        let mut payload = vec![0xA5u8; 8192];
        payload[4096..].fill(0x5A);
        layer.write_aligned_4k(&payload, 8192, Some(&kb)).unwrap();

        assert!(layer.is_block_set(2).unwrap());
        assert!(layer.is_block_set(3).unwrap());
        assert!(!layer.is_block_set(1).unwrap());
        assert_eq!(kb[0].load(Ordering::Relaxed) & 0b0000_1100, 0b0000_1100);

        let mut read_back = vec![0u8; 8192];
        layer.read_allocated_aligned(&mut read_back, 8192).unwrap();
        assert_eq!(read_back, payload);

        // Re-open from disk to prove LHAM persistence & export across page boundary (> 16320 blocks)
        let hi_off = 16321 * 4096;
        let f_meta = std::fs::OpenOptions::new().write(true).open(&img).unwrap();
        f_meta.set_len(128 * 1024 * 1024).unwrap();
        layer.write_aligned_4k(&payload[..4096], hi_off, Some(&kb)).unwrap();

        let layer2 = DirectHeadLayer::open(&img).unwrap();
        let kb2: Box<[AtomicU8; LHSTOR_BITMAP_MAX_BYTES]> =
            unsafe { Box::from_raw(Box::into_raw(vec![0u8; LHSTOR_BITMAP_MAX_BYTES].into_boxed_slice()) as *mut _) };
        layer2.export_to_kernel_bitmap(&kb2, 128 * 1024 * 1024).unwrap();
        assert_ne!(kb2[(16321 >> 3) as usize].load(Ordering::Relaxed) & (1 << (16321 & 7)), 0);

        // Punch hole on block 2
        layer2.punch_hole(8192, 4096, Some(&kb2)).unwrap();
        assert!(!layer2.is_block_set(2).unwrap());
        assert!(layer2.is_block_set(3).unwrap());
        assert_eq!(kb2[0].load(Ordering::Relaxed) & 0b0000_1100, 0b0000_1000);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
