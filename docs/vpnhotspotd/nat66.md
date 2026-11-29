# NAT66

NAT66 is VPNHotspot's IPv6 NAT mode. It assigns a deterministic app-owned ULA
prefix to the downstream and proxies selected IPv6 traffic through daemon-owned
sockets. It is not full packet NAT and does not forward arbitrary IPv6 next
headers.

## Runtime Shape

[`nat66::Runtime`](../../mobile/src/main/rust/vpnhotspotd/src/nat66/mod.rs) is
optional per session. If `SessionConfig.ipv6_nat` is absent, NAT66 startup
returns `None` and routing must not install NAT66 interception.

When enabled, startup attempts to create:

- optional per-MAC TCP TPROXY listeners;
- optional per-MAC UDP TPROXY listeners;
- an optional router-advertisement task;
- an optional ICMPv6 Echo registration through the process-wide dispatcher.

The TCP and UDP listener ports become routing inputs only when their listener,
MAC-scoped routing rules, gateway DNS preludes, local/special destination
exclusions, and base input filter rules are committed. ICMP Echo support is one
session-level capability. If one MAC/protocol capability fails, the daemon
reports a structured nonfatal and continues with the remaining NAT66
capabilities. An empty client set is a deferred state, not a NAT66 failure: the
session may keep `ipv6_nat` configured with no committed NAT66 interception
until a later neighbour snapshot adds a MAC. If clients are present and no TCP
or UDP listener can be committed, the session continues with IPv6 NAT disabled;
ICMP alone does not keep NAT66 enabled.

NAT66 shares the session config through an `Arc<Mutex<SessionConfig>>`. Per-flow
or per-packet work should clone a config snapshot at the point where a stable
decision is needed. Long-lived tasks should not keep mutable references to
session config across awaits.

ICMP registration uses the session routing request connection before routing
takes ownership. The RA task owns separate request and IPv6-address event
connections. Routing follows the phone's IPv6 addresses through its own event
connection to keep local destinations out of interception.

## Ownership Levels

NAT66 state is split by lifetime:

| Lifetime | Owner | State |
| --- | --- | --- |
| Process | `IcmpDispatcher` | NFQUEUE task on queue `30000`, ICMP session registrations, shared Echo state, upstream ICMP sockets |
| Process | `ReplySocketPool` | daemon reply mark, exact UDP reply-source registry, socket leases shared across sessions, raw UDP reply fallback socket |
| Session | `nat66::Runtime` | committed per-MAC TCP/UDP capabilities, optional RA task, ICMP registration, cleanup prefixes, counter store |
| RA task | `nat66/ra.rs` | IPv6-address event and request connections, raw ICMPv6 receive socket, periodic/suppression state |
| Client | per-MAC runtime | TCP/UDP listener ports, stop token, active DNS/NAT66 tasks; its counters stay in the session counter store until a read ends their generation |
| Listener | TCP/UDP loops | Accepted TCP connections, UDP association table, per-listener DNS reply-socket anchor |
| Flow | TCP task, UDP association task, or UDP DNS query task | MAC/downstream accounting context, upstream socket, downstream reply path and reply-socket lease, ICMP error registration where applicable |

The process-wide dispatcher exists because ICMP interception uses one NFQUEUE
number. Sessions register by downstream interface index and committed MAC set.
The registration is a weak pointer so stale registrations cannot keep a stopped
session alive.

Session stop drops the ICMP registration before prefix withdrawal. Dropping the
registration removes the interface from dispatch, and dropping the session state
removes Echo allocations for that session. Removing one MAC cancels only that
MAC's client runtime, including active Echo allocations and UDP error
registrations attributed to that MAC.

## Network Selection

NAT66 upstream selection uses `primary_network` when the destination matches one
of `primary_routes`; otherwise it uses `fallback_network` when present. Missing
selection usually drops the proxied packet or connection quietly because there
is no daemon-owned upstream path.

Upstream sockets are bound to Android networks with `android_setsocknetwork`.
Reply sockets use the daemon reply mark so responses route through Android's
local-network path before VPN UID rules.

NAT66 DNS traffic to the NAT66 gateway reuses the DNS runtime's TCP and UDP
handlers. Host- or network-unreachable DNS TCP response writes are treated as
downstream reachability churn and logged, matching direct DNS TCP handling,
instead of surfacing as `nat66.tcp_connection` nonfatals.

The selected Android network is external state owned by ConnectivityService and
netd. If it disappears between session config publication and upstream socket
setup, `android_setsocknetwork` can fail with `ENONET`. NAT66 logs that
per-flow/per-association setup loss with the selected network and role, then
drops the intercepted connection or datagram without emitting a structured
nonfatal. No daemon-owned socket state is committed in that case, so normal
session stop, replacement, process death, or Clean has no extra cleanup work.

## Routing Contract

Routing owns packet interception. NAT66 owns only the listeners, proxy tasks,
and protocol state behind that interception.

Startup and replacement stage NAT66 capabilities for routing:

- TCP and UDP listener ports are keyed by MAC and protocol, and each enables
  one MAC/protocol listener TPROXY rule for gateway DNS and upstream proxying;
- `icmp_echo` is true only when the session is registered with the ICMP
  dispatcher;
