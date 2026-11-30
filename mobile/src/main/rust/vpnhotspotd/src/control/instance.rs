//! Single-instance guard across daemon processes.
//!
//! A daemon that sets up routing while another daemon tears down the same state loses identical rules, routes, and
//! process-wide resources such as NFQUEUE `30000` to the other daemon's teardown. Kotlin starts a daemon only after
//! the previous one it launched exited, but it cannot see a daemon left running by an app process that died. Every
//! daemon therefore holds a listening abstract Unix socket named [`GUARD_NAME`] until it exits, and a daemon that finds
//! the name taken waits for the holder to exit before it builds any process-wide state. Daemons run as root in the
//! root network namespace, which owns the abstract socket namespace.
//!
//! The holder never accepts on its listener. A waiter's connect still succeeds at once: Linux `unix_stream_connect`
//! queues the connection on the listener, marks the waiter connected, and copies the listener's credentials for
//! `SO_PEERCRED`
//! ([android-4.9-q](https://android.googlesource.com/kernel/common/+/f9b8314c64640cd10c7b14ce9d2a11a0dc02a941/net/unix/af_unix.c#1393),
//! [android-mainline](https://android.googlesource.com/kernel/common/+/7bc51f7f363cfc872c01ec9c767ce7bb50effc8a/net/unix/af_unix.c#1774)).
//! When the holder's listener is released at its exit, `unix_release_sock` first removes the name and then releases
//! every queued connection as an embryo, which sets `ECONNRESET` and full shutdown on the waiter and wakes it
//! ([android-4.9-q](https://android.googlesource.com/kernel/common/+/f9b8314c64640cd10c7b14ce9d2a11a0dc02a941/net/unix/af_unix.c#520),
//! [android-mainline](https://android.googlesource.com/kernel/common/+/7bc51f7f363cfc872c01ec9c767ce7bb50effc8a/net/unix/af_unix.c#665)).
//! The waiter's read then fails with `ECONNRESET` and it binds the name itself. A clean EOF or data instead means the
//! holder accepted the connection, which a daemon never does.

use std::ffi::OsStr;
use std::io;
use std::mem;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream as StdUnixStream;

use libc::{EADDRINUSE, ECONNREFUSED};
use socket2::{Domain, SockAddr, Socket, Type};
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncReadExt, Interest, Ready};
use tokio::net::UnixStream;
use vpnhotspotd::shared::protocol::{
    daemon_error_report_with_details, IoErrorReportExt, IoResultReportExt,
};

use crate::report;

/// Fixed, so that a daemon finds the guard of one left running by an app process that died.
const GUARD_NAME: &str = "be.mygod.vpnhotspot.daemon";

/// Listen backlog of the guard listener, which bounds how many daemons can wait for the holder at once.
///
/// `-1` asks for the kernel maximum: Linux `__sys_listen` clamps any larger value to `net.core.somaxconn`
/// ([android-4.9-q](https://android.googlesource.com/kernel/common/+/f9b8314c64640cd10c7b14ce9d2a11a0dc02a941/net/socket.c#1433),
/// [android-mainline](https://android.googlesource.com/kernel/common/+/7bc51f7f363cfc872c01ec9c767ce7bb50effc8a/net/socket.c#1968)),
/// which is also what Rust's `UnixListener::bind` asks for on Linux. The listener never accepts, so each waiting
/// daemon keeps one backlog slot until the holder exits; Kotlin runs one daemon at a time, so normally a single daemon
/// waits, behind one left running by an app process that died. A waiter that finds the backlog full fails its
/// non-blocking connect with `EAGAIN`
/// ([android-4.9-q](https://android.googlesource.com/kernel/common/+/f9b8314c64640cd10c7b14ce9d2a11a0dc02a941/net/unix/af_unix.c#1302),
/// [android-mainline](https://android.googlesource.com/kernel/common/+/7bc51f7f363cfc872c01ec9c767ce7bb50effc8a/net/unix/af_unix.c#1696)),
/// and the daemon reports that and exits like any other guard failure.
const GUARD_BACKLOG: i32 = -1;

