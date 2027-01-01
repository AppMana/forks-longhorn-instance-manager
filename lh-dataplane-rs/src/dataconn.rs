use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

pub const MAGIC_VERSION: u16 = 0x1b01;
pub const HEADER_BYTES: usize = 26;

pub const TYPE_READ: u32 = 0;
pub const TYPE_WRITE: u32 = 1;
pub const TYPE_RESPONSE: u32 = 2;
pub const TYPE_ERROR: u32 = 3;
pub const TYPE_EOF: u32 = 4;
pub const TYPE_CLOSE: u32 = 5;
pub const TYPE_PING: u32 = 6;
pub const TYPE_UNMAP: u32 = 7;
pub const TYPE_ENOSPC: u32 = 8;

#[derive(Debug)]
struct RespSlot {
    done: bool,
    msg_type: u32,
    size: u32,
    data: Vec<u8>,
}

struct WireConn {
    addr: String,
    writer: Mutex<TcpStream>,
    inflight: Mutex<HashMap<u32, Arc<(Mutex<RespSlot>, Condvar)>>>,
    dead: AtomicBool,
}

impl WireConn {
    fn connect(addr: &str, timeout: Duration) -> io::Result<Arc<Self>> {
        let sock_addr: SocketAddr = addr
            .parse()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let stream = TcpStream::connect_timeout(&sock_addr, timeout)?;
        stream.set_nodelay(true)?;
        let reader_stream = stream.try_clone()?;

        let wire = Arc::new(Self {
            addr: addr.to_string(),
            writer: Mutex::new(stream),
            inflight: Mutex::new(HashMap::new()),
            dead: AtomicBool::new(false),
        });

        let wire_reader = Arc::clone(&wire);
        thread::Builder::new()
            .name(format!("lh-dc-rd-{}", addr))
            .spawn(move || wire_reader.reader_loop(reader_stream))?;

        Ok(wire)
    }

    fn reader_loop(&self, mut stream: TcpStream) {
        let mut hdr = [0u8; HEADER_BYTES];
        loop {
            if let Err(e) = stream.read_exact(&mut hdr) {
                self.fail_all(&format!("dataconn read header from {} failed: {}", self.addr, e));
                return;
            }
            let magic = u16::from_le_bytes([hdr[0], hdr[1]]);
            if magic != MAGIC_VERSION {
                self.fail_all(&format!("wrong dataconn magic 0x{:x}", magic));
                return;
            }
            let seq = u32::from_le_bytes(hdr[2..6].try_into().unwrap());
            let msg_type = u32::from_le_bytes(hdr[6..10].try_into().unwrap());
            let size = u32::from_le_bytes(hdr[18..22].try_into().unwrap());
            let data_len = u32::from_le_bytes(hdr[22..26].try_into().unwrap()) as usize;

            let mut payload = Vec::new();
            if data_len > 0 {
                payload.resize(data_len, 0);
                if let Err(e) = stream.read_exact(&mut payload) {
                    self.fail_all(&format!("dataconn read payload from {} failed: {}", self.addr, e));
                    return;
                }
            }

            if msg_type == TYPE_CLOSE {
                self.fail_all("remote dataconn server closed connection");
                return;
            }

            let waiter = self.inflight.lock().unwrap().remove(&seq);
            if let Some(pair) = waiter {
                let (mu, cv) = &*pair;
                let mut slot = mu.lock().unwrap();
                slot.done = true;
                slot.msg_type = msg_type;
                slot.size = size;
                slot.data = payload;
                cv.notify_one();
            }
        }
    }

    fn fail_all(&self, msg: &str) {
        self.dead.store(true, Ordering::Release);
        let mut map = self.inflight.lock().unwrap();
        for (_, pair) in map.drain() {
            let (mu, cv) = &*pair;
            let mut slot = mu.lock().unwrap();
            slot.done = true;
            slot.msg_type = TYPE_ERROR;
            slot.data = msg.as_bytes().to_vec();
            cv.notify_one();
        }
    }

