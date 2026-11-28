//! Errors that end a daemon listener loop instead of being retried.
//!
//! Tokio clears socket readiness only when an operation returns `WouldBlock`. A listener stays
//! readable while a connection or datagram is queued, and a closed TCP socket keeps polling
//! `EPOLLHUP`, so an error that leaves the queued work in place repeats at once. Retrying such an
//! error spins one core until the condition clears, which descriptor or memory exhaustion makes
//! worse and a policy denial never clears. These loops report it once and end instead.

use std::io;

/// How a TCP accept loop handles an `accept4` failure.
///
/// Linux `__sys_accept4_file` and `do_accept` allocate the descriptor (`EMFILE`), the socket inode
/// (`ENFILE`), and the file (`ENFILE` or `ENOMEM`), then run the LSM `socket_accept` hook (`EACCES`
/// or `EPERM`), all before `inet_csk_accept` dequeues the connection. Each leaves the connection
/// queued. A failure after the dequeue, such as `getname` returning `ECONNABORTED`, frees the
/// connection. `ENOBUFS` is not on this path, so it is not classified here.
/// Sources:
/// https://android.googlesource.com/kernel/common/+/706f5cbcffa635b6b44e8b36102240b184df6fac/net/socket.c#1917
/// https://android.googlesource.com/kernel/common/+/706f5cbcffa635b6b44e8b36102240b184df6fac/net/socket.c#1977
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AcceptError {
    /// `EINTR`, or `ECONNABORTED` for a connection already dequeued: retry without a report.
    Transient,
    /// `EINVAL`, which Linux `inet_csk_accept` returns once the socket has left `TCP_LISTEN`.
    /// Bionic's `accept4` also dispatches to `netdClientAccept4`, which can fail one dequeued
    /// connection with an fwmarkd error, so `EINVAL` ends the loop only if `SO_ACCEPTCONN` does not
    /// read true.
    NotListening,
    /// Descriptor or memory exhaustion, or an LSM denial, that fails before the dequeue. `EMFILE`
    /// is per process, so it can end every daemon listener at once. The same errno from fwmarkd
    /// after a dequeue is also treated as terminal, because it reports the same exhaustion or
    /// denial.
    Persistent,
    /// Anything else: report and keep accepting.
    Unexpected,
}

impl AcceptError {
    pub fn classify(error: &io::Error) -> Self {
        match error.raw_os_error() {
            Some(libc::EINTR | libc::ECONNABORTED) => Self::Transient,
            Some(libc::EINVAL) => Self::NotListening,
            Some(libc::EMFILE | libc::ENFILE | libc::ENOMEM | libc::EACCES | libc::EPERM) => {
                Self::Persistent
            }
            _ => Self::Unexpected,
        }
    }

    /// Whether the loop ends after reporting. `listening` is the listener's `SO_ACCEPTCONN` read.
    pub fn ends_loop(self, listening: &io::Result<bool>) -> bool {
        match self {
            Self::Persistent => true,
            Self::NotListening => !matches!(listening, Ok(true)),
            Self::Transient | Self::Unexpected => false,
        }
    }
}

/// Whether a UDP listener receive error ends its loop. The LSM `socket_recvmsg` hook runs in
/// `sock_recvmsg` before the protocol receive, so an `EACCES` or `EPERM` denial leaves the datagram
/// queued. Every other UDP receive error either dequeues its datagram or returns a pending
/// `SO_ERROR` that the read clears.
/// Source:
/// https://android.googlesource.com/kernel/common/+/706f5cbcffa635b6b44e8b36102240b184df6fac/net/socket.c#1070
pub fn is_persistent_receive_error(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::EACCES | libc::EPERM))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn errno(value: i32) -> io::Error {
        io::Error::from_raw_os_error(value)
    }

    #[test]
    fn accept_errors_are_classified_by_errno() {
        for (value, expected) in [
            (libc::EINTR, AcceptError::Transient),
            (libc::ECONNABORTED, AcceptError::Transient),
            (libc::EINVAL, AcceptError::NotListening),
            (libc::EMFILE, AcceptError::Persistent),
            (libc::ENFILE, AcceptError::Persistent),
            (libc::ENOMEM, AcceptError::Persistent),
            (libc::EACCES, AcceptError::Persistent),
            (libc::EPERM, AcceptError::Persistent),
            (libc::ENOBUFS, AcceptError::Unexpected),
            (libc::EPROTO, AcceptError::Unexpected),
        ] {
            assert_eq!(
                AcceptError::classify(&errno(value)),
                expected,
                "errno {value}"
            );
        }
        assert_eq!(
            AcceptError::classify(&io::Error::other("no errno")),
            AcceptError::Unexpected
        );
    }

    #[test]
    fn einval_ends_the_loop_unless_the_socket_still_listens() {
        assert!(!AcceptError::NotListening.ends_loop(&Ok(true)));
        assert!(AcceptError::NotListening.ends_loop(&Ok(false)));
        assert!(AcceptError::NotListening.ends_loop(&Err(errno(libc::EBADF))));
        assert!(AcceptError::Persistent.ends_loop(&Ok(true)));
        assert!(!AcceptError::Unexpected.ends_loop(&Ok(false)));
        assert!(!AcceptError::Transient.ends_loop(&Ok(false)));
    }

    #[test]
    fn only_lsm_denials_persist_on_udp_receive() {
        assert!(is_persistent_receive_error(&errno(libc::EACCES)));
        assert!(is_persistent_receive_error(&errno(libc::EPERM)));
        for value in [
            libc::ECONNABORTED,
            libc::ENOMEM,
            libc::EINVAL,
            libc::ENOBUFS,
        ] {
            assert!(!is_persistent_receive_error(&errno(value)), "errno {value}");
        }
    }
}