/// Waits until no other daemon holds the guard, then holds it until this process exits.
///
/// An error means the guard could not be held, for example because a non-root process owns the name, and the daemon
/// then exits: running without the guard would let the handoff race come back silently. The name is fixed, so any app
/// could bind it, but only one deliberately targeting this daemon would, and the report names its uid and pid.
pub(super) async fn acquire() -> io::Result<()> {
    let address = SockAddr::unix(OsStr::from_bytes(format!("\0{GUARD_NAME}").as_bytes()))
        .with_report_context("control.instance.address")?;
    let mut refused = false;
    loop {
        let listener = Socket::new(Domain::UNIX, Type::STREAM, None)
            .with_report_context("control.instance.socket")?;
        match listener.bind(&address) {
            Ok(()) => {
                listener
                    .listen(GUARD_BACKLOG)
                    .with_report_context("control.instance.listen")?;
                // Never closed: the kernel releases the name only at process exit, after the Tokio runtime dropped
                // every task and descriptor, such as the NFQUEUE binding, that the next daemon needs.
                mem::forget(listener);
                return Ok(());
            }
            Err(e) if e.raw_os_error() == Some(EADDRINUSE) => {}
            Err(e) => return Err(e.with_report_context("control.instance.bind")),
        }
        let waiter = Socket::new(Domain::UNIX, Type::STREAM, None)
            .with_report_context("control.instance.socket")?;
        waiter
            .set_nonblocking(true)
            .with_report_context("control.instance.socket")?;
        match waiter.connect(&address) {
            Ok(()) => refused = false,
            // The holder exited between bind and connect. Refused twice in a row, the name belongs to a socket that
            // is not listening.
            Err(e) if e.raw_os_error() == Some(ECONNREFUSED) && !refused => {
                refused = true;
                continue;
            }
            Err(e) => return Err(e.with_report_context("control.instance.connect")),
        }
        let mut waiter = UnixStream::from_std(StdUnixStream::from(waiter))
            .with_report_context("control.instance.socket")?;
        let holder = waiter
            .peer_cred()
            .with_report_context("control.instance.peer_cred")?;
        let details = [
            (
                "holder_pid",
                holder
                    .pid()
                    .map_or_else(|| "unknown".to_owned(), |pid| pid.to_string()),
            ),
            ("holder_uid", holder.uid().to_string()),
        ];
        if holder.uid() != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "guard name held by a non-root process",
            )
            .with_report_context_details("control.instance", details));
        }
        report::report(daemon_error_report_with_details(
            "control.instance.wait",
            "waiting for another vpnhotspotd to exit",
            "ResourceBusy",
            details.clone(),
        ));
        match waiter.read(&mut [0]).await {
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {}
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "guard holder accepted the connection",
                )
                .with_report_context_details("control.instance.wait", details))
            }
            Err(e) => return Err(e.with_report_context_details("control.instance.wait", details)),
        }
    }
}

/// Resolves once the controller has shut down its side of the control connection or gone away, without reading the
/// commands queued on it, so that a daemon waiting in [`acquire`] can exit like on a controller EOF.
///
/// Linux reports `EPOLLRDHUP` with `EPOLLIN` once the peer shut down its sending side, which is how Kotlin stops a
/// daemon, and adds `EPOLLHUP` once the peer closed, which includes its process dying (`unix_release_sock` above)
/// ([android-4.9-q unix_shutdown](https://android.googlesource.com/kernel/common/+/f9b8314c64640cd10c7b14ce9d2a11a0dc02a941/net/unix/af_unix.c#2571),
/// [poll](https://android.googlesource.com/kernel/common/+/f9b8314c64640cd10c7b14ce9d2a11a0dc02a941/net/unix/af_unix.c#2656);
/// [android-mainline unix_shutdown](https://android.googlesource.com/kernel/common/+/7bc51f7f363cfc872c01ec9c767ce7bb50effc8a/net/unix/af_unix.c#3225),
/// [poll](https://android.googlesource.com/kernel/common/+/7bc51f7f363cfc872c01ec9c767ce7bb50effc8a/net/unix/af_unix.c#3371)).
/// Mio counts either as read-closed. A duplicate of the descriptor gets its own epoll registration, and shares the
/// non-blocking open file description, so clearing its readiness after each command that arrives leaves the control
/// loop's registration untouched, and the next wait ends only on a new edge.
pub(super) async fn controller_closed(controller: &UnixStream) -> io::Result<()> {
    // The control loop's own registration already holds this fd number, so epoll needs a different one.
    let duplicate = controller
        .as_fd()
        .try_clone_to_owned()
        .with_report_context("control.instance.controller")?;
    // SAFETY: the AsyncFd owns the duplicate, so it stays open and unchanged until the registration drops.
    let controller = match unsafe { AsyncFd::register_with_interest(duplicate, Interest::READABLE) }
    {
        Ok(controller) => controller,
        Err(e) => return Err(io::Error::from(e).with_report_context("control.instance.controller")),
    };
    loop {
        let mut ready = controller
            .readable()
            .await
            .with_report_context("control.instance.controller")?;
        if ready.ready().is_read_closed() {
            return Ok(());
        }
        ready.clear_ready_matching(Ready::READABLE);
    }
}
