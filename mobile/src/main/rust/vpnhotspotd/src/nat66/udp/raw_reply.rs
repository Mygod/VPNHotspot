use std::io::{self, IoSlice};
use std::mem::size_of;
use std::net::{Ipv6Addr, SocketAddrV6};
use std::os::fd::AsRawFd;

use libc::{c_int, c_void, socklen_t, IPPROTO_IPV6, IPV6_CHECKSUM};
use nix::errno::Errno;
use nix::sys::socket::{sendmsg, ControlMessage, MsgFlags, SockaddrIn6};
use socket2::{Domain, Protocol, SockAddr, SockFilter, Socket, Type};

use vpnhotspotd::shared::udp_wire::{kernel_checksum_udp_header, UDP_CHECKSUM_OFFSET};

/// Classic BPF `BPF_RET | BPF_K` with `k = 0`, which accepts zero bytes of every packet
/// (https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/include/uapi/linux/bpf_common.h#13).
/// The socket filter runs before a raw datagram is queued and turns a zero length into a drop
/// (https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/core/sock.c#522,
/// https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/core/filter.c#155),
/// so the send-only socket never holds received data. Unlike a connected peer, it needs neither a
/// route nor Bionic's connect hook, which makes a blocking fwmarkd request.
const DROP_ALL: [SockFilter; 1] = [SockFilter::new(0x06, 0, 0, 0)];

/// Send-only raw IPv6 UDP socket for downstream replies whose exact reply-source bind found the
/// port in use. It needs no port bind: the daemon writes the UDP header, `IPV6_PKTINFO` names the
/// non-local source, and the kernel fills the checksum, routes by the daemon reply mark, and
/// fragments oversized datagrams like a UDP socket.
pub(super) struct RawReplySocket(Socket);

impl RawReplySocket {
    pub(super) fn new(mark: u32) -> io::Result<Self> {
        let socket = Socket::new(Domain::IPV6, Type::RAW, Some(Protocol::UDP))?;
        socket.attach_filter(&DROP_ALL)?;
        socket.set_mark(mark)?;
        // Lets IPV6_PKTINFO name a non-local source
        // (https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/ipv6/datagram.c#826).
        socket.set_ip_transparent_v6(true)?;
        // An unbound raw socket gets a clone of every locally delivered UDP datagram, which the filter
        // would still have to checksum and drop. Bound to the always-local loopback address, it matches
        // only datagrams addressed to ::1 or to a multicast group
        // (https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/ipv6/raw.c#79).
        socket.bind(&SockAddr::from(SocketAddrV6::new(
            Ipv6Addr::LOCALHOST,
            0,
            0,
            0,
        )))?;
        socket.set_nonblocking(true)?;
        // Raw sockets receive from creation
        // (https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/ipv6/af_inet6.c#256),
        // so discard copies queued before the filter. Without IPV6_CHECKSUM those copies were marked
        // checksum-verified on arrival, so EAGAIN here means empty rather than a dropped bad checksum.
        loop {
            match socket.recv(&mut []) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        let offset = UDP_CHECKSUM_OFFSET as c_int;
        // SAFETY: the option value points to one live c_int for the duration of the call.
        if unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                IPPROTO_IPV6,
                IPV6_CHECKSUM,
                &offset as *const c_int as *const c_void,
                size_of::<c_int>() as socklen_t,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(socket))
    }

    pub(super) fn send(
        &self,
        source: SocketAddrV6,
        target: SocketAddrV6,
        payload: &[u8],
    ) -> io::Result<()> {
        let header = kernel_checksum_udp_header(source.port(), target.port(), payload.len())?;
        let iov = [IoSlice::new(&header), IoSlice::new(payload)];
        let packet_info = libc::in6_pktinfo {
            ipi6_addr: libc::in6_addr {
                s6_addr: source.ip().octets(),
            },
            ipi6_ifindex: 0,
        };
        let control = [ControlMessage::Ipv6PacketInfo(&packet_info)];
        // A raw IPv6 sin6_port selects the next header; zero keeps the socket's IPPROTO_UDP
        // (https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/ipv6/raw.c#789).
        let target = SockaddrIn6::from(SocketAddrV6::new(
            *target.ip(),
            0,
            target.flowinfo(),
            target.scope_id(),
        ));
        loop {
            match sendmsg(
                self.0.as_raw_fd(),
                &iov,
                &control,
                MsgFlags::MSG_DONTWAIT,
                Some(&target),
            ) {
                Ok(written) if written == header.len() + payload.len() => return Ok(()),
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "short raw udp reply write",
                    ))
                }
                Err(Errno::EINTR) => {}
                // Overload drops this datagram. A raw send passes no transport header, so a full send
                // budget, which every raw-reply flow shares, fails with ENOBUFS rather than EAGAIN
                // (https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/ipv6/ip6_output.c#1696),
                // and a transmit-queue drop also returns ENOBUFS
                // (https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/ipv6/ip6_output.c#1989),
                // where a UDP socket reports success
                // (https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/ipv6/udp.c#1301).
                Err(Errno::ENOBUFS) => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
    }
}
