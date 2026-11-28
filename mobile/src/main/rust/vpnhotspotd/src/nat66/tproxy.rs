use std::fmt::Display;
use std::io;
use std::net::{SocketAddrV6, TcpListener, UdpSocket};
use std::os::fd::{AsFd, AsRawFd};
use std::time::Instant;

use libc::{c_int, socklen_t, IPPROTO_TCP, SOL_SOCKET, TCP_INFO};
use nix::sys::socket::{setsockopt, sockopt};
use socket2::{Domain, SockAddr, SockRef, Socket, Type};
use tokio::net::TcpListener as TokioTcpListener;
use vpnhotspotd::shared::model::DAEMON_TPROXY_ADDRESS;

pub(crate) fn create_tcp_listener(mark: u32) -> io::Result<TcpListener> {
    let socket = Socket::new(Domain::IPV6, Type::STREAM, None)?;
    socket.set_reuse_address(true)?;
    socket.set_mark(mark)?;
    socket.set_only_v6(true)?;
    socket.set_ip_transparent_v6(true)?;
    socket.bind(&SockAddr::from(SocketAddrV6::new(
        DAEMON_TPROXY_ADDRESS,
        0,
        0,
        0,
    )))?;
    socket.listen(32)?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

/// Linux UAPI `SO_COOKIE`, which the pinned `libc` crate exports only for non-Android Linux. Every
/// Android ABI's `asm/socket.h` includes the generic definition. Kernels without the option fail
/// the read with `ENOPROTOOPT`.
/// Sources:
/// https://android.googlesource.com/platform/bionic/+/android-17.0.0_r1/libc/kernel/uapi/asm-generic/socket.h#70
/// https://android.googlesource.com/kernel/common/+/706f5cbcffa635b6b44e8b36102240b184df6fac/include/uapi/asm-generic/socket.h#96
const SO_COOKIE: c_int = 57;

/// Kernel socket identity. Unlike an fd number, a cookie is never reused while the kernel runs, so
/// an equal cookie proves an fd still names the socket it named when first read.
pub(super) fn socket_cookie(socket: &impl AsFd) -> io::Result<u64> {
    getsockopt(socket, SOL_SOCKET, SO_COOKIE).map(u64::from_ne_bytes)
}

/// Report details for a TCP listener whose accept failed with `EINVAL` and whose `SO_ACCEPTCONN`
/// read, passed as `listening`, did not return true. Linux `inet_csk_accept` returns `EINVAL` once
/// the socket has left `TCP_LISTEN`. Bionic's `accept4` dispatches to `netdClientAccept4`, which
/// can also fail one already-accepted connection with an fwmarkd error, so `EINVAL` alone does
/// not prove the listener closed. A probe that fails records its own error instead of replacing
/// the accept error. Reading `SO_ERROR` clears it, so call this only when the listener is about to
/// be released.
///
/// `tcpi_state` is the first byte of `struct tcp_info`, and Linux `do_tcp_getsockopt` copies
/// `min(optlen, sizeof(struct tcp_info))` bytes, so a one-byte read returns only the TCP state.
/// Sources:
/// https://android.googlesource.com/kernel/common/+/706f5cbcffa635b6b44e8b36102240b184df6fac/net/ipv4/inet_connection_sock.c#662
/// https://android.googlesource.com/kernel/common/+/706f5cbcffa635b6b44e8b36102240b184df6fac/net/ipv4/tcp.c#4389
/// https://android.googlesource.com/platform/system/netd/+/android-17.0.0_r1/client/NetdClient.cpp#127
pub(super) fn closed_listener_details(
    listener: &TokioTcpListener,
    listening: io::Result<bool>,
    created: Instant,
    created_cookie: &io::Result<u64>,
) -> [(&'static str, String); 7] {
    let socket = SockRef::from(listener);
    [
        ("so_acceptconn", describe(listening)),
        (
            "tcpi_state",
            describe(getsockopt(listener, IPPROTO_TCP, TCP_INFO).map(|[state]: [u8; 1]| state)),
        ),
        (
            "so_error",
            describe(socket.take_error().map(|pending| {
                pending.map_or_else(|| "0".to_owned(), |pending| pending.to_string())
            })),
        ),
        ("so_cookie", describe(socket_cookie(listener))),
        ("created_so_cookie", describe(created_cookie.as_ref())),
        ("local_address", describe(listener.local_addr())),
        ("age_ms", created.elapsed().as_millis().to_string()),
    ]
}

fn describe<T: Display, E: Display>(result: Result<T, E>) -> String {
    match result {
        Ok(value) => value.to_string(),
        Err(e) => format!("unavailable: {e}"),
    }
}

fn getsockopt<const N: usize>(
    socket: &impl AsFd,
    level: c_int,
    name: c_int,
) -> io::Result<[u8; N]> {
    let mut value = [0u8; N];
    let mut len = N as socklen_t;
    // SAFETY: the borrow keeps the fd open, and the kernel writes at most `len` bytes to `value`.
    let result = unsafe {
        libc::getsockopt(
            socket.as_fd().as_raw_fd(),
            level,
            name,
            value.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    if len as usize != N {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("getsockopt returned {len} of {N} bytes"),
        ));
    }
    Ok(value)
}

pub(crate) fn create_udp_listener(mark: u32) -> io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV6, Type::DGRAM, None)?;
    socket.set_reuse_address(true)?;
    socket.set_mark(mark)?;
    socket.set_only_v6(true)?;
    socket.set_ip_transparent_v6(true)?;
    setsockopt(&socket, sockopt::Ipv6OrigDstAddr, &true).map_err(io::Error::from)?;
    // TPROXY rules land on ::1 so listener ports are internal routing endpoints.
    socket.bind(&SockAddr::from(SocketAddrV6::new(
        DAEMON_TPROXY_ADDRESS,
        0,
        0,
        0,
    )))?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}
