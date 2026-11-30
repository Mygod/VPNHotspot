# Errors And Reports

Daemon errors need enough structure for the Kotlin side to show useful
diagnostics, attach Crashlytics keys, and distinguish terminal call failures
from background nonfatal reports.

## Report Shape

Structured reports are built in
[`shared/protocol.rs`](../../mobile/src/main/rust/vpnhotspotd/src/shared/protocol.rs)
and sent by
[`report.rs`](../../mobile/src/main/rust/vpnhotspotd/src/report.rs). A report
contains:

- context string;
- message;
- optional errno;
- kind;
- Rust source file, line, and column from `track_caller`;
- daemon process ID;
- bounded key/value details.

Use context strings that name the owning subsystem and operation, such as
`routing.start`, `control.replace_session`, or `nat66.udp_connect`. Details
should include the concrete identifiers needed to debug the failing operation,
such as downstream interface, upstream interface, session ID, client, or
destination. Per-MAC admission and accounting failures should include the MAC,
downstream interface, protocol/source, and queue number or listener port when
that state exists.

## Terminal Call Errors

A terminal call error is sent as an error frame for the call ID. Kotlin converts
it into `DaemonException` and completes the matching one-shot reply or closes
the matching event channel.

Use terminal errors when the requested operation cannot be completed:

- malformed control frames or command payloads;
- duplicate active call ID;
- duplicate session for a downstream;
- missing session for replacement;
- downstream IPv4 discovery failure during session start;
- static-address replacement failure;
- Clean failure that prevents the command from completing.

Kotlin [`Routing`](../../mobile/src/main/java/be/mygod/vpnhotspot/net/Routing.kt) reports the multiple-downstream-IPv4 refusal like other terminal errors, but shows the user a localized message built from its `addresses` detail, matched by context `downstream.ipv4` and message `multiple downstream IPv4 addresses`.

When adding context to an `io::Error`, use the report extension helpers so the
first useful daemon context is preserved and not overwritten by generic wrapper
layers.

The `io::Result` helpers record the caller's source location, not their own, so
the report's Rust file/line names the call site that attached the context.

## Nonfatal Reports

A nonfatal report is sent independently of the terminal frame path. Kotlin logs
it and shows an app-visible warning. Nonfatal reports are appropriate when the
daemon preserves the broader requested operation but loses an optional behavior
or observes unexpected background state.

Representative examples:

- a per-MAC DNS or NAT66 listener/routing capability fails, and the daemon omits
  only that MAC/protocol capability;
- NAT66 ICMPv6 receives a packet without usable committed-client attribution and
  drops that packet while preserving the broader NAT66 session;
- IPv4 forwarding counter readout fails during a traffic-counter read, while
  daemon-owned DNS/NAT66 counters can still be returned;
- a background task or best-effort cleanup step fails without invalidating the
  command's main result.

Tie the report to a call ID when the failure belongs to a specific active call.
Use process-level nonfatal reports only for daemon-global background failures or
when no meaningful call owns the failure.

