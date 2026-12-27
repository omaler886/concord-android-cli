// SPDX-License-Identifier: GPL-3.0-or-later
//! Native socket counters for a dedicated TCP relay. The duplicate is held
//! only by its Registration, never by the asynchronous learning queue.
use socket2::{SockRef, Socket};
pub struct TcpCounters(Socket);

impl TcpCounters {
    pub fn capture(stream: &tokio::net::TcpStream) -> Option<Self> {
        SockRef::from(stream).try_clone().ok().map(Self)
    }
    /// One read per dedicated socket. No shared tunnel can be attributed to a single stream.
    pub fn window(self) -> Option<(u64, u64)> {
        let (sent, retrans, threshold) = read(&self.0)?;
        (sent >= threshold).then_some((sent, retrans))
    }
}

#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
fn read(socket: &Socket) -> Option<(u64, u64, u64)> {
    use std::os::fd::AsRawFd;
    #[cfg(target_os = "macos")]
    let option = libc::TCP_CONNECTION_INFO;
    #[cfg(not(target_os = "macos"))]
    let option = libc::TCP_INFO;
    let mut buffer = [0u8; 256];
    let mut len = buffer.len() as libc::socklen_t;
    // SAFETY: the descriptor stays owned for the call, and len names writable bytes.
    let rc = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_TCP,
            option,
            buffer.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return None;
    }
    let buf = buffer.get(..len as usize)?;
    #[cfg(not(target_os = "macos"))]
    {
        // Linux UAPI struct tcp_info (also bionic). Older kernels end before segs_out.
        let u32_at = |at: usize| {
            Some(u64::from(u32::from_ne_bytes(
                buf.get(at..at + 4)?.try_into().ok()?,
            )))
        };
        Some((u32_at(136)?, u32_at(100)?, 64))
    }
    #[cfg(target_os = "macos")]
    {
        // XNU tcp_connection_info, LP64 layout.
        let u64_at = |at: usize| Some(u64::from_ne_bytes(buf.get(at..at + 8)?.try_into().ok()?));
        let packets = u64_at(56)?;
        if packets > 0 {
            Some((packets, u64_at(104)?, 64))
        } else {
            Some((u64_at(64)?, u64_at(72)?, 65536))
        }
    }
}

#[cfg(windows)]
fn read(socket: &Socket) -> Option<(u64, u64, u64)> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::WSAIoctl;
    let version = 0u32;
    let mut buf = [0u8; 88];
    let mut len = 0;
    // SAFETY: synchronous SIO_TCP_INFO with the input version and TCP_INFO_v0 buffers alive.
    let rc = unsafe {
        WSAIoctl(
            socket.as_raw_socket() as usize,
            0xd8000027,
            std::ptr::from_ref(&version).cast(),
            4,
            buf.as_mut_ptr().cast(),
            88,
            &mut len,
            std::ptr::null_mut(),
            None,
        )
    };
    if rc != 0 || len < 88 {
        return None;
    }
    Some((
        u64::from_ne_bytes(buf[48..56].try_into().ok()?),
        u32::from_ne_bytes(buf[68..72].try_into().ok()?) as u64,
        65536,
    ))
}
#[cfg(not(any(
    windows,
    target_os = "linux",
    target_os = "android",
    target_os = "macos"
)))]
fn read(_: &Socket) -> Option<(u64, u64, u64)> {
    None
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "real loopback socket to read kernel counters in this test"
    )]
    async fn dedicated_socket_reports_a_window_only_after_the_floor() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut tx = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut rx, _) = listener.accept().await.unwrap();
        assert!(TcpCounters::capture(&tx).unwrap().window().is_none());
        tx.set_nodelay(true).unwrap();
        let tap = TcpCounters::capture(&tx).unwrap();
        for _ in 0..96 {
            tx.write_all(&[1; 1024]).await.unwrap();
            rx.read_exact(&mut [0; 1024]).await.unwrap();
        }
        assert!(tap.window().unwrap().0 >= 64);
    }
}
