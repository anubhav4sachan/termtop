//! Test double for `RawGpu`: scripted answers, and every call recorded in order.

use super::raw::{MappedBuf, RawGpu};
use super::*;
use std::io;
use std::os::fd::RawFd;
use std::sync::{Arc, Mutex};

pub const DEV_FD: RawFd = 100;
pub const READER_FD: RawFd = 101;
const ENOTTY: i32 = 25;

pub type Log = Arc<Mutex<Vec<String>>>;

pub struct Mock {
    pub log: Log,
    pub ddk: String,
    pub uk: (u16, u16),
    pub hwver: u32,
    pub buf_size: u32,
    pub props: Vec<u8>,
    pub open_errno: Option<i32>,
    pub readable: bool,
    /// Report a buffer index outside the mapping.
    pub bad_index: bool,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    next_idx: u32,
    ts: u64,
    data: Vec<u8>,
}

impl Mock {
    pub fn new() -> Mock {
        Mock {
            log: Arc::default(),
            ddk: "K:r32p1-00bet4(GPL)".into(),
            uk: (11, 31),
            hwver: 5,
            buf_size: 5120,
            props: include_bytes!("../../tests/fixtures/gpuprops.bin").to_vec(),
            open_errno: None,
            readable: true,
            bad_index: false,
            state: Mutex::default(),
        }
    }

    fn rec(&self, s: &str) {
        self.log.lock().unwrap().push(s.to_string());
    }
}

pub fn calls(log: &Log) -> Vec<String> {
    log.lock().unwrap().clone()
}

impl RawGpu for Mock {
    fn open(&self, _path: &str) -> io::Result<RawFd> {
        self.rec("open");
        match self.open_errno {
            Some(e) => Err(io::Error::from_raw_os_error(e)),
            None => Ok(DEV_FD),
        }
    }

    fn ioctl(&self, fd: RawFd, req: u64, arg: &mut [u8]) -> Result<i32, i32> {
        let mut st = self.state.lock().unwrap();
        match req {
            VERSION_CHECK => {
                self.rec("VERSION_CHECK");
                arg[0..2].copy_from_slice(&self.uk.0.to_le_bytes());
                arg[2..4].copy_from_slice(&self.uk.1.to_le_bytes());
                Ok(0)
            }
            SET_FLAGS => {
                self.rec("SET_FLAGS");
                Ok(0)
            }
            HWCNT_READER_SETUP => {
                self.rec("HWCNT_READER_SETUP");
                Ok(READER_FD)
            }
            READER_GET_HWVER if fd == READER_FD => {
                self.rec("GET_HWVER");
                arg.copy_from_slice(&self.hwver.to_le_bytes());
                Ok(0)
            }
            READER_GET_BUFFER_SIZE if fd == READER_FD => {
                self.rec("GET_BUFFER_SIZE");
                arg.copy_from_slice(&self.buf_size.to_le_bytes());
                Ok(0)
            }
            READER_DUMP if fd == READER_FD => {
                self.rec("DUMP");
                Ok(0)
            }
            READER_GET_BUFFER if fd == READER_FD => {
                self.rec("GET_BUFFER");
                st.ts += 1_000_000_000;
                arg[0..8].copy_from_slice(&st.ts.to_le_bytes());
                arg[8..12].copy_from_slice(&0u32.to_le_bytes());
                let idx = if self.bad_index { 9 } else { st.next_idx };
                arg[12..16].copy_from_slice(&idx.to_le_bytes());
                st.next_idx = (st.next_idx + 1) % 4;
                Ok(0)
            }
            READER_PUT_BUFFER if fd == READER_FD => {
                self.rec("PUT_BUFFER");
                Ok(0)
            }
            _ => Err(ENOTTY),
        }
    }

    fn ioctl_with_buf(
        &self,
        _fd: RawFd,
        req: u64,
        _arg: &mut [u8],
        buf: &mut [u8],
    ) -> Result<i32, i32> {
        match req {
            GET_DDK_VERSION => {
                self.rec("GET_DDK_VERSION");
                let n = self.ddk.len().min(buf.len().saturating_sub(1));
                buf[..n].copy_from_slice(&self.ddk.as_bytes()[..n]);
                buf[n] = 0;
                Ok(n as i32 + 1)
            }
            GET_GPUPROPS => {
                self.rec("GET_GPUPROPS");
                if buf.is_empty() {
                    return Ok(self.props.len() as i32);
                }
                let n = self.props.len().min(buf.len());
                buf[..n].copy_from_slice(&self.props[..n]);
                Ok(n as i32)
            }
            _ => Err(ENOTTY),
        }
    }

    fn mmap_ro(&self, _fd: RawFd, len: usize) -> io::Result<MappedBuf> {
        self.rec("mmap");
        self.state.lock().unwrap().data = vec![0; len];
        Ok(MappedBuf::new(1, len))
    }

    fn read_mapped(&self, map: &MappedBuf, offset: usize, dst: &mut [u8]) -> io::Result<()> {
        let st = self.state.lock().unwrap();
        let end = offset
            .checked_add(dst.len())
            .filter(|&e| e <= map.len())
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        dst.copy_from_slice(&st.data[offset..end]);
        Ok(())
    }

    fn munmap(&self, _map: MappedBuf) {
        self.rec("munmap");
    }

    fn poll_in(&self, _fd: RawFd, _timeout_ms: i32) -> io::Result<bool> {
        self.rec("poll");
        Ok(self.readable)
    }

    fn close(&self, fd: RawFd) {
        self.rec(if fd == DEV_FD {
            "close:dev"
        } else {
            "close:reader"
        });
    }
}