    fn roundtrip(
        &self,
        seq: u32,
        op_type: u32,
        offset: i64,
        size: u32,
        write_payload: Option<&[u8]>,
        read_out: Option<&mut [u8]>,
    ) -> io::Result<usize> {
        if self.dead.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                format!("dataconn wire {} is closed", self.addr),
            ));
        }

        let waiter = Arc::new((
            Mutex::new(RespSlot {
                done: false,
                msg_type: 0,
                size: 0,
                data: Vec::new(),
            }),
            Condvar::new(),
        ));
        self.inflight.lock().unwrap().insert(seq, Arc::clone(&waiter));

        let payload_len = write_payload.map(|b| b.len() as u32).unwrap_or(0);
        let mut hdr = [0u8; HEADER_BYTES];
        hdr[0..2].copy_from_slice(&MAGIC_VERSION.to_le_bytes());
        hdr[2..6].copy_from_slice(&seq.to_le_bytes());
        hdr[6..10].copy_from_slice(&op_type.to_le_bytes());
        hdr[10..18].copy_from_slice(&(offset as u64).to_le_bytes());
        hdr[18..22].copy_from_slice(&size.to_le_bytes());
        hdr[22..26].copy_from_slice(&payload_len.to_le_bytes());

        {
            let mut w = self.writer.lock().unwrap();
            let send_res = if let Some(data) = write_payload {
                // Zero-copy vectored write directly from LhStorSharedRegion.arena!
                write_all_vectored(&mut *w, &hdr, data)
            } else {
                w.write_all(&hdr)
            };
            if let Err(e) = send_res {
                self.inflight.lock().unwrap().remove(&seq);
                self.fail_all(&e.to_string());
                return Err(e);
            }
        }

        let (mu, cv) = &*waiter;
        let mut slot = mu.lock().unwrap();
        while !slot.done {
            let (guard, timeout_res) = cv.wait_timeout(slot, Duration::from_secs(16)).unwrap();
            slot = guard;
            if timeout_res.timed_out() && !slot.done {
                self.inflight.lock().unwrap().remove(&seq);
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("dataconn timeout talking to {}", self.addr),
                ));
            }
        }

        match slot.msg_type {
            TYPE_RESPONSE | TYPE_EOF => {
                if let Some(dst) = read_out {
                    let n = dst.len().min(slot.data.len());
                    dst[..n].copy_from_slice(&slot.data[..n]);
                    if n < dst.len() {
                        dst[n..].fill(0);
                    }
                    Ok(dst.len())
                } else {
                    Ok(slot.size as usize)
                }
            }
            TYPE_ENOSPC => Err(io::Error::new(
                io::ErrorKind::StorageFull,
                String::from_utf8_lossy(&slot.data).to_string(),
            )),
            _ => Err(io::Error::new(
                io::ErrorKind::Other,
                String::from_utf8_lossy(&slot.data).to_string(),
            )),
        }
    }

    fn shutdown(&self) {
        self.dead.store(true, Ordering::Release);
        if let Ok(w) = self.writer.lock() {
            let _ = w.shutdown(std::net::Shutdown::Both);
        }
    }
}

fn write_all_vectored(stream: &mut TcpStream, hdr: &[u8], data: &[u8]) -> io::Result<()> {
    let mut i0 = 0usize;
    let mut i1 = 0usize;
    let l0 = hdr.len();
    let l1 = data.len();
    while i0 < l0 {
        let bufs = [io::IoSlice::new(&hdr[i0..]), io::IoSlice::new(data)];
        let n = stream.write_vectored(&bufs)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "socket write zero"));
        }
        if i0 + n < l0 {
            i0 += n;
        } else {
            i1 = (i0 + n) - l0;
            i0 = l0;
        }
    }
    if i1 < l1 {
        stream.write_all(&data[i1..])?;
    }
    Ok(())
}

/// Multi-connection `TCP_NODELAY` Longhorn V1 `dataconn` client pool.
pub struct DataConnPool {
    addr: String,
    wires: Vec<Arc<WireConn>>,
    seq: AtomicU32,
    rr: AtomicUsize,
}

impl DataConnPool {
    pub fn connect(addr: &str, connections: usize) -> io::Result<Self> {
        let count = connections.max(1);
        let mut wires = Vec::with_capacity(count);
        for _ in 0..count {
            wires.push(WireConn::connect(addr, Duration::from_secs(5))?);
        }
        let pool = Self {
            addr: addr.to_string(),
            wires,
            seq: AtomicU32::new(1),
            rr: AtomicUsize::new(0),
        };
        pool.ping()?;
        Ok(pool)
    }

    pub fn addr(&self) -> &str {
        &self.addr
    }

    fn pick_wire(&self) -> &Arc<WireConn> {
        let idx = self.rr.fetch_add(1, Ordering::Relaxed) % self.wires.len();
        &self.wires[idx]
    }

