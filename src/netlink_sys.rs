//! The one unsafe corner of the network code: a blocking `NETLINK_ROUTE` dump. Parsing of
//! what comes back is safe code in `net/netlink.rs`. Kept out of `sys.rs` so each unsafe
//! file stays small and reviewable.
#![allow(unsafe_code)]

use crate::net::netlink::{build_request, scan_datagram, DumpKind, Scan, MAX_BYTES};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

/// Receive buffer; a larger datagram is reported, never silently truncated.
const RECV_BUF: usize = 64 * 1024;

/// Dumps all links or all addresses as raw netlink messages (concatenated datagrams).
/// Needs no privileges on Android/Termux. Gives up after 1 s of silence.
pub fn netlink_dump(kind: DumpKind) -> io::Result<Vec<u8>> {
    // SAFETY: plain socket(2); the result is checked and immediately owned by `OwnedFd`.
    let fd = unsafe {
        let raw = libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            libc::NETLINK_ROUTE,
        );
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        OwnedFd::from_raw_fd(raw)
    };
    let tv = libc::timeval {
        tv_sec: 1,
        tv_usec: 0,
    };
    // SAFETY: `tv` outlives the call and the length passed is its exact size.
    let rc = unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            std::ptr::from_ref(&tv).cast(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    let req = build_request(kind);
    // SAFETY: `req` is a live buffer of `req.len()` bytes.
    let sent = unsafe { libc::send(fd.as_raw_fd(), req.as_ptr().cast(), req.len(), 0) };
    if sent != req.len() as isize {
        return Err(io::Error::last_os_error());
    }
    recv_dump(fd.as_raw_fd())
}

/// Reads datagrams until `NLMSG_DONE`, a kernel error, the receive timeout, or `MAX_BYTES`
/// (then returns what it has). Works on any datagram socket so tests can use a socketpair.
pub(crate) fn recv_dump(fd: RawFd) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; RECV_BUF];
    loop {
        // SAFETY: `buf` is a live, writable buffer of `buf.len()` bytes.
        let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), libc::MSG_TRUNC) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        let n = n as usize;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if n > buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "netlink datagram too large",
            ));
        }
        let datagram = &buf[..n];
        match scan_datagram(datagram) {
            Scan::Error(errno) => return Err(io::Error::from_raw_os_error(errno)),
            Scan::Done => {
                out.extend_from_slice(datagram);
                return Ok(out);
            }
            Scan::More => out.extend_from_slice(datagram),
        }
        if out.len() >= MAX_BYTES {
            return Ok(out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::netlink::{parse_links, split_capture};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixDatagram;
    use std::time::Duration;

    const LINKS: &[u8] = include_bytes!("../tests/fixtures/rtm_getlink.bin");

    fn pair() -> (UnixDatagram, UnixDatagram) {
        let (a, b) = UnixDatagram::pair().unwrap();
        b.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        (a, b)
    }

    #[test]
    fn multi_datagram_dump_is_fully_read() {
        let (tx, rx) = pair();
        let parts = split_capture(LINKS);
        assert!(parts.len() >= 3, "fixture must span several datagrams");
        for p in &parts {
            tx.send(p).unwrap();
        }
        let got = recv_dump(rx.as_raw_fd()).unwrap();
        assert_eq!(got, parts.concat());
        assert!(parse_links(&got).len() >= 30);
    }

    #[test]
    fn dump_stops_at_nlmsg_done_without_waiting_for_the_timeout() {
        let (tx, rx) = pair();
        let parts = split_capture(LINKS);
        tx.send(parts[0]).unwrap();
        tx.send(parts.last().unwrap()).unwrap(); // contains NLMSG_DONE
        tx.send(parts[1]).unwrap(); // must not be consumed
        let t = std::time::Instant::now();
        let got = recv_dump(rx.as_raw_fd()).unwrap();
        assert!(t.elapsed() < Duration::from_secs(1));
        assert_eq!(got, [parts[0], parts.last().unwrap()].concat());
    }

    #[test]
    fn dump_stops_at_message_cap() {
        let (tx, rx) = pair();
        let sender = std::thread::spawn(move || {
            let chunk = [0u8; 8192]; // never an NLMSG_DONE
            while tx.send(&chunk).is_ok() {}
        });
        let got = recv_dump(rx.as_raw_fd()).unwrap();
        drop(rx); // unblocks and ends the sender
        sender.join().unwrap();
        assert!(
            got.len() >= MAX_BYTES && got.len() < MAX_BYTES + RECV_BUF,
            "{}",
            got.len()
        );
    }

    #[test]
    fn kernel_error_message_becomes_io_error() {
        let (tx, rx) = pair();
        let mut m = 20u32.to_ne_bytes().to_vec(); // header + errno
        m.extend(2u16.to_ne_bytes()); // NLMSG_ERROR
        m.extend([0u8; 10]);
        m.extend((-1i32).to_ne_bytes()); // EPERM
        tx.send(&m).unwrap();
        let e = recv_dump(rx.as_raw_fd()).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(1));
    }

    #[test]
    fn silent_peer_times_out_instead_of_hanging() {
        let (_tx, rx) = pair();
        rx.set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let e = recv_dump(rx.as_raw_fd()).unwrap_err();
        assert!(matches!(
            e.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ));
    }

    #[test]
    fn datagram_larger_than_buffer_is_an_error_not_silent_truncation() {
        let (tx, rx) = pair();
        tx.send(&vec![0u8; RECV_BUF + 1]).unwrap();
        let e = recv_dump(rx.as_raw_fd()).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn live_links_dump_includes_loopback() {
        // Real AF_NETLINK socket; any Linux host (and Termux) has `lo`.
        let buf = netlink_dump(DumpKind::Links).expect("netlink permitted");
        assert!(parse_links(&buf).iter().any(|l| l.name == "lo"));
    }

    #[test]
    fn live_addrs_dump_includes_loopback_address() {
        use crate::net::netlink::{link_names, parse_addrs};
        let names = link_names(&parse_links(&netlink_dump(DumpKind::Links).unwrap()));
        let addrs = parse_addrs(&netlink_dump(DumpKind::Addrs).unwrap(), &names);
        assert!(addrs.iter().any(|a| a.iface == "lo" && a.ip.is_loopback()));
    }
}