Nonfatal reports are coalesced before they are sent to Kotlin. The first report
for a category is emitted immediately. Further reports with the same context,
kind, errno, and Rust source file/line are suppressed for the current
one-second window; when the window closes, the daemon emits the last suppressed
report with `coalesced.suppressed_count` and `coalesced.window_ms` details. If
reports continue, subsequent windows keep emitting at most one summary per
second instead of reopening with another immediate report. If a category goes
quiet for a full window, the pending batch closes and the next report is again
emitted immediately.
Daemon shutdown flushes pending summaries before the control writer is closed.
A daemon that cannot take its [single-instance guard](lifecycle.md#single-instance-guard) exits through the same flush, so its `control.instance` report reaches the app before the connection closes.
Every exit then discards the controller's queued input until the controller closes its side, because releasing a socket with unread input resets the app's socket and could make it drop that report (see [Lifecycle](lifecycle.md#shutdown-and-clean)).
On a normal stop, Kotlin shuts down only its write side of the control connection and keeps reading until the daemon closes its side, so reports raised during teardown reach the app as nonfatal frames (see [Lifecycle](lifecycle.md#shutdown-and-clean)).
Delivery is best-effort only when the connection closed outright: the app process died, or Kotlin's reader failed on a malformed frame or a read error and closed it.
If an emitted nonfatal cannot be written to the control socket, the daemon writes the report to stderr.
Kotlin logs the daemon's stderr until the daemon exits, so this falls back to logcat only once the app process has died.
Terminal error frames are not coalesced.

Because the coalescing key includes the Rust source location, reports from one
shared helper that match in kind and errno are separated only by their context.
`run_ndc` in
[`routing/ndc.rs`](../../mobile/src/main/rust/vpnhotspotd/src/routing/ndc.rs)
therefore names the ndc subcommand in its context,
`routing.ndc.<cmd>.<verb>.spawn` or `routing.ndc.<cmd>.<verb>.status` (for
example `routing.ndc.nat.enable.status`), so failures of different ndc commands
do not coalesce together.

## Logs

`report::stdout!` and `report::stderr!` write to stdio, falling back to logcat
if the stdio pipe is already closed. Use logs for expected remote/network
outcomes and low-value runtime noise that should not surface as a structured
app warning.

Do not use stderr-only logging for unexpected daemon failures in networking,
resolver, routing, firewall, netlink, fd, process, or cleanup operations.
Unexpected background failures should become structured nonfatal reports.

## Cancellation

Cancellation is not an error by itself.
If a call is cancelled and the failing operation returns `Interrupted`, the call task should finish without sending a terminal error.
Background tasks tied to a stop token should exit quietly when that token is cancelled.
The DNS and NAT66 TCP accept loops also re-check their stop token before reporting accept errors and retry transient active-listener errors.

If cancellation exposes an unexpected cleanup or channel failure, report that
failure only when it affects daemon-owned state or indicates a broken invariant.

## TCP Accept Loops

Tokio clears socket readiness only when an operation returns `WouldBlock`.
A listener stays readable while a connection is queued, and a closed socket keeps polling `EPOLLHUP`, which Tokio reports as readable.
An error that leaves the queued connection in place therefore repeats at once, and retrying it spins one core.
The DNS and NAT66 per-MAC TCP accept loops share one classification in [`shared/listener_error.rs`](../../mobile/src/main/rust/vpnhotspotd/src/shared/listener_error.rs):

- after stop-token cancellation, any error is teardown and the loop exits quietly;
- `EINTR` and `ECONNABORTED` are transient and retried without a report.
  Linux returns `ECONNABORTED` only after it has dequeued and freed the connection;
- `EINVAL` is terminal when the socket has left `TCP_LISTEN`, which Linux `inet_csk_accept` reports with `EINVAL`, for example after an external `SOCK_DESTROY`.
  Bionic's `accept4` can also fail one accepted connection with an fwmarkd error, so `EINVAL` is terminal only when `SO_ACCEPTCONN` then does not read true.
  A socket that still reads as listening gets a non-terminal report;
- `EMFILE`, `ENFILE`, `ENOMEM`, `EACCES`, and `EPERM` are terminal.
  Linux fails descriptor, socket-inode, and file allocation, and the LSM `socket_accept` hook, before it dequeues the connection.
  These mean a descriptor leak, resource exhaustion, or a policy denial that retrying cannot fix, and spinning on them is worse than losing the listener.
  `EMFILE` is per process, so it can end every daemon TCP listener at once.
  The same errno from fwmarkd after a dequeue is treated the same way, because it reports the same condition.
  `ENOBUFS` is not an `accept4` error on this path, so it stays unclassified;
- other errors are reported and the loop keeps accepting.

A terminal error is reported once, and then the loop exits and closes the listener.
Reports use `dns.tcp_accept` with the MAC, or `nat66.tcp_accept` with the downstream, MAC, and listener port.
A terminal `nat66.tcp_accept` report also carries the listener-state diagnostics described in [NAT66](nat66.md#tcp).
The `dns.tcp_accept` report also carries the `SO_ACCEPTCONN` read as `so_acceptconn`.
After a terminal error the session releases the listener and withdraws its routing: the DNS redirect and direct-port guard, or the NAT66 TPROXY rule.
The next replacement then starts a new listener, and the other protocol's listener for that MAC is unaffected.
A replacement handled before that release treats the dead listener as absent and starts the new listener at once, and the release then has nothing left to do.
The exception is the session's last committed NAT66 listener.
Releasing it disables NAT66 for the session, and NAT66 stays off until the session restarts; client or config updates do not bring it back.
NAT66 is disabled the same way in three other cases:

- the process-wide NAT66 firewall base fails to install at session start, even with no clients;
- startup commits no NAT66 listener while clients are present;
- a replacement commits no NAT66 listener while clients are present.

A replacement that commits nothing because the last client left does not disable it.
In NAT mode the downstream then behaves as in System mode, and native IPv6 can bypass the VPN.
The reports of the failures that caused the disable are the user's signal; see [Disabled NAT66 In NAT Mode](nat66.md#disabled-nat66-in-nat-mode).

The DNS and NAT66 UDP listener loops end the same way on `EACCES` or `EPERM` from a receive.
The LSM `socket_recvmsg` hook runs before the protocol receive, so a denial leaves the datagram queued and readable.
Every other UDP receive error dequeues its datagram or returns a pending `SO_ERROR` that the read clears.
Those are reported and retried as before.
The reports are `dns.udp_recv` or `nat66.udp_recv`, with the MAC.
A terminal UDP error goes through the same release path as a terminal TCP error.

## Best-Effort Cleanup

Best-effort cleanup should handle expected benign absence explicitly, for
example missing routes, missing rules, missing addresses, or already-closed
file descriptors. Other errors should be reported with context.

Do not hide cleanup errors with `let _ = ...`, `.ok()`, broad catches, or
stderr-only messages. If a cleanup operation is intentionally allowed to fail,
document the expected failure mode in code or in the owning doc.
