# DNS

The DNS runtime is per session. It owns per-MAC daemon listeners for downstream
DNS and the handoff to Android's resolver API. Routing owns how downstream
packets reach those listeners.

## Listener Ownership

[`dns::Runtime::start`](../../mobile/src/main/rust/vpnhotspotd/src/dns.rs)
attempts to bind TCP and UDP listeners on ephemeral ports for each allowed
client MAC. Each MAC/protocol listener is an independent best-effort
capability. A listener that starts publishes its port to routing; a listener
that fails is reported as a structured nonfatal with downstream, MAC, and
protocol, and that MAC/protocol DNS redirect is omitted from routing.

Routing redirects downstream IPv4 DNS with MAC-matched DNAT rules to the
ephemeral ports that exist. Each redirected port also has a `filter INPUT`
guard: packets are allowed to reach the listener only when conntrack says the
original destination was the downstream gateway on port 53. Direct connections
to another client's listener port are rejected before the daemon accepts them.
Packets still addressed to the downstream gateway on port 53 are rejected in
`filter INPUT`, so blocked clients and missing capability cases do not fall
through to an accidental local DNS service.

NAT66 TCP and UDP also special-case DNS to the NAT66 gateway on port 53 and
call the same DNS handlers from the per-MAC NAT66 listener context. This keeps
resolver selection, MAC attribution, accounting, and DNS response generation in
one runtime instead of duplicating DNS behavior in NAT66.

## Config Snapshots

The DNS runtime receives the shared session config. For each query or TCP
connection, it clones a snapshot before resolving. That snapshot determines the
primary and fallback Android networks used for resolver calls.

Current selection is simple:

1. use `primary_network` when present;
2. otherwise use `fallback_network` when present;
3. otherwise return a DNS failure.

DNS does not hold the config mutex while waiting for Android resolver results.
The selected network is internal resolver state; DNS counters are not persisted
by actual upstream interface.

## Resolver Handoff

DNS queries are sent through bionic's Android resolver API:

- `android_res_nsend` starts a one-shot query on the selected Android network;
- `android_res_nresult` reads and closes the result;
- `android_res_cancel` is used if the query object is dropped before finish.

`android_res_nsend` returns a file descriptor. The daemon sets it nonblocking
and wraps it in `AsyncFd`. The daemon waits for the resolver-side socket to
become readable and then for EOF before calling `android_res_nresult`.

This shape exists because `android_res_nresult` is the public result
reader/closer. The root README records the platform assumption: the resolver
service writes the complete result before returning and closes the socket when
the result is ready, so the daemon can stay nonblocking while still using the
public result API.

DNS accounting counts the DNS payload bytes handed to `android_res_nsend` and
the response bytes returned by `android_res_nresult`. It does not try to account
for Android's physical DNS transport, DNS-over-TLS, packet headers, or resolver
retransmits.

Locally generated DNS errors are client responses, not resolver responses. If
no resolver query is handed to Android, the daemon returns the client-visible
error without increasing DNS counters. If `android_res_nsend` accepts a query
but no resolver response is returned, only the sent query side is counted.

## TCP DNS

TCP DNS accepts normal DNS-over-TCP framing:

- read a two-byte length;
- read exactly that many query bytes;
- resolve the query through the selected Android network;
- write a two-byte response length and response bytes.

Each framed query and framed response is one DNS TCP accounting unit. DNS TCP
does not try to infer lower-layer TCP packet counts.

Unexpected EOF while reading the next frame ends the connection cleanly.
Host- or network-unreachable response writes are treated as downstream
reachability churn and logged. Other I/O failures are returned to the
connection task.

## UDP DNS