    fn next_seq(&self) -> u32 {
        self.seq.fetch_add(1, Ordering::Relaxed)
    }

    pub fn ping(&self) -> io::Result<()> {
        let seq = self.next_seq();
        self.pick_wire()
            .roundtrip(seq, TYPE_PING, 0, 0, None, None)
            .map(|_| ())
    }

    pub fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let seq = self.next_seq();
        self.pick_wire().roundtrip(
            seq,
            TYPE_READ,
            offset as i64,
            buf.len() as u32,
            None,
            Some(buf),
        )
    }

    pub fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<usize> {
        let seq = self.next_seq();
        self.pick_wire().roundtrip(
            seq,
            TYPE_WRITE,
            offset as i64,
            buf.len() as u32,
            Some(buf),
            None,
        )
    }

    pub fn unmap_at(&self, length: u32, offset: u64) -> io::Result<usize> {
        let seq = self.next_seq();
        self.pick_wire()
            .roundtrip(seq, TYPE_UNMAP, offset as i64, length, None, None)
    }
}

impl Drop for DataConnPool {
    fn drop(&mut self) {
        for w in &self.wires {
            w.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn test_dataconn_pool_wire_protocol_parity() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let storage = Arc::new(Mutex::new(vec![0u8; 65536]));
        let storage_srv = Arc::clone(&storage);

        thread::spawn(move || {
            for incoming in listener.incoming().flatten() {
                let st = Arc::clone(&storage_srv);
                thread::spawn(move || {
                    let mut s = incoming;
                    let mut hdr = [0u8; HEADER_BYTES];
                    while s.read_exact(&mut hdr).is_ok() {
                        assert_eq!(u16::from_le_bytes([hdr[0], hdr[1]]), MAGIC_VERSION);
                        let seq = u32::from_le_bytes(hdr[2..6].try_into().unwrap());
                        let ty = u32::from_le_bytes(hdr[6..10].try_into().unwrap());
                        let off = u64::from_le_bytes(hdr[10..18].try_into().unwrap()) as usize;
                        let sz = u32::from_le_bytes(hdr[18..22].try_into().unwrap()) as usize;
                        let dlen = u32::from_le_bytes(hdr[22..26].try_into().unwrap()) as usize;
                        let mut data = vec![0u8; dlen];
                        if dlen > 0 {
                            s.read_exact(&mut data).unwrap();
                        }
                        let mut resp_data = Vec::new();
                        let mut resp_sz = 0u32;
                        match ty {
                            TYPE_PING => {}
                            TYPE_WRITE => {
                                st.lock().unwrap()[off..off + dlen].copy_from_slice(&data);
                                resp_sz = dlen as u32;
                            }
                            TYPE_READ => {
                                resp_data = st.lock().unwrap()[off..off + sz].to_vec();
                                resp_sz = sz as u32;
                            }
                            TYPE_UNMAP => {
                                st.lock().unwrap()[off..off + sz].fill(0);
                                resp_sz = sz as u32;
                            }
                            _ => unreachable!(),
                        }
                        let mut rh = [0u8; HEADER_BYTES];
                        rh[0..2].copy_from_slice(&MAGIC_VERSION.to_le_bytes());
                        rh[2..6].copy_from_slice(&seq.to_le_bytes());
                        rh[6..10].copy_from_slice(&TYPE_RESPONSE.to_le_bytes());
                        rh[10..18].copy_from_slice(&(off as u64).to_le_bytes());
                        rh[18..22].copy_from_slice(&resp_sz.to_le_bytes());
                        rh[22..26].copy_from_slice(&(resp_data.len() as u32).to_le_bytes());
                        if s.write_all(&rh).is_err() {
                            break;
                        }
                        if !resp_data.is_empty() && s.write_all(&resp_data).is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let pool = DataConnPool::connect(&addr, 4).unwrap();
        let pattern = vec![0x7Cu8; 8192];
        assert_eq!(pool.write_at(&pattern, 4096).unwrap(), 8192);

        let mut out = vec![0u8; 8192];
        assert_eq!(pool.read_at(&mut out, 4096).unwrap(), 8192);
        assert_eq!(out, pattern);

        assert_eq!(pool.unmap_at(4096, 4096).unwrap(), 4096);
        assert_eq!(pool.read_at(&mut out, 4096).unwrap(), 8192);
        assert!(out[..4096].iter().all(|&b| b == 0));
        assert!(out[4096..].iter().all(|&b| b == 0x7C));
    }
}