- an empty client set publishes no NAT66 routing capabilities even if a NAT66
  runtime is retained for counters or future clients;
- missing NAT66 config returns no runtime and no NAT66 routing state.

This is a hard boundary. Routing must not install a NAT66 interception rule
unless the runtime capability exists. Optional TCP, UDP, or ICMP failure must
remove only that protocol's interception from desired routing state.

A staged per-MAC TCP or UDP listener becomes committed only if routing also
installs the required session-level local/special exclusions, base input filter
rules, matching MAC-scoped TPROXY rule, and gateway DNS preludes. If routing
fails those rules, the listener is cancelled and the committed session omits
that MAC/protocol capability.

The mangle path returns local-link ICMPv6 control traffic first. Downstream
gateway DNS goes through `vpnhotspot_acl`, then admitted gateway DNS reaches
protocol-specific handling. Other local or special destinations, including
every address the phone currently has on any interface, return before the
generic upstream ACL/proxy path. Of these, the NAT66 gateway and the phone
addresses outside the gateway prefix and the link-local, multicast,
unspecified, and loopback prefixes also return from the base input reject, so
the kernel delivers them to local sockets under Android's usual local-delivery
rules (see [NAT66 Filter Rules](routing.md#nat66-filter-rules) and
[NAT66 Phone Address Returns](routing.md#nat66-phone-address-returns)). Phone
services are therefore reachable at the gateway, as they are at the IPv4
downstream address, including from blocked MACs. Gateway port 53 stays reserved
for DNS interception, which the ACL gates: DNS that reaches the gateway without
interception, such as UDP when only TCP listeners committed, is rejected, as
the IPv4 gateway DNS denial does. Non-ICMPv6 input to link-local
addresses still hits the base input reject. The remaining upstream path gates
through `vpnhotspot_acl`, then applies per-MAC TCP/UDP TPROXY or ICMPv6 NFQUEUE
handling. Client allow rules return from the ACL chain; the base ACL rule drops
what remains. Blocked or unknown MACs never reach daemon-owned DNS, TCP/UDP
upstream TPROXY, or ICMPv6 NFQUEUE handling. TCP and UDP listeners bind to
`::1` and routing uses `--on-ip ::1`, so NAT66 listener ports are internal
TPROXY endpoints. Direct connections to those ports on local or special
downstream destinations do not reach the listener: no socket lookup for
another destination matches the `::1` bind, and special destinations also fall
through the base input reject path.

## TCP

TCP interception uses the transparent listener's local address as the original
destination. Each per-MAC listener carries the MAC/downstream accounting
context for accepted connections. The TCP runtime:

- marks the inbound socket with the daemon reply mark;
- special-cases DNS to the NAT66 gateway on port 53 and hands it to the DNS TCP
  handler;
- selects an upstream Android network for ordinary unicast destinations;
- connects an upstream TCP socket on that network;
- relays bytes bidirectionally, preserving TCP half-close semantics.

The listener's accept loop follows the shared [TCP accept classification](errors.md#tcp-accept-loops).
Non-transient accept errors are reported as `nat66.tcp_accept` with downstream, MAC, and listener port.
The downstream name is captured when the listener starts, because it is immutable for the session, so reporting never waits on the session config lock.
From the kernel, `EINVAL` means the listener has left `TCP_LISTEN`.
The likely cause is an abort from outside the daemon, such as `SOCK_DESTROY` reaching `tcp_abort` during a downstream teardown, but nothing has tied a specific component to it.
Bionic's `accept4` also dispatches to `netdClientAccept4`, which can fail one already-accepted connection with an fwmarkd error.
So `EINVAL` is terminal only when `SO_ACCEPTCONN` then does not read true (false, or the read fails).
A socket that still reads as listening gets a non-terminal report with `so_acceptconn` set to `true`, and the loop keeps accepting.
Descriptor or memory exhaustion (`EMFILE`, `ENFILE`, `ENOMEM`) and LSM denials (`EACCES`, `EPERM`) are also terminal.
They fail before the kernel dequeues the connection, so they would repeat without waiting; the shared classification explains why.
`EMFILE` is per process, so it can end every NAT66 TCP listener at once.
On a terminal error the loop reports once and exits, releasing the listener fd.
Before releasing it, the loop reads the listener's state into the report:

- `so_acceptconn`: the `SO_ACCEPTCONN` read; for `EINVAL` it is what made the error terminal;
- `tcpi_state`: `TCP_INFO.tcpi_state`, where `10` is `TCP_LISTEN` and `7` is `TCP_CLOSE`;
- `so_error`: the pending `SO_ERROR`, which the read clears.
  `ECONNABORTED` points to `tcp_abort` (the `SOCK_DESTROY` path), and `0` points to `shutdown` or a disconnect;
- `so_cookie` and `created_so_cookie`: `SO_COOKIE` now and as read when the listener was created.
  Equal values rule out the fd naming a different socket;
- `local_address`: the current `getsockname` address;
- `age_ms`: time since the listener was created.

Each probe that fails records `unavailable: <error>` in its own value without replacing the accept error.
For example, kernels without `SO_COOKIE` report `ENOPROTOOPT` there.

A socket that left `TCP_LISTEN` was already unhashed by the kernel, which released its ephemeral port.
For the other terminal errors, closing the fd releases it.
Left in place, that MAC's TPROXY rule would make TPROXY drop the client's new connections, or steer them into another client's listener if a later NAT66 TCP listener is assigned the same port.
So after a terminal accept error the loop cancels its own listener stop token and wakes the runtime's listener-closed `Notify`.
Cancelling the token also ends that listener's already-accepted connections, as when the client loses TCP capability.
The accept task does not touch routing itself.

The session-control task, which already orders replacement, counter reads, and stop, also waits on that `Notify`.
When woken, it drops every TCP or UDP listener runtime whose stop token is cancelled.
It then reconciles routing from the current config without those ports, as a replacement that commits fewer ports would; [routing](routing.md#closed-daemon-listener-withdrawal) lists the deleted rules.
Owner-side cancellation always removes the runtime in the same step, so only a loop's own cancellation leaves a cancelled token behind:

- if the client was removed in the meantime, there is nothing left to release;
- if a newer listener exists for the same MAC, its token is fresh and it is kept;
- if a replacement is handled first, `replace_clients` treats the cancelled runtime as absent and starts a successor at once, and routing commits the successor's port instead of the dead one.
  The release then finds nothing left to drop, so it neither withdraws the successor's routing nor disables NAT66;
- if the session stops first, the runtime and any pending wakeup are dropped together.

Until the next replacement, that client's IPv6 TCP is not proxied.
That includes TCP DNS to the NAT66 gateway, which the same listener serves.
Without the TPROXY rule, its new connections are no longer diverted to the daemon.
While the session keeps any NAT66 capability, they fall to the NAT66 filter rules, which reject non-daemon IPv6 from the downstream.
The next replacement (any client or config update from the app) starts a new listener for that MAC.
This is the same path that retries a failed listener start or an uncommitted capability.
The client gets no immediate retry, so an external component that keeps aborting listeners cannot drive a rebuild loop.
NAT66 UDP, IPv4 DNS, and ICMP for that MAC are unaffected.
The released source's counters follow the [counter generation](traffic.md#counter-generations) rules for a removed source: the next read that finds it inactive ends its generation, and a listener recreated after that read counts under a new one.

If it was the session's last NAT66 listener while clients remain, the reconcile commits no NAT66 capability.
The session then disables NAT66 the way `replace_config` does when a replacement commits no NAT66 listener:

- it reconciles routing again without `ipv6_nat`;
- it publishes `ipv6_nat` as unset in the shared config;
- it stops the NAT66 runtime.
  That drops the ICMP Echo registration, ends the RA task, and withdraws the advertised gateway prefix with a zero-lifetime RA.
  The session first keeps the runtime's counter store.
  The next traffic counter read returns its final TCP, UDP, and ICMPv6 counters once and drops it, as removed per-MAC sources are retired.
  This asynchronous stop has no preceding app counter read to flush them.

Otherwise the RA task would keep advertising a gateway whose address and interception were withdrawn.
NAT66 then stays disabled for the rest of the session, as after a replacement that commits nothing; a session restart brings it back.
Until then, IPv6 on that downstream behaves as in System mode and can bypass the VPN; see [Disabled NAT66 In NAT Mode](#disabled-nat66-in-nat-mode).
Withdrawing this session's NAT66 routing deletes only its own table-900 local route.
Each NAT66 session owns a copy keyed by its downstream ifindex (see [routing](routing.md#nat66-routes-address-and-policy-rule)), so other NAT66 downstreams keep local delivery.

The release reconciles from a snapshot of the session config and does not hold the config lock across routing, so DNS and NAT66 work for other clients does not wait on `iptables-restore`.
Nothing is published until routing has committed, and only the NAT66 disable publishes anything.

Connection setup failures caused by the remote path are logged and consumed.
When `android_setsocknetwork` reports `ENONET`, the selected upstream network
handle has already disappeared; the connection is logged and dropped because no
upstream socket state was committed. Other socket setup failures that indicate
daemon or platform state problems are terminal for that connection task and
reported with the selected network context through the daemon report path.

TCP is connection-local. It does not publish separate NAT66 state after the
connection task starts. A graceful EOF on one side shuts down only the write half
of the opposite socket and the other direction keeps relaying until it also
closes or an I/O error occurs. Reset, broken-pipe, timeout, host-unreachable, and
network-unreachable errors end only the connection task. The session runtime
does not track completed TCP connections.

TCP relay reports are attributed to the relay leg before they leave the
connection task. Read, write, flush, and shutdown errors use separate contexts
under `nat66.tcp_relay.inbound_to_outbound.*` or
`nat66.tcp_relay.outbound_to_inbound.*` and include the MAC, client,
destination, selected network, role, direction, operation, and relay stage.
Expected connection-close and route-unreachable errors remain log-only;
unexpected relay I/O errors become structured daemon nonfatals with that relay
context preserved.

TCP byte counters update during relay. NAT66 TCP also increments its sent packet
counter once after a remote upstream socket is successfully opened; that counter
is a connection count, not an IP or TCP segment count.

## UDP

UDP interception uses `IPV6_RECVORIGDSTADDR` and hop-limit metadata from each
per-MAC listener. The UDP runtime owns an association table keyed by MAC, client
socket, and original destination socket.

For each downstream datagram, the listener:

- handles UDP DNS to the NAT66 gateway through the DNS resolver path;
- ignores special local/link destinations that NAT66 does not own;
- requires downstream hop-limit metadata;
- sends local Time Exceeded when the hop limit expires at the NAT66 boundary;
- selects an upstream Android network;
- reuses or creates a connected upstream UDP socket for that association;
- forwards the datagram with the decremented hop limit when possible.

UDP counts one sent unit per upstream datagram and one received unit per
upstream response datagram. NAT66 gateway DNS datagrams are counted by DNS, not
by the `/nat66/udp` source.

Creating a UDP association first selects an Android network, binds the upstream
socket to that network, and connects the socket to the IPv6 destination. `ENONET`
from network selection is treated the same as TCP setup loss. `EHOSTUNREACH` or
`ENETUNREACH` from the connected UDP socket setup means the selected network
accepted the socket but cannot route that destination, for example a fallback
network without a usable IPv6 route. NAT66 logs the failure with MAC, client,
destination, selected network, and role, then drops the datagram without creating
an association. Other UDP setup/connect failures remain structured nonfatals.
`EADDRNOTAVAIL` from the connect is also logged and dropped like `EHOSTUNREACH` and `ENETUNREACH`, because it means the kernel's source address selection found no IPv6 source address for that destination ([`ip6_dst_lookup_tail`](https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/ipv6/ip6_output.c#1121), [`ipv6_dev_get_saddr`](https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/ipv6/addrconf.c#1856)), for example on a fallback network without an IPv6 address.

Each association has one task that owns upstream receives and downstream
responses. The listener owns downstream receives and association creation. The
association task reports activity back to the listener, and idle associations
are cancelled after the NAT66 idle timeout.

Reply socket leases keep the daemon-wide pool aware of an exact reply-source
bind while an association may send responses through it. Association teardown
releases its lease, but the socket remains registered while another association,
DNS anchor, or DNS query task still holds a lease. This prevents overlapping
per-MAC listeners or sessions from racing a duplicate transparent bind.

ICMP error translation for UDP is association-local and MAC-attributed. The
association registers only while the connected upstream UDP socket is alive, and
it must not revive an expired association.

The listener is the sole owner of downstream datagram admission. Association
tasks own upstream receives and downstream replies for their connected upstream
socket. Association tasks report activity and close events back to the listener
over an internal channel. If an association closes, the listener removes it only
when the close event matches the current association ID for that key; stale
close events from an older task must not remove a newer association.

Listener receive errors other than `WouldBlock` and `Interrupted` are reported as `nat66.udp_recv` with the MAC.
`EACCES` and `EPERM` come from the LSM `socket_recvmsg` hook, which runs before the protocol receive and leaves the datagram queued, so they would repeat without waiting.
They end the listener loop through the same release path as a terminal TCP accept error (see [TCP](#tcp)).
The loop cancels its own listener token, which also cancels its associations and DNS query tasks, and wakes the session owner.
The owner then drops the UDP runtime and withdraws its TPROXY rule, and the next replacement starts a new listener.
Every other receive error either consumes its datagram or returns a pending `SO_ERROR` that the read clears.
For those the listener waits for readiness again, and the next `EAGAIN` clears Tokio readiness.
A UDP socket polls `EPOLLHUP` only after both directions are shut down, which the daemon never does to its listener, so those errors cannot spin the loop.

The control process owns one reply socket pool for every NAT66 UDP listener in
every session. Its reply mark is immutable, and it serializes create-or-reuse
for each exact IPv6 source address and port. Consequently, one bound socket for
that source and mark is shared across MAC listeners and sessions rather than
being recreated in each listener. User associations hold leases while alive.
Each listener also keeps a DNS anchor lease for its gateway source, and each
short-lived DNS query task holds its own lease so listener cancellation cannot
close the socket while a detached query is completing. The last lease removes
the entry and closes the socket.

An exact reply socket is a nonblocking IPv6 UDP socket with `SO_REUSEADDR`, the
daemon `SO_MARK`, and `IPV6_TRANSPARENT`, bound to the exact original destination
address and port that must appear as the downstream reply source. A failed
downstream send is retried once on the same leased file descriptor; it does not
create a second exact bind while the original socket is still live. Host- or
network-unreachable downstream reply sends are treated as client reachability
churn and logged. Reply socket acquisition and other unexpected send failures
remain structured nonfatals. The raw path in
[Raw Reply Fallback](#raw-reply-fallback) has no `SO_REUSEADDR` or port bind,
and drops `ENOBUFS` without a retry.

Downstream traffic to a phone address that has
[phone address returns](routing.md#nat66-phone-address-returns), meaning one
outside the session's gateway prefix and the link-local, multicast,
unspecified, and loopback prefixes, is not proxied, so it never needs a reply
socket: routing returns it before interception and the kernel delivers it to
the local app under Android's usual local-delivery rules, and the app replies
from its own socket. Non-DNS traffic to the gateway is never proxied either.
That removes the exact-bind collision with a local app holding the destination
port, which made `reply_socket_stage=acquire_socket` fail with `EADDRINUSE`.
Gateway DNS on port 53 is still intercepted and still answers through an exact
gateway reply socket. The acquisition report stays, because that gateway socket, or a remote
destination whose port a local app holds on the wildcard address, can still
collide. Those local-delivery rules can drop the packet before an app covered
by a VPN receives it, or send that app's UDP reply into the tunnel; see the
routing document. A UDP service bound to `[::]` without `IPV6_PKTINFO` also
replies from the gateway address, because netd enables `use_oif_addrs_only`,
so clients should reach phone UDP services at the gateway, as IPv4 clients do
at the downstream address.

UDP hop-limit behavior is part of the NAT66 contract. Missing hop-limit
metadata is reported and the datagram is dropped. Expired hop limit produces a
local Time Exceeded from the NAT66 gateway. Forwarded datagrams use the
decremented hop limit when sent upstream.

If a datagram exceeds the upstream socket MTU, UDP sends a Packet Too Big back
downstream when it has enough context. If the connected upstream socket reports
ICMP errors through the error queue, the association's ICMP registration maps
those errors back to the original client/destination.

### Raw Reply Fallback

The exact bind fails with `EADDRINUSE` when another socket on the phone already
owns that port on the same address or on the wildcard `[::]`, because Linux
shares a UDP port only when both sockets set `SO_REUSEADDR`
([`udp_lib_lport_inuse`](https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/ipv4/udp.c#142)).
Proxy and VPN apps commonly hold many `[::]` UDP ports, so this is expected port
sharing, not a daemon fault. Instead of dropping the flow's replies, the
registry marks that source entry as a raw-reply entry and logs the fallback to
stdout once per entry; it does not emit a nonfatal. Every lease on the entry,
including association replies and gateway DNS replies, then sends through one
process-wide raw IPv6 UDP socket. The entry keeps that choice until its last
lease is released, so a later lease for the same source tries the exact bind
again. Sources whose exact bind succeeds, or fails with any other error, keep
the behavior above.

The raw socket is created on the first fallback under the registry lock, shared
through a weak reference in the registry, and closed when the last raw-reply
entry is released. Every setup call is a nonblocking socket syscall: Bionic's
netd client hooks only `accept4`, `connect`, `socket`, and, when
`ro.vendor.redirect_socket_calls` is true, the send calls
([Android 10](https://android.googlesource.com/platform/system/netd/+/android-10.0.0_r1/client/NetdClient.cpp#316),
[Android 17](https://android.googlesource.com/platform/system/netd/+/android-17.0.0_r1/client/NetdClient.cpp#413)).
The setup never calls `connect`, so it makes no fwmarkd request and keeps the
exact daemon mark. The `socket` hook contacts fwmarkd only for a process network
the daemon never sets. Setup, in order:

- `socket(AF_INET6, SOCK_RAW, IPPROTO_UDP)`;
- a one-instruction classic BPF socket filter, `ret #0`, attached with
  `SO_ATTACH_FILTER`. Raw IPv6 delivery runs the socket filter before queueing
  ([`rawv6_rcv_skb`](https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/ipv6/raw.c#352),
  [`sock_queue_rcv_skb_reason`](https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/core/sock.c#516)),
  and a zero accepted length drops the datagram
  ([`sk_filter_trim_cap`](https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/core/filter.c#155)),
  so the send-only socket never holds received data. Linux 4.4 has the same
  order and drop
  ([`sock_queue_rcv_skb`](https://android.googlesource.com/kernel/common/+/refs/heads/deprecated/android-4.4-p/net/core/sock.c#447),
  [`sk_filter_trim_cap`](https://android.googlesource.com/kernel/common/+/refs/heads/deprecated/android-4.4-p/net/core/filter.c#67)).
  Attaching a filter to the daemon's own socket needs no capability
  ([`sock_setsockopt`](https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/core/sock.c#1292))
  and only the socket `setopt` permission the daemon already uses;
- the daemon `SO_MARK`, so replies route through the same reply-mark rules as
  the exact reply socket;
- `IPV6_TRANSPARENT`, which lets each send's `IPV6_PKTINFO` name the non-local
  original destination as the source
  ([`ip6_datagram_send_ctl`](https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/ipv6/datagram.c#826));
- `bind([::1])`, which needs no route and no non-local bind support. An unbound
  raw UDP socket matches every locally delivered UDP datagram, and each match is
  cloned, checksum-verified, run through the cgroup ingress program, and only
  then dropped by the filter
  ([`raw_v6_match`](https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/ipv6/raw.c#67),
  [`ipv6_raw_deliver`](https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/ipv6/raw.c#160),
  [`sk_filter_trim_cap`](https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/core/filter.c#138)).
  Bound to `::1`, the socket matches only UDP addressed to `::1` and, because
  `IPV6_MULTICAST_ALL` defaults on
  ([`inet6_create`](https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/ipv6/af_inet6.c#224),
  [`inet6_mc_check`](https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/ipv6/mcast.c#643)),
  multicast UDP. Those low-rate local and multicast datagrams still pay the
  clone and filter cost; NAT66 client and upstream traffic does not match. The
  bound address is never a reply source because every send names its source;
- one nonblocking drain of the copies queued between socket creation and the
  filter, because socket creation already hashes a raw socket for receive
  ([`inet6_create`](https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/ipv6/af_inet6.c#256)).
  Those copies arrived before `IPV6_CHECKSUM` was set, so the kernel marked them
  checksum-verified
  ([`rawv6_rcv`](https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/ipv6/raw.c#390))
  and `EAGAIN` means the queue is empty;
- `IPV6_CHECKSUM` set to `6`, so the kernel computes the UDP checksum over the
  final pseudo-header and stores a zero result as `0xffff`
  ([`rawv6_push_pending_frames`](https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/ipv6/raw.c#571)).

Each send writes an 8-byte UDP header (source port is the original destination
port, destination port is the client port, length covers the header and
payload, checksum is zero for the kernel to fill), followed by the upstream
payload. `IPV6_PKTINFO` carries the original destination address with interface
index 0, and the destination `sin6_port` is 0 because a raw IPv6 `sin6_port`
selects the next header
([`rawv6_sendmsg`](https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/ipv6/raw.c#789)).
The kernel builds the IPv6 header. A payload that cannot fit the 16-bit UDP
length field is rejected before the send; IPv6 UDP receives cannot produce one.

Raw replies keep the exact reply socket's semantics. The hop limit is the same
route or interface default, the traffic class is the same socket default `0`,
and both sockets keep the default `IPV6_PMTUDISC_WANT`, so datagrams larger than
the downstream MTU are fragmented locally
([`__ip6_append_data`](https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/ipv6/ip6_output.c#1546)).
A failed send is retried once with the same host- or network-unreachable
logging rule. NAT66 counters do not change because they count upstream
datagrams before the downstream send. The differences are:

- raw sends never wait for writability. A raw send passes no transport header,
  so `__ip6_append_data` charges its buffers against twice the socket send
  buffer and returns `ENOBUFS`, never `EAGAIN`, when that budget is exhausted
  ([`__ip6_append_data`](https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/ipv6/ip6_output.c#1696));
  a UDP socket's send of an unfragmented datagram instead waits for buffer
  space. A transmit-queue drop also
  returns `ENOBUFS` to a raw send
  ([`ip6_send_skb`](https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/ipv6/ip6_output.c#1989)),
  where a UDP socket reports success
  ([`udp_v6_send_skb`](https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/ipv6/udp.c#1301)).
  The raw sender treats `ENOBUFS` as an expected overload drop of that datagram
  and neither retries nor reports it. All raw-reply flows share the one raw
  socket's send budget, so under downstream overload one flow's burst can drop
  another flow's replies, which separate exact reply sockets would not share;
- the kernel computes the checksum in software instead of offloading it;
- automatic flow labels hash the flow key
  ([`ip6_make_flowlabel`](https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/include/net/ipv6.h#941)),
  which carries no ports for a raw send, so raw-reply flows between the same
  source address and client share one label.

Raw socket setup failures are structured nonfatals with
`reply_socket_stage=raw_socket`, and raw send failures use `raw_retry_send`.
These reply acquisition and send reports (`nat66.udp_response`,
`nat66.dns_udp_reply_socket`, and `nat66.dns_udp_response`) carry the MAC,
client, destination, and downstream interface; lease bookkeeping reports such
as `nat66.udp_reply_reserve` and `nat66.udp_reply_release` keep their own
details. An association whose reply fails ends as before.

## ICMPv6

The ICMP dispatcher is process-wide, but registrations are per NAT66 session.
The dispatcher owns:

- one NFQUEUE receive task for downstream Echo Requests on queue `30000`;
- a registration map from downstream interface index to weak session state and
  committed MAC set;
- shared Echo mapping state;
- UDP error registrations used by live UDP associations.

A NAT66 session registers ICMP only after proving that downstream send support
is available for its downstream interface and reply mark. If the transparent raw
IPv6 bind probe fails with `EADDRNOTAVAIL`, kernels older than Linux 5.11.14
and unparsable `uname.release` values are treated as expected legacy lack of
support and do not emit a structured nonfatal. The session still continues
without ICMP Echo interception. Dropping the registration removes that
downstream interface from ICMP dispatch. Dropping the session removes its Echo
state.

ICMP Echo interception is optional. Routing installs the ICMP NFQUEUE rule only
when the registration exists. Ordinary local control-plane ICMPv6, neighbour
discovery, router solicitation/advertisement, multicast, link-local, loopback,
and unspecified destinations are outside the Echo proxy ownership boundary.

The NFQUEUE task always gives a verdict for queued packets. Packets with no live
session registration, no committed IPv6 NAT config, missing source
hardware-address metadata, non-six-byte hardware addresses, or a hardware
address outside the committed MAC set are dropped and reported as structured
nonfatals. The dispatcher must not fall back to source IPv6 neighbour lookup.
Malformed packets and ICMP that NAT66 does not own are dropped or accepted based
on the ownership decision in
`nat66/icmp/downstream.rs`.

Routable Echo Requests are copied, then the original queued packet is dropped.
The daemon allocates a rewritten Echo identifier/sequence, records the original
client MAC, client IPv6 address, and hop limit, sends a daemon-owned upstream
Echo Request on the selected Android network, and restores the client-visible
identifier when the Echo Reply returns.
The NFQUEUE path does not reassemble fragmented downstream Echo Requests, so an
Echo Request whose Fragment header actually fragments the ICMPv6 payload is not
proxied. Atomic fragments continue through the ordinary Echo path.
If the selected network reports host- or network-unreachable during the
upstream Echo send, the daemon logs the route loss, removes the Echo allocation,
and drops the intercepted request without emitting a structured nonfatal.
Creating a network's Echo upstream socket binds it with `android_setsocknetwork`, so it can hit the same `ENONET` setup loss as [Network Selection](#network-selection) describes.
The daemon then logs the loss with the client, destination, and network, removes the Echo allocation, and drops the intercepted request without emitting a structured nonfatal.

Echo upstream sockets are per Android network and shared with UDP ICMP error
translation. They stay alive while that network has Echo allocations or UDP
error registrations. When the last entry for a network expires or is removed,
the upstream socket is cancelled and removed.

ICMP errors are translated only when they map to daemon-owned Echo or UDP state.
The translated error types are Destination Unreachable, Packet Too Big, Time
Exceeded, and Parameter Problem. Generated downstream ICMP errors preserve the
upstream offender source when that source is meaningful on the downstream link;
link-local upstream offenders are rewritten to the NAT66 gateway. Error quotes
are parsed through complete supported IPv6 extension-header chains. An atomic or
first fragment can be mapped when its Fragment offset is zero and the quote
contains the complete Echo or UDP header; non-initial fragments cannot identify
daemon-owned transport state and are left unmapped. Reverse translation rewrites
the existing quote, including the transport checksum, while preserving its
extension headers and Fragment identification. Quotes are capped so the complete
generated IPv6 packet stays within the IPv6 minimum MTU. Expected kernel socket
errors from remote ICMP delivery are consumed after error-queue processing when
no daemon-owned quote can be mapped. Unmapped remote ICMP errors are not guessed
into downstream errors.
A quoted UDP header with a zero checksum is left unmapped too, because IPv6 UDP requires a checksum ([RFC 8200 section 8.1](https://www.rfc-editor.org/rfc/rfc8200#section-8.1)) and reverse translation can only adjust an existing one incrementally.
The daemon never sets `UDP_NO_CHECK6_TX` on its upstream UDP sockets, so their datagrams always carry a checksum, and Linux writes a computed zero as `0xffff` ([`udp_v6_send_skb`](https://android.googlesource.com/kernel/common/+/android14-6.1-2024-07_r3/net/ipv6/udp.c#1297)).
A zero in the quote was therefore written after the datagram left the daemon's socket, and the error is dropped like other malformed quotes, without a structured nonfatal.

ICMPv6 counters count one sent unit per daemon-owned upstream Echo Request and
one received unit per upstream Echo Reply or upstream ICMPv6 error translated
for daemon-owned Echo/UDP state. Locally generated NAT66 control messages do not
inflate upstream counters.

## Router Advertisements

The RA task owns NAT66 prefix advertisement on the downstream. It sends current
RAs periodically, answers router solicitations, watches downstream IPv6 address
changes, and suppresses or withdraws non-NAT66 downstream prefixes when needed.
Solicitations from a usable source address are answered to that source. A
solicitation from the unspecified address `::` is answered with a
downstream-scoped all-nodes multicast RA to `ff02::1`, because `::` is not a
routable unicast reply target.

The task requires a downstream link-local router address. If the address is not
available, it waits and logs that state instead of inventing a router source.

When the committed client set is empty, the task suppresses current NAT66 RAs.
If it had advertised the NAT66 prefix before the set became empty, it attempts a
zero-lifetime withdrawal and waits for clients to reappear.

On NAT66 stop, the runtime waits for the RA task and attempts to withdraw the
current gateway prefix through the session request connection. During Clean or
replacement cleanup, it may also withdraw older gateway prefixes recorded during
config replacement. Failure is reported without reconnecting.

The RA task also watches existing downstream IPv6 prefixes. Non-NAT66 routable
prefixes are temporarily advertised with zero lifetime so clients stop using
them while NAT66 owns the downstream IPv6 mode. Current NAT66 RAs and suppressed
prefix withdrawals use the actual downstream MTU when available, falling back to
the daemon default when MTU lookup fails.

Config replacement can change the deterministic NAT66 gateway. The runtime
records old gateways that need later withdrawal, but only while the process is
alive. Clean still relies on deterministic prefix reconstruction, not this
in-memory list.

## Failure Boundaries

NAT66 startup is best effort across these pieces:

- Per-MAC TCP listener setup or routing failure is nonfatal; NAT66 continues
  without that MAC/protocol interception when other capabilities started.
- A terminal per-MAC TCP accept error (a closed listener, or descriptor or memory exhaustion or an LSM denial) is reported once with listener-state diagnostics.
  The session releases that listener and withdraws its TPROXY rule, and the next replacement starts a new one; see [TCP](#tcp).
- A per-MAC UDP receive LSM denial (`EACCES`, `EPERM`) is reported once and releases that UDP listener the same way; see [UDP](#udp).
- Per-MAC UDP listener setup or routing failure is nonfatal; NAT66 continues
  without that MAC/protocol interception when other capabilities started.
- RA task setup failure is nonfatal; existing NAT66 interception may continue,
  but clients may need other configuration to discover the gateway.
- RA transmit `ENOBUFS` is downstream link backpressure, such as a full
  USB/NCM tether transmit queue, and is logged to stderr instead of reported as
  a structured nonfatal. Other RA send failures remain structured nonfatals
  because they can indicate socket, privilege, or platform state problems.
- Current or solicited RA send `EADDRNOTAVAIL` means the downstream link-local
  router address disappeared between lookup and socket setup or transmission,
  such as during tethering teardown. It is logged as a skipped advertisement
  rather than reported as a structured nonfatal.
- RA withdrawal socket bind `EADDRNOTAVAIL` means the downstream link-local
  router address disappeared before cleanup could send a zero-lifetime RA. It
  is logged as skipped cleanup rather than reported as a structured nonfatal.
- ICMP registration failure is nonfatal; NAT66 continues without ICMP Echo
  interception. The known transparent raw IPv6 bind `EADDRNOTAVAIL` failure is
  reported only when `uname.release` parses as Linux 5.11.14 or newer.
- ICMP registration or RA task setup that finds the downstream interface gone (`ENODEV`, or a link lookup that returns no interface) is not reported, and NAT66 continues without that piece as for its other setup failures.
  The downstream disappeared after the session found it, for example when tethering stopped just before NAT66 started.
- Unattributable ICMP NFQUEUE packets are dropped and reported as nonfatal
  background state.
- ICMP error-queue setup failure is reported, but Echo and UDP may continue
  without that error translation path.
- An exact UDP reply bind `EADDRINUSE` is expected port sharing with another
  socket on the phone. It moves that reply source to the raw reply fallback and
  is logged rather than reported.
- Runtime packet parse failures, unmapped errors, and ordinary remote failures
  should be dropped or logged without stopping the session.

Session startup treats total NAT66 startup failure as optional at the session level: if clients are present and NAT66 commits no TCP or UDP listener, it disables `ipv6_nat` in the shared config and starts routing without NAT66 interception.
If there are no clients yet, NAT66 remains eligible for a later replacement instead of being treated as failed.
Releasing the session's last NAT66 listener after a terminal listener error disables NAT66 the same way; see [TCP](#tcp).

### Disabled NAT66 In NAT Mode

Four triggers disable NAT66 for a session while the app's IPv6 mode is NAT:

- the process-wide NAT66 firewall base fails to install at session start, even with no clients;
- session startup commits no TCP or UDP listener while clients are present;
- a replacement commits no TCP or UDP listener while clients are present;
- releasing the session's last NAT66 listener after terminal listener errors while clients remain.

A replacement that commits nothing because the last client left does not disable NAT66.
That is the deferred empty-client state, and a later client reactivates it.

The session then runs like System mode for IPv6.
The app sets `ipv6_block` only in Block mode, so nothing replaces the NAT66 forwarding rejects or the RA task's suppression of other downstream prefixes, both of which the disable withdrew.
If the upstream has native IPv6, Android's own IPv6 tethering can then give clients addresses whose traffic bypasses the VPN, until the session restarts.

This is a deliberate best-effort fallback rather than a fail-closed block.
It is never silent: every cause first produces a structured nonfatal report, such as `control.start_session.ipv6_nat_firewall_base`, `nat66.tcp_start`, `nat66.udp_start`, a `routing.apply*` failure, `nat66.tcp_accept`, or `nat66.udp_recv`, which the app shows as a snackbar or toast.

## Cleanup

NAT66 cleanup has two layers:

- session stop cancels runtime tasks and attempts to withdraw advertised
  prefixes;
- routing cleanup removes deterministic routes, addresses, rules, and firewall
  state.

Per-MAC runtime removal cancels that MAC's TCP tasks, UDP associations, Echo
allocations, and UDP error registrations. Its source counters stay in the
runtime's counter store until a structured traffic-counter read finds the source
inactive, as long as the runtime itself survives; that read reports them as
final and ends their counter generation. A listener recreated for the MAC after
that read counts under a new generation. A listener recreated before the next
read is still active at that read, so its counters continue in the same
generation.

The runtime and its counter store do not survive a session replacement that
removes the last MAC with a committed TCP/UDP capability while the remaining
MACs still have none, because routing then commits no NAT66 TCP/UDP capability
and the session stops NAT66. Such a replacement drops the removed MACs' unread
final counters and the unread ICMP Echo counters of remaining MACs that never
had a committed listener. Kotlin reads counters before every replacement that
removes a MAC, so the loss covers what NAT66 counted between Kotlin's read
before the replacement and the daemon applying it. Those are separate steps,
including the replacement's IPC round trip, and nothing bounds the interval
between them.

Disabling NAT66 after its last listener is released, rather than by a replacement, keeps the store past the runtime.
The next traffic-counter read reports every remaining generation once and drops the store; see [TCP](#tcp).

Reply sockets are process-owned file descriptors rather than routing or
firewall mutations. Session stop releases listener anchors and association
leases. A retained listener swaps its anchor on the first DNS query for a new
gateway after reconfiguration, while overlapping detached tasks keep their
sockets live until they finish. The last lease closes each socket, and process
death closes any remaining descriptors. The raw reply fallback socket is also a
process-owned descriptor: it closes with the last raw-reply entry, and process
death closes it. Normal stop and Clean require no additional kernel-state
cleanup for the reply socket pool.

Do not add persisted NAT66 cleanup state. If state can leak after process death,
Clean must be able to reconstruct and delete it from deterministic identifiers,
current interfaces, and the prefix seed.