UDP DNS reads one datagram, clones the config snapshot, and resolves the query
in a child task. If resolution succeeds, the response is sent back to the
datagram source. Host- or network-unreachable reply sends are treated as
downstream reachability churn and logged with source context. Other send
failures are reported with source context.
When the send fails with `EPERM`, the `dns.udp_response` report also carries `nf_conntrack_count` and `nf_conntrack_max` details read from `/proc/sys/net/netfilter/` at report time, or `unavailable: <error>` when a file cannot be read, for example because conntrack is not loaded.
These temporary, read-only diagnostics are post-failure context for telling a full connection-tracking table from an external netfilter drop before deciding whether to demote this report, not proof: they are sampled after the failure, when the kernel may already have released entries.

The UDP listener intentionally does not serialize all queries through one
worker. Each query has its own child task tied to the session stop token.
Each query datagram and response datagram is one DNS UDP accounting unit.

## Failure Semantics

Resolver failure normally returns a SERVFAIL response when the query can be
parsed enough to build one. If a SERVFAIL response cannot be generated, the
query is dropped.

Unexpected per-query resolver failures are logged but do not stop the DNS
runtime. Routine resolver unavailability, such as no selected upstream network
or an Android resolver timeout, returns SERVFAIL when possible without emitting
one stderr log per query. Listener setup failures do not stop the session.
Routing omits the missing DNS redirect, so normal IP traffic and manually
configured downstream DNS can still work.

Per-MAC listener setup and routing failures remove only that MAC/protocol DNS capability.
If a listener was staged but routing did not commit the matching MAC redirect and direct-port guard, the staged listener is cancelled before the session publishes committed capabilities.
A TCP listener accept failure after cancellation is treated as teardown; transient active-listener accept failures are retried.
Some accept errors repeat without waiting, and retrying them would spin; [Errors](errors.md#tcp-accept-loops) lists them and explains why.
They are:

- `EINVAL` once `SO_ACCEPTCONN` no longer reads true, because the socket has left `TCP_LISTEN` and can never accept again;
- descriptor or memory exhaustion: `EMFILE`, `ENFILE`, or `ENOMEM`;
- an LSM denial: `EACCES` or `EPERM`.

On such an error the TCP loop reports `dns.tcp_accept` once, including the `SO_ACCEPTCONN` read (or its error) as `so_acceptconn`, and exits.
`EMFILE` is per process, so it can end every TCP DNS listener at once.

The UDP loop ends the same way on `EACCES` or `EPERM` from a receive, an LSM denial that leaves the datagram queued, and reports `dns.udp_recv` once.
Other UDP receive errors consume their datagram, so they are reported and the loop keeps receiving.
NAT66 listeners share this classification.

An ending loop cancels its own listener token and wakes the DNS runtime's listener-closed `Notify`.
The session-control task, which already orders replacement, counter reads, and stop, waits on it.
It drops every DNS listener runtime whose token is cancelled and reconciles routing without those ports.
That deletes the MAC/protocol redirect and its direct-port guard; see [routing](routing.md#closed-daemon-listener-withdrawal).
The same ordering and race rules as the [NAT66 release](nat66.md#tcp) apply.
A client removed in the meantime leaves nothing to release, and a newer listener for the same MAC has a fresh token.
A replacement handled before the release treats the cancelled runtime as absent and starts the successor at once, so the release then finds nothing to drop.

DNS over that protocol for that client then stops.
Its new queries to the gateway hit the gateway DNS denial rules and are rejected, not redirected to a released port, and the interface-wide direct-port `REJECT` no longer catches an unrelated socket that later gets that port.
This covers new flows only.
A UDP flow that conntrack already translated to the released port keeps that translation until its conntrack entry expires, because deleting the DNAT rule does not remove existing entries, so its packets still go to the released port; see [routing](routing.md#closed-daemon-listener-withdrawal).
The other protocol's DNS listener is unaffected.
The next replacement (any client or config update from the app) starts a new listener for that MAC/protocol through the same path that retries a failed listener start.
DNS counters are kept per MAC, so they end their [counter generation](traffic.md#counter-generations) only when the MAC has no DNS listener left at a read.
