# Lifecycle

`vpnhotspotd` is started lazily by
[`DaemonController`](../../mobile/src/main/java/be/mygod/vpnhotspot/root/daemon/DaemonController.kt)
when the app sends the first daemon command. The daemon stays alive only while
the controller has active calls. When the last call is closed, Kotlin closes the
control connection; the Rust control loop then stops all daemon-owned runtime
state and exits.

## Process Startup

Kotlin locates the native `vpnhotspotd` library in the APK and runs it through
Android's linker from a root command. It creates:

- an abstract Unix-domain server socket name for the control channel;
- stdout and stderr pipes that are drained into Timber;
- one root command invocation that starts the daemon with the socket name.

The root command returns the daemon's pid without waiting for it, so the pid stays usable after the root process closes.
Once Kotlin has submitted that command, cancelling its caller does not cancel it.
librootkotlinx receives the command with the pipe write ends on a Binder thread and runs it later on the root process's main looper ([`RootCommandService`](https://github.com/Mygod/librootkotlinx/blob/v2.0.0-beta02/lib/src/main/java/be/mygod/librootkotlinx/impl/RootCommandService.kt#L29-L33), [`launchCancellable`](https://github.com/Mygod/librootkotlinx/blob/v2.0.0-beta02/lib/src/main/java/be/mygod/librootkotlinx/impl/RootCommandService.kt#L67-L78)).
A remote cancel that arrives before then would skip the command, which closes those write ends only when it runs, so the pipes would stay open until the root process garbage-collected them or exited, and every later daemon start would wait on them.
So Kotlin always lets the launch finish and installs its kill policy, and the caller's cancellation takes effect at the next suspension point, such as the accept.
That path stops the launched daemon like any other failed start: the controller socket closes, the daemon fails to connect or reads EOF and exits, and the kill policy covers a daemon that does not.
Before creating any of these, Kotlin waits for the daemon it launched before to exit.
Otherwise the new daemon could set up the same rules, routes, NFQUEUE binding, and netd forwarding request that the old one is still tearing down, and the old teardown would remove the new state.
A daemon has exited once both of its stdio pipes reach EOF.
Its child processes (`iptables-restore`, `ip6tables-restore`, `ndc`, and `dumpsys`) get their own pipes or `/dev/null` for stdout and stderr, so nothing else holds the pipes.
Kotlin waits outside its controller lock, so the old daemon's remaining output is still processed during the wait.
The wait has no timeout: cancelling the caller is the only way out, and a daemon that does not exit is handled by the kill policy under [Shutdown And Clean](#shutdown-and-clean).

The Rust entry point accepts exactly one argument: that socket name.
It connects back to the abstract Unix socket, splits the stream, starts a writer task for outbound frames, initializes the nonfatal reporter, leads a new [process group](#process-group), takes the [single-instance guard](#single-instance-guard), and builds process-wide bookkeeping:

- one NAT66 ICMP dispatcher shared by NAT66 sessions and bound to the
  app-owned NFQUEUE number `30000`;
- one NAT66 UDP reply-socket registry shared by all MAC listeners and sessions,
  using the process's immutable daemon reply mark, including the raw reply
  fallback socket while any reply source needs it;
- a session map keyed by the start-session call ID;
- one process-wide upstream-interface aggregate for optional IPsec probes;
- one optional neighbour monitor;
- one process-wide flag for the NAT66 firewall base chains.

Each notification consumer owns a multicast-only rtnetlink connection and a
separate request connection where needed. Session routing retains its request
connection for the session lifetime; one-shot commands open their own.

When the kernel drops notifications because an event socket's receive buffer is
full, the receive fails with `ENOBUFS` and netlink-proto delivers a synthetic
`NLMSG_OVERRUN`. Consumers treat it as a change of unknown scope, because the lost
notifications are gone. The downstream IPv4 wait, the RA loop, and routing's
phone-address following already re-query on any event, and the neighbour
monitor sends a replacing snapshot (see below).

The daemon does not accept clients; its only listener is the single-instance guard below, which never accepts.
The app-side controller owns the listening socket and accepts only a peer whose Unix socket credentials have `uid=0`; non-root peers are closed and the controller keeps waiting, without a timeout.
The daemon connects to that single controller.

### Single-Instance Guard

Kotlin's wait covers only daemons that the same app process launched.
It cannot see a daemon left running by an app process that died, which keeps tearing down after its controller vanished.
[`control/instance.rs`](../../mobile/src/main/rust/vpnhotspotd/src/control/instance.rs) covers that case.

Every daemon holds a listening abstract Unix stream socket named `be.mygod.vpnhotspot.daemon` from startup until its process exits, and never accepts on it.
Daemons run as root in the root network namespace, which owns the abstract socket namespace they share.
The socket is never closed explicitly, so the kernel releases the name only when the process exits, after the NFQUEUE binding and every other descriptor are gone.
It is process state only: there is nothing for Clean to remove, and process death releases it.

A daemon that finds the name bound connects to it as a waiter after it connected to its controller, and before it builds process-wide state or reads a command.
Commands that Kotlin sends meanwhile stay queued on the control socket, and Kotlin's controller lock is not held during the wait.
The connection succeeds at once although the holder never accepts it: Linux queues it on the listener and copies the listener's credentials for `SO_PEERCRED` ([android-4.9-q](https://android.googlesource.com/kernel/common/+/f9b8314c64640cd10c7b14ce9d2a11a0dc02a941/net/unix/af_unix.c#1393), [android-mainline](https://android.googlesource.com/kernel/common/+/7bc51f7f363cfc872c01ec9c767ce7bb50effc8a/net/unix/af_unix.c#1774)).
When the holder exits, the kernel removes the name and then resets every queued connection ([android-4.9-q](https://android.googlesource.com/kernel/common/+/f9b8314c64640cd10c7b14ce9d2a11a0dc02a941/net/unix/af_unix.c#520), [android-mainline](https://android.googlesource.com/kernel/common/+/7bc51f7f363cfc872c01ec9c767ce7bb50effc8a/net/unix/af_unix.c#665)).
The waiter's read then fails with `ECONNRESET`, and it binds the name itself.
While waiting, the daemon sends a structured nonfatal report (`control.instance.wait`) with the holder's pid and uid from `SO_PEERCRED`.
The wait has no timeout, but it also ends when the controller goes away.
While waiting, the daemon watches its control connection for the read side closing without reading it, so the commands queued there stay untouched.
Linux reports `EPOLLRDHUP` once the controller shuts down its sending side, which is how Kotlin stops a daemon, and also `EPOLLHUP` once the controller's socket is closed, which includes the app process dying ([android-4.9-q `unix_shutdown`](https://android.googlesource.com/kernel/common/+/f9b8314c64640cd10c7b14ce9d2a11a0dc02a941/net/unix/af_unix.c#2571), [poll](https://android.googlesource.com/kernel/common/+/f9b8314c64640cd10c7b14ce9d2a11a0dc02a941/net/unix/af_unix.c#2656); [android-mainline `unix_shutdown`](https://android.googlesource.com/kernel/common/+/7bc51f7f363cfc872c01ec9c767ce7bb50effc8a/net/unix/af_unix.c#3225), [poll](https://android.googlesource.com/kernel/common/+/7bc51f7f363cfc872c01ec9c767ce7bb50effc8a/net/unix/af_unix.c#3371)).
The daemon watches a duplicate of the descriptor, which gets its own epoll registration, so it can clear the readiness that each arriving command raises without disturbing the control loop's registration.
When the read side closes, the daemon stops waiting and exits as on a controller EOF, before it has built any state or run any queued command.
So a holder that never exits keeps the new daemon only until Kotlin stops it or the app process dies.
If the watch itself cannot be set up, that is a guard failure.

If the guard cannot be taken, the daemon sends a structured nonfatal report (`control.instance`), closes its controller connection the same way as at normal shutdown, including the final drain described under [Shutdown And Clean](#shutdown-and-clean), so that the report reaches the app first, and exits without building any state or running a command.
Running without the guard would let the handoff race come back silently.
The name is fixed, so any app could bind it, but only an app deliberately targeting this daemon would, and the report's `holder_uid` and `holder_pid` details name it.
The guard fails when:

- the holder is not uid 0, so it is not a daemon and might never exit;
- the holder accepts the connection, which shows up as a clean EOF or data instead of `ECONNRESET`;
- the name is bound by a socket that refuses connections twice in a row, which is not a listener; a single refusal is the holder exiting between the waiter's bind and connect, so the waiter binds again;
- the listener's backlog is full, so the non-blocking connect fails with `EAGAIN` ([android-4.9-q](https://android.googlesource.com/kernel/common/+/f9b8314c64640cd10c7b14ce9d2a11a0dc02a941/net/unix/af_unix.c#1302), [android-mainline](https://android.googlesource.com/kernel/common/+/7bc51f7f363cfc872c01ec9c767ce7bb50effc8a/net/unix/af_unix.c#1696));
- creating, binding, listening on, or connecting the socket fails otherwise.

The listener asks for the kernel's maximum backlog with `-1`, which Linux `__sys_listen` clamps to `net.core.somaxconn` ([android-4.9-q](https://android.googlesource.com/kernel/common/+/f9b8314c64640cd10c7b14ce9d2a11a0dc02a941/net/socket.c#1433), [android-mainline](https://android.googlesource.com/kernel/common/+/7bc51f7f363cfc872c01ec9c767ce7bb50effc8a/net/socket.c#1968)), as Rust's `UnixListener::bind` does on Linux.
The backlog bounds how many daemons can wait at once: each waiter keeps one slot until the holder exits.
Kotlin runs one daemon at a time, so normally a single daemon waits, behind one left running by an app process that died.

### Process Group

Right after it initializes the nonfatal reporter, before it can start any child process, the daemon calls `setpgid(0, 0)` and so leads a new process group whose ID is its pid.
Kotlin's kill policy signals that whole group, so a child stuck in teardown, such as `iptables-restore -w` waiting for the xtables lock or `ndc` waiting for netd, dies with the daemon.
Otherwise the child would survive as an orphan that holds neither the daemon's stdio pipes nor the guard, and could still apply its old rule deletion or `ndc ipfwd disable` after the next daemon or Clean started.

The children stay in the group:

- Tokio's `Command` wraps Rust's, which sets a process group only when asked, and the daemon never asks;
- the AOSP sources of `iptables-restore` and `ip6tables-restore` (`external/iptables` at android-10.0.0_r1 and android-17.0.0_r1), `ndc` (`system/netd` `server/ndc.cpp`), and `dumpsys` (`frameworks/native` `cmds/dumpsys`, both at android-17.0.0_r1) call neither `setsid` nor `setpgid`.

Every member of the group dies from `SIGTERM`.
ART blocks only `SIGPIPE`, `SIGQUIT`, and `SIGUSR1` in the root process ([android-10.0.0_r1](https://android.googlesource.com/platform/art/+/android-10.0.0_r1/runtime/runtime.cc#2024), [android-17.0.0_r1](https://android.googlesource.com/platform/art/+/android-17.0.0_r1/runtime/runtime.cc#2684)), the daemon inherits that mask, and Rust's `Command` keeps it for children and resets only `SIGPIPE` to its default.
Neither the daemon nor its children change how `SIGTERM` is handled: `iptables` and `dumpsys` set only `SIGPIPE` to ignored ([iptables](https://android.googlesource.com/platform/external/iptables/+/android-17.0.0_r1/iptables/iptables-standalone.c#49), [dumpsys](https://android.googlesource.com/platform/frameworks/native/+/android-17.0.0_r1/cmds/dumpsys/main.cpp#32)), and `ndc` sets nothing.
A child that ignored `SIGTERM` would outlive a daemon that `SIGTERM` ended, because the daemon's exit ends the kill policy before its `SIGKILL` step.

The root command signals `-pid` only after the `/proc/<pid>/cmdline` check has confirmed that `pid` is the live daemon.
Linux keeps a pid allocated while any process still uses it as a process group ID ([android-4.9-q](https://android.googlesource.com/kernel/common/+/f9b8314c64640cd10c7b14ce9d2a11a0dc02a941/kernel/pid.c#412), [android-mainline](https://android.googlesource.com/kernel/common/+/7bc51f7f363cfc872c01ec9c767ce7bb50effc8a/kernel/pid.c#415)), so group `pid` can then only be the daemon's own.

The group is process state only: it disappears with its last member, so normal stop, Clean, and process death have nothing to undo.
AOSP lets every SELinux domain call `setpgid` on itself ([android-10.0.0_r1](https://android.googlesource.com/platform/system/sepolicy/+/android-10.0.0_r1/public/domain.te#18), [android-17.0.0_r1](https://android.googlesource.com/platform/system/sepolicy/+/android-17.0.0_r1/private/domain.te#23)).
This has not been checked against the policy of each root solution, whose domain runs the daemon.
With `(0, 0)`, the kernel fails only for a session leader, with `EPERM` ([android-4.9-q](https://android.googlesource.com/kernel/common/+/f9b8314c64640cd10c7b14ce9d2a11a0dc02a941/kernel/sys.c#967), [android-mainline](https://android.googlesource.com/kernel/common/+/7bc51f7f363cfc872c01ec9c767ce7bb50effc8a/kernel/sys.c#1160)), and the daemon is not one, because Android's `ProcessBuilder` does not call `setsid`.
If the call fails anyway, the daemon sends a structured nonfatal report (`control.setpgid`) and runs on.
The group then does not exist, `kill(-pid)` fails with `ESRCH` ([android-4.9-q](https://android.googlesource.com/kernel/common/+/f9b8314c64640cd10c7b14ce9d2a11a0dc02a941/kernel/signal.c#1341), [android-mainline](https://android.googlesource.com/kernel/common/+/7bc51f7f363cfc872c01ec9c767ce7bb50effc8a/kernel/signal.c#1430)), and the root command signals the daemon's pid alone, as it did before the group existed.

Leaving the root process's group changes only which group-wide signals reach the daemon.
librootkotlinx sends none: it signals the root process by pid and ends it with `exitProcess`, so the daemon still outlives the root process.
Android's `killProcessGroup`, which ends an app's processes, signals the app's own process group and every group led by a process in the app's cgroup ([android-10.0.0_r1](https://android.googlesource.com/platform/system/core/+/android-10.0.0_r1/libprocessgroup/processgroup.cpp#277), [android-17.0.0_r1](https://android.googlesource.com/platform/system/core/+/android-17.0.0_r1/libprocessgroup/processgroup.cpp#491)).
A daemon in the app's cgroup is still ended that way.
A daemon outside that cgroup but in the app's process group, which happens only if the root shell stayed in that group, used to be ended with the app and now outlives it, so it tears down after it reads EOF like any other orphan.

## Calls

The control loop decodes one client envelope at a time and dispatches each
non-cancel command into a task tracked by call ID. `CancelCommand` is handled
before dispatch and cancels the active call's cancellation token.

There are two call shapes:

- one-shot calls return one reply or one terminal error;
- event-style calls keep the call ID active, deliver one or more event frames,
  and finish only when the controller cancels them, the daemon reports an error,
  the control connection closes, or the daemon sends a completion.

`StartSessionCommand` and `StartNeighbourMonitorCommand` are event calls.
`ReplaceSessionCommand`, `ReadTrafficCountersCommand`,
`ReplaceStaticAddressesCommand`, and `CleanRoutingCommand` are one-shot calls.

`StartSessionCommand` sends an event ACK after the session is established, then
keeps the call active as the session owner. The session event stream may later
carry optional daemon-to-routing requests, such as an IPsec forwarding-policy
update request. `StartNeighbourMonitorCommand` sends an initial
neighbour/topology snapshot and then streams updates. The protobuf schema still
describes the frames; "event-style call" only describes the controller lifetime
shape.

Call IDs are part of lifecycle ownership. A session is stored under the call ID
that started it. Closing that event call is the normal request to stop that
session.

In these docs, a session means the daemon-owned runtime for one downstream
interface named by `SessionConfig.downstream`. It bundles that interface's DNS
proxy listeners, optional NAT66 proxy state, and routing mutations. It is not a
client connection and it is not an upstream network.

## Session Startup

`StartSessionCommand` reserves a session slot before doing setup. The daemon
rejects a second active session for the same downstream interface. If an existing
session for that downstream has already been cancelled and is tearing down, the
new start waits for the old session to finish teardown and remove its daemon
slot, then retries insertion. If the new start is cancelled while waiting, it
exits without starting a session. If IPv6 NAT is requested, the process-wide
IPv6 NAT firewall base chains are attempted before the session runtime starts.
Failure there is reported as a structured nonfatal tied to the start call and
IPv6 NAT is disabled for that session start.

[`Session::start`](../../mobile/src/main/rust/vpnhotspotd/src/session.rs)
constructs the session in this order:

1. Open a temporary link/IPv4 event connection and the request connection that
   will ultimately belong to routing, then wait for a downstream IPv4 address.
   If the downstream holds more than one IPv4 address, the start fails at once with the terminal `downstream.ipv4` error listing them in its `addresses` detail, rather than guessing which address serves clients or waiting for one to go away.
2. Start the DNS runtime bound to that downstream IPv4 address. TCP and UDP
   listener setup is staged per MAC and protocol as independent best-effort
   capabilities.
3. Start NAT66 if requested. NAT66 TCP and UDP listener setup is staged per MAC
   and protocol; RA and ICMP setup remain session-level capabilities. The RA
   task owns separate IPv6-address event and request connections. Failures are
   reported as structured nonfatals tied to the start call. If the initial client
   set is empty, NAT66 is deferred with no interception. If clients are present
   and NAT66 produces no commit-ready TCP or UDP listener, the session continues
   with IPv6 NAT disabled.
4. Transfer the startup request connection into routing beside its applied
   mutation ledger and reconcile the staged DNS and NAT66 capabilities. Routing
   applies each mutation best effort and reports setup failures without rolling
   back unrelated successful mutations. When the config requests NAT66, routing
   first subscribes to IPv6-address notifications and dumps the phone's
   addresses for its
   [phone address returns](routing.md#nat66-phone-address-returns). Either
   failure is a structured nonfatal. A failed subscription leaves those returns
   out; a failed dump starts from an empty set that the next notification
   refills.
5. Publish only capabilities whose daemon resource and routing rule both
   committed. Staged per-MAC resources whose routing rules failed are cancelled
   before the ACK. If clients are present and routing commits no NAT66 TCP or
   UDP capability, NAT66 is stopped and the session is published with IPv6 NAT
   disabled.

Downstream IPv4 discovery is still required before a session can be established.
After that point, DNS, NAT66, and routing setup failures remove only the
affected MAC/protocol capability or mutation from the best-effort setup result.

After the session is installed, Rust publishes a session-control handle and sends an event ACK.
Read, replace, and stop operations enqueue commands through that handle; the start-session task owns the session runtime and processes those commands in order.
The same task also wakes when a DNS or NAT66 listener loop ends on a terminal error, and it releases that listener and reconciles routing in the same order as commands (see [DNS](dns.md) and [NAT66](nat66.md#tcp)).
When cancelled normally, it removes the control handle from the slot, drains already queued commands, stops the session runtimes, removes the session from daemon state, and releases any same-downstream start waiting behind that teardown.

After the ACK, the daemon updates process-wide IPsec tracking for each active
session's upstream interface names and upstream generation. The tracked upstream
set is the union of primary and fallback upstream interfaces because either role
can be used by the installed routing policy for a given packet. On Android 12+,
if a session's upstream set or upstream generation changes, the daemon spawns a
best-effort global probe that runs `/system/bin/dumpsys ipsec`. Probe requests
are coalesced while one is already running; upstream churn does not queue a
trailing probe. The probe parses every matching IPv4 tunnel forwarding-policy
target in the dump, and the process-wide tracker emits only newly observed
targets whose interface is still in an active session's upstream set. Repeated
probes that observe the same target do not emit another request. No-match is
quiet; `dumpsys` or parser failures are structured global nonfatals. The daemon
clears its emitted-target record when the target disappears from a later probe or
its interface leaves all session upstream sets. The daemon does not separately
supervise a stuck `dumpsys` process, and it does not track or clean up IPsec
policy state; tunnel and policy teardown remain platform-owned.

## Session Replacement

`ReplaceSessionCommand` updates the config for an existing session. The
downstream interface is immutable; replacing it is rejected because routing and
session ownership are keyed to that interface. Replacement is ordered through
the session-control command loop, so it cannot interleave with traffic-counter
reads or session stop. It reuses routing's session-owned request connection.
The same loop also waits for routing's IPv6-address notifications and refreshes
the phone address returns between commands, so a refresh never interleaves with
replacement or stop either.

Inside that ordered replacement, the session holds its config mutex as a commit
gate for DNS and NAT66 readers:

- routing reconciles from the previous committed config/capability set to the
  next desired config/capability set;
- NAT66 records replacement state that matters for later cleanup;
- the shared config snapshot is replaced;
- NAT66 is notified after the mutex is released.

This means active DNS/NAT66 work that needs a config snapshot can pause behind
replacement, but it cannot observe the next config before routing has committed
the matching interception state.

Client changes are MAC-scoped. Replacement stages DNS and NAT66 resources for
new MAC/protocol capabilities, reconciles routing, publishes only committed
capabilities, and cancels removed or uncommitted per-MAC resources. When a MAC
or counter source is removed, the session keeps its daemon-owned counters under
that source's counter generation until a traffic-counter read finds the source
inactive, as long as the store holding them survives. That read reports them as
final and ends the generation, and a MAC or capability that counts again after
it does so under a new generation. A source removed and recreated before the
next read is still active at that read, so its generation continues; see
[`traffic.md`](traffic.md#counter-generations).

The NAT66 store does not survive a replacement that stops NAT66 because routing
committed no NAT66 TCP/UDP capability for the next non-empty client set. That
happens when the replacement removes the last client with a committed NAT66
TCP/UDP capability while the remaining clients still have none. The stopped
store takes its unread counts with it: the removed clients' final NAT66
counters, and the ICMP Echo counts of remaining clients that never had a
committed listener. Kotlin reads counters before every replacement that removes
a client, so the loss is what NAT66 counted between Kotlin's read before the
replacement and the daemon applying it. Those are separate steps, including the
replacement's IPC round trip, and nothing bounds the interval between them.

When the next client set is empty, replacement publishes no NAT66 routing
capabilities. Existing NAT66 runtime state may stay alive only to preserve
session-owned counters and deferred NAT66 eligibility for a later non-empty
client set.

If process-wide firewall-base setup failed, NAT66 produced no runtime for a
non-empty client set, or routing committed no NAT66 TCP/UDP capability for a
non-empty client set, later replacements keep `ipv6_nat` disabled for that
session. An empty client set is not failure; replacement may start NAT66 when a
later neighbour snapshot adds a MAC.

After a successful replacement, the same process-wide IPsec state is updated
from the session's new upstream interface union and upstream generation. A
replacement triggers one IPsec probe when that interface union changes or when
Kotlin reports that either upstream role has a new upstream snapshot, unless a
global probe is already running. Client and downstream-only changes do not
trigger a probe by themselves.

## Shutdown And Clean

Normal session stop cancels the session stop token first so DNS and NAT66
listeners normally choose shutdown over reporting teardown-time socket errors.
It rolls routing back through the session-owned request connection without
waiting for listener or per-packet tasks to drain, then stops NAT66, which may
withdraw advertised prefixes through the same connection. Request failures are
reported without replacing the connection. NAT66 UDP associations and
per-listener DNS anchors release their reply-socket leases during this teardown.
An overlapping detached DNS task retains its own lease, so session stop or
replacement cannot close its reply socket prematurely. The process-wide
registry removes and closes an exact source bind when its last lease is
released, and closes the raw reply fallback socket when no source uses it.

When the control connection closes, the daemon cancels active calls, waits for
call tasks, stops the neighbour monitor, stops all sessions without extra
withdraw-cleanup, clears the IPsec aggregate, removes process-wide IPv6 NAT
firewall base state, drops the writer, and exits. Exiting also drops the NAT66
UDP reply-socket registry and closes any remaining file descriptors; the
registry creates no persistent routing or firewall state for Clean to remove.

Every daemon exit, including the early exits for a guard failure and for a controller that went away during the guard wait, ends the same way.
The daemon flushes its reports, lets the writer shut down the write side of the control connection, and then reads and discards the controller's remaining input until the controller closes its side.
Releasing a Unix stream socket that still holds unread input makes Linux reset its peer ([android-4.9-q](https://android.googlesource.com/kernel/common/+/f9b8314c64640cd10c7b14ce9d2a11a0dc02a941/net/unix/af_unix.c#552), [android-mainline](https://android.googlesource.com/kernel/common/+/7bc51f7f363cfc872c01ec9c767ce7bb50effc8a/net/unix/af_unix.c#708)), and the app's reader could then drop frames that it has not decoded yet.
That matters most for a guard failure, which happens while Kotlin's first command is still queued.
Kotlin closes its side as soon as it reads the daemon's EOF, in the reader below, so this wait is short; a reset or a dead app process ends it too.
A failing read other than a reset is reported as `control.drain`, which then goes to stderr because the writer is already gone.

Kotlin stops the daemon when its last call closes or when the connection fails.
It only shuts down the write side of the control connection, which the daemon reads as EOF, and keeps reading frames until the daemon closes its side, so the nonfatal reports of the daemon's teardown reach the app.
The daemon closes its side when its writer task ends, after teardown and the final report flush.
Frames for calls that Kotlin already completed are logged and dropped; call IDs are never reused, so they cannot reach a later daemon's calls.
It keeps logging the daemon's stdout and stderr until both pipes reach EOF, which is how it knows the daemon exited.
Process death gives the same EOF.
If the daemon has not exited 10 seconds after Kotlin shut down its side of the connection, Kotlin applies the launched-child cleanup policy that [`RootManager`](../../mobile/src/main/java/be/mygod/vpnhotspot/root/RootManager.kt) also applies to its root process: it sends `SIGTERM`, and if the daemon still has not exited 5 seconds later, `SIGKILL`.
Each signal goes through a root command that first checks that `/proc/<pid>/cmdline` still contains the socket name of that launch, which is unique, so a process that reused the pid is never signalled.
The root command then signals the daemon's [process group](#process-group), so its children get the same signal.
The daemon installs no `SIGTERM` handler, so either signal ends it at once.
A daemon killed mid-teardown leaves what it had not removed yet, exactly as process death does, and Clean then removes what it can reconstruct.
Kotlin shows each signal it sends as a warning that suggests Clean, and shows a failed root command the same way.
If the daemon cannot be killed, the next daemon start keeps waiting until its caller is cancelled.

`CleanRoutingCommand` is stronger than normal shutdown. It:

- drains all session slots from daemon state;
- marks those sessions as cleaning so their start-session tasks do not try to
  remove the same state again;
- detaches and completes the corresponding event calls;
- stops sessions with `withdraw_cleanup = true`;
- clears the process-wide IPsec upstream aggregate;
- removes the process-wide NAT66 firewall base chains;
- opens a scoped request connection and runs deterministic routing cleanup that
  reconstructs app-owned state from current kernel/interface state and the
  prefix seed.

Clean must not depend on private app databases, preferences, or daemon memory.
Anything that can outlive the process needs a deterministic cleanup path.
Traffic history is not a cleanup input. Per-MAC listeners, redirect rules,
TPROXY rules, and the single NAT66 ICMPv6 NFQUEUE rule are removed through
normal routing cleanup or deterministic Clean reconstruction.

## Neighbour Monitor

The daemon allows one neighbour monitor at a time. Starting a monitor opens a
multicast-only neighbour/link event connection plus a separate request
connection, sends an initial neighbour dump and bridge topology snapshot, then
streams deltas until cancellation. Stopping drops both connections. Link events
refresh bridge topology only when it changes.

The monitor drops neighbour entries in `NUD_NOARP` state or with interface index 0 before resolving their interface name, in both the dump and the event path, so they never cost a lookup or produce a report.
A dump names the remaining entries from a link dump read just before the neighbour dump, and an index missing from that map becomes `if<N>` without a report.
Each remaining event entry has its interface name resolved with a link request on the request connection.
A missing link falls back to `if<N>`, and any other lookup failure reports a structured nonfatal (`neighbour.link_name`, with the ifindex) and uses the same fallback.
An empty `NDA_LLADDR`, which the kernel sends for a valid entry on a device without hardware addresses, is treated as no hardware address without a report, while any other length except 6 bytes still reports a structured nonfatal (`neighbour.lladdr`).

The initial dump is sent with `replace_neighbours` set, so the app replaces its
neighbour map rather than merging into it. After an event overrun the monitor
sends another full dump and topology snapshot the same way. Without it, a lost
delete would leave a stale client in the app. The kernel reports `ENOBUFS`
before notifications that were already queued on the socket, and those predate
the new dump, so the monitor drops them with the old socket when it switches to
a new subscription. The new subscription is opened before the dump, so
notifications raised during the dump are applied after it. Each one carries the
full state of its entry, so the map converges.

Overrun recovery commits the replacement subscription and the new dump
together: the monitor opens the subscription first, reads the dump, and only
when both succeed sends the replacing snapshot and drops the old socket. If
either step fails, for example on `EMFILE`, it keeps the old subscription,
reports one structured nonfatal (`neighbour.resync`) for that failure, keeps
streaming deltas, and retries the resync after each following event until one
succeeds. Until then a delete lost in the overrun can stay stale. A failed
resync does not end the monitor call, because the app does not restart a
monitor that ended while routing still depends on it. Losing the controller
still ends the call.

The event stream can also end, which an overrun never does.
netlink-proto ends it and closes the socket on any receive error other than `ENOBUFS`, after delivering the notifications it already read.
On this listen-only socket such an error can only be one the kernel set on every listener of a group after failing to build a notification for it, such as `EMSGSIZE` or `ENOMEM`, so notifications were lost as in an overrun.
The same failure with `ENOBUFS` arrives as an overrun.
The kernel returns the error before notifications still queued on the socket, which close with it, so the monitor runs the same staged resync: it opens a new subscription, reads the dump, and sends the replacing snapshot.
A stream end that recovers this way reports nothing, like a recovered overrun.

Unlike after an overrun, no old subscription is left to keep feeding deltas or to deliver the event a retry would wait for.
If opening the new subscription or reading the dump fails, the monitor ends the call with a terminal error instead of keeping a view that can only go stale.
Its context names the failed step: `neighbour.events.resubscribe` for the subscription and `neighbour.resync` for the dump.
The app reports that error once and still does not restart the monitor.

A new socket starts without a pending error, and neither opening it nor reading the dump raises a neighbour or link notification.
A new subscription's stream therefore ends again only after the kernel fails another notification.
The monitor resyncs once for each such end, with no cap, backoff, or timer, because each end is a lost notification the app would otherwise miss, and each resync costs one dump, as after an overrun.
