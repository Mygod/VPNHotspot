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
emitted immediately. Daemon shutdown flushes pending summaries before the
control writer is closed, but nonfatal control-frame delivery is best-effort
during controller disconnect or idle shutdown. If an emitted nonfatal cannot be
written to the control socket, the daemon writes the report to stderr, which
falls back to logcat if the app-side stderr pipe is already closed. Terminal
error frames are not coalesced.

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

Cancellation is not an error by itself. If a call is cancelled and the failing
operation returns `Interrupted`, the call task should finish without sending a
terminal error. Background tasks tied to a stop token should exit quietly when
that token is cancelled. The DNS and NAT66 TCP accept loops also re-check their
stop token before reporting accept errors and retry transient active-listener
errors.

If cancellation exposes an unexpected cleanup or channel failure, report that
failure only when it affects daemon-owned state or indicates a broken invariant.

## TCP Accept Loops

The DNS and NAT66 per-MAC TCP accept loops classify accept errors the same way:

- after stop-token cancellation, any error is teardown and the loop exits
  quietly;
- `Interrupted` and `ConnectionAborted` are transient and retried without a
  report;
- `InvalidInput` (`EINVAL`) is terminal. Linux `inet_csk_accept` returns it once
  the socket has left `TCP_LISTEN`, for example after an external
  `SOCK_DESTROY`. A closed socket keeps polling `EPOLLHUP`, which Tokio reports
  as readable, so retrying would spin. The loop reports it once and exits. The
  NAT66 loop also requires `SO_ACCEPTCONN` not to read true, because bionic's
  `accept4` can fail one accepted connection with an fwmarkd error; a socket
  that still reads as listening gets a non-terminal report instead;
- other errors are reported and the loop keeps accepting.

Reports use `dns.tcp_accept` with the MAC, or `nat66.tcp_accept` with the
downstream, MAC, and listener port. A terminal `nat66.tcp_accept` report also
carries the listener-state diagnostics described in
[NAT66](nat66.md#tcp). After a terminal DNS error the MAC keeps its committed
capability, so its redirect targets a released port until the client leaves the
session or the session stops. After a terminal NAT66 error the session releases
the listener and withdraws its TPROXY rule, and the next replacement starts a
new listener.

## Best-Effort Cleanup

Best-effort cleanup should handle expected benign absence explicitly, for
example missing routes, missing rules, missing addresses, or already-closed
file descriptors. Other errors should be reported with context.

Do not hide cleanup errors with `let _ = ...`, `.ok()`, broad catches, or
stderr-only messages. If a cleanup operation is intentionally allowed to fail,
document the expected failure mode in code or in the owning doc.
