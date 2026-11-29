use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, TcpListener, UdpSocket};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::Arc;

use libc::c_int;
use socket2::SockRef;
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncReadExt, AsyncWriteExt, Interest, Ready};
use tokio::net::{
    TcpListener as TokioTcpListener, TcpStream as TokioTcpStream, UdpSocket as TokioUdpSocket,
};
use tokio::sync::{Mutex, Notify};
use tokio::{select, spawn};
use tokio_util::sync::CancellationToken;

use crate::client_listener::{
    needs_start, report_start_error, ClientListenerRuntime, ClientRuntime,
};
use crate::report;
use crate::socket::{
    is_connection_closed, is_route_unreachable, is_udp_reply_unreachable, set_nonblocking,
};
use vpnhotspotd::shared::dns_counter::DnsCounters;
use vpnhotspotd::shared::dns_wire;
use vpnhotspotd::shared::listener_error::{is_persistent_receive_error, AcceptError};
use vpnhotspotd::shared::model::{mac_string, ClientDnsPorts, Network, SessionConfig};
use vpnhotspotd::shared::proto::daemon;

pub(crate) const DNS_PORT: u16 = 53;
// android/multinetwork.h: ResNsendFlags::ANDROID_RESOLV_NO_RETRY.
const ANDROID_RESOLV_NO_RETRY: u32 = 1 << 0;
// Maximum DNS message size carried over TCP or EDNS0 UDP.
const DNS_MAX_PACKET: usize = 65_535;

pub(crate) struct Runtime {
    call_id: u64,
    downstream: String,
    reply_mark: u32,
    config: Arc<Mutex<SessionConfig>>,
    stop: CancellationToken,
    clients: HashMap<[u8; 6], ClientRuntime>,
    counters: DnsCounters,
    /// Woken by a TCP or UDP listener loop that cancelled its own listener token after a terminal
    /// error; the session owner then releases every listener runtime whose token is cancelled.
    listener_closed: Arc<Notify>,
}

struct DnsCounterContext {
    counters: DnsCounters,
    mac: [u8; 6],
}

struct DnsResponse {
    bytes: Vec<u8>,
    sent_to_resolver: bool,
    received_from_resolver: bool,
}

pub(crate) type CounterSink = DnsCounters;

impl Runtime {
    pub(crate) fn start(
        call_id: u64,
        downstream: &str,
        reply_mark: u32,
        config: Arc<Mutex<SessionConfig>>,
        stop: CancellationToken,
        initial_config: &SessionConfig,
    ) -> Self {
        let mut runtime = Self {
            call_id,
            downstream: downstream.to_owned(),
            reply_mark,
            config,
            stop,
            clients: HashMap::new(),
            counters: DnsCounters::default(),
            listener_closed: Arc::new(Notify::new()),
        };
        runtime.replace_clients(initial_config);
        runtime
    }

    pub(crate) fn replace_clients(&mut self, config: &SessionConfig) {
        let mut next_macs = Vec::new();
        for client in &config.clients {
            if !next_macs.contains(&client.mac) {
                next_macs.push(client.mac);
            }
        }
        self.clients.retain(|mac, client| {
            if next_macs.contains(mac) {
                true
            } else {
                client.cancel();
                false
            }
        });
        for mac in next_macs {
            let client = self.clients.get(&mac);
            let needs_tcp = needs_start(client.and_then(|client| client.tcp.as_ref()));
            let needs_udp = needs_start(client.and_then(|client| client.udp.as_ref()));
            let tcp = if needs_tcp { self.start_tcp(mac) } else { None };
            let udp = if needs_udp { self.start_udp(mac) } else { None };
            let client = self.clients.entry(mac).or_insert(ClientRuntime {
                tcp: None,
                udp: None,
            });
            if needs_tcp {
                client.tcp = tcp;
            }
            if needs_udp {
                client.udp = udp;
            }
        }
    }

    pub(crate) fn ports(&self) -> Vec<ClientDnsPorts> {
        self.clients
            .iter()
            .filter_map(|(&mac, client)| {
                client
                    .ports()
                    .map(|(tcp, udp)| ClientDnsPorts { mac, tcp, udp })
            })
            .collect()
    }

    pub(crate) fn retain_ports(&mut self, committed: &[ClientDnsPorts]) {
        self.clients.retain(|mac, client| {
            let committed = committed.iter().find(|ports| ports.mac == *mac);
            if committed.and_then(|ports| ports.tcp).is_none() {
                if let Some(runtime) = client.tcp.take() {
                    runtime.stop.cancel();
                }
            }
            if committed.and_then(|ports| ports.udp).is_none() {
                if let Some(runtime) = client.udp.take() {
                    runtime.stop.cancel();
                }
            }
            if client.tcp.is_some() || client.udp.is_some() {
                true
            } else {
                client.cancel();
                false
            }
        });
    }

    pub(crate) async fn listener_closed(&self) {
        self.listener_closed.notified().await;
    }

    /// Applies `ClientRuntime::release_closed` to every client. Returns whether any listener was
    /// released.
    pub(crate) fn release_closed_listeners(&mut self) -> bool {
        let mut released = false;
        self.clients.retain(|_, client| {
            released |= client.release_closed();
            client.tcp.is_some() || client.udp.is_some()
        });
        released
    }

    pub(crate) fn counter_sink(&self) -> CounterSink {
        self.counters.clone()
    }

    pub(crate) async fn counters(&self) -> Vec<daemon::TrafficCounter> {
        match self
            .counters
            .counters(&self.downstream, self.clients.keys().copied())
        {
            Ok(counters) => counters,
            Err(e) => {
                report::io("dns.counter", e);
                Vec::new()
            }
        }
    }

    fn start_tcp(&self, mac: [u8; 6]) -> Option<ClientListenerRuntime> {
        let stop = self.stop.child_token();
        match create_tcp_listener(self.reply_mark).and_then(|listener| {
            let port = listener.local_addr()?.port();
            spawn_tcp_loop(
                listener,
                self.config.clone(),
                stop.clone(),
                self.counters.clone(),
                self.listener_closed.clone(),
                mac,
            )?;
            Ok(port)
        }) {
            Ok(port) => Some(ClientListenerRuntime { port, stop }),
            Err(e) => {
                stop.cancel();
                report_start_error(
                    self.call_id,
                    "dns.tcp_start",
                    e,
                    &self.downstream,
                    Ipv4Addr::UNSPECIFIED.into(),
                    mac,
                );
                None
            }
        }
    }

    fn start_udp(&self, mac: [u8; 6]) -> Option<ClientListenerRuntime> {
        let stop = self.stop.child_token();
        match create_udp_listener(self.reply_mark).and_then(|socket| {
            let port = socket.local_addr()?.port();
            spawn_udp_loop(
                socket,
                self.config.clone(),
                stop.clone(),
                self.counters.clone(),
                self.listener_closed.clone(),
                mac,
            )?;
            Ok(port)
        }) {
            Ok(port) => Some(ClientListenerRuntime { port, stop }),
            Err(e) => {
                stop.cancel();
                report_start_error(
                    self.call_id,
                    "dns.udp_start",
                    e,
                    &self.downstream,
                    Ipv4Addr::UNSPECIFIED.into(),
                    mac,
                );
                None
            }
        }
    }
}

struct ResolverQuery {
    fd: Option<RawFd>,
}

impl ResolverQuery {
    fn finish(mut self) -> io::Result<Vec<u8>> {
        let mut rcode = 0;
        let mut response = vec![0u8; DNS_MAX_PACKET];
        let size = unsafe {
            android_res_nresult(
                self.fd.take().unwrap(),
                &mut rcode,
                response.as_mut_ptr(),
                response.len(),
            )
        };
        if size < 0 {
            Err(io::Error::from_raw_os_error(-size))
        } else {
            response.truncate(size as usize);
            Ok(response)
        }
    }
}

impl AsRawFd for ResolverQuery {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.unwrap()
    }
}

impl Drop for ResolverQuery {
    fn drop(&mut self) {
        if let Some(fd) = self.fd.take() {
            unsafe {
                android_res_cancel(fd);
            }
        }
    }
}

#[link(name = "android")]
unsafe extern "C" {
    fn android_res_nsend(network: u64, msg: *const u8, msglen: usize, flags: u32) -> c_int;
    fn android_res_nresult(fd: c_int, rcode: *mut c_int, answer: *mut u8, anslen: usize) -> c_int;
    fn android_res_cancel(nsend_fd: c_int);
}

fn create_tcp_listener(reply_mark: u32) -> io::Result<TcpListener> {
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    SockRef::from(&listener).set_mark(reply_mark)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

fn create_udp_listener(reply_mark: u32) -> io::Result<UdpSocket> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    SockRef::from(&socket).set_mark(reply_mark)?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

fn spawn_tcp_loop(
    listener: TcpListener,
    config: Arc<Mutex<SessionConfig>>,
    stop: CancellationToken,
    counters: DnsCounters,
    closed: Arc<Notify>,
    mac: [u8; 6],
) -> io::Result<()> {
    let listener = TokioTcpListener::from_std(listener)?;
    spawn(async move {
        loop {
            select! {
                biased;
                _ = stop.cancelled() => break,
                accepted = listener.accept() => match accepted {
                    Ok((socket, _)) => {
                        let config = config.clone();
                        let counters = counters.clone();
                        let connection_stop = stop.child_token();
                        spawn(async move {
                            select! {
                                biased;
                                _ = connection_stop.cancelled() => {}
                                result = async {
                                    let snapshot = config.lock().await.clone();
                                    handle_tcp_connection_counted(socket, snapshot, counters, mac).await
                                } => if let Err(e) = result {
                                    if is_connection_closed(&e) {
                                        report::stderr!("dns tcp connection closed: {e}");
                                    } else if is_route_unreachable(&e) {
                                        report::stderr!("dns tcp connection unreachable: {e}");
                                    } else {
                                        report::io("dns.tcp_connection", e);
                                    }
                                }
                            }
                        });
                    }
                    Err(e) => {
                        if stop.is_cancelled() {
                            break;
                        }
                        let class = AcceptError::classify(&e);
                        if class == AcceptError::Transient {
                            continue;
                        }
                        let listening = SockRef::from(&listener).is_listener();
                        let terminal = class.ends_loop(&listening);
                        report::io_with_details(
                            "dns.tcp_accept",
                            e,
                            [
                                ("mac", mac_string(&mac)),
                                (
                                    "so_acceptconn",
                                    match listening {
                                        Ok(listening) => listening.to_string(),
                                        Err(e) => format!("unavailable: {e}"),
                                    },
                                ),
                            ],
                        );
                        if terminal {
                            // The cancelled token tells the session owner to release this
                            // listener and withdraw its redirect and direct-port guard.
                            stop.cancel();
                            closed.notify_one();
                            break;
                        }
                    }
                }
            }
        }
    });
    Ok(())
}

async fn handle_tcp_connection_counted(
    socket: TokioTcpStream,
    config: SessionConfig,
    counters: DnsCounters,
    mac: [u8; 6],
) -> io::Result<()> {
    handle_tcp_connection_counted_with_sink(socket, config, counters, mac).await
}

pub(crate) async fn handle_tcp_connection_counted_with_sink(
    socket: TokioTcpStream,
    config: SessionConfig,
    counters: CounterSink,
    mac: [u8; 6],
) -> io::Result<()> {
    handle_tcp_connection_inner(socket, config, Some(DnsCounterContext { counters, mac })).await
}

async fn handle_tcp_connection_inner(
    mut socket: TokioTcpStream,
    config: SessionConfig,
    counter: Option<DnsCounterContext>,
) -> io::Result<()> {
    loop {
        let mut header = [0u8; 2];
        match socket.read_exact(&mut header).await {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        }
        let length = u16::from_be_bytes(header) as usize;
        let mut query = vec![0u8; length];
        socket.read_exact(&mut query).await?;
        let Some(response) = resolve_or_error(&config, &query).await else {
            continue;
        };
        if let Some(counter) = counter.as_ref() {
            if let Err(e) = counter.counters.add_exchange(
                counter.mac,
                query.len(),
                response.bytes.len(),
                response.sent_to_resolver,
                response.received_from_resolver,
            ) {
                report::io("dns.counter", e);
            }
        }
        socket
            .write_all(&(response.bytes.len() as u16).to_be_bytes())
            .await?;
        socket.write_all(&response.bytes).await?;
        socket.flush().await?;
    }
}

fn spawn_udp_loop(
    socket: UdpSocket,
    config: Arc<Mutex<SessionConfig>>,
    stop: CancellationToken,
    counters: DnsCounters,
    closed: Arc<Notify>,
    mac: [u8; 6],
) -> io::Result<()> {
    let socket = Arc::new(TokioUdpSocket::from_std(socket)?);
    spawn(async move {
        let mut buffer = [0u8; 65535];
        loop {
            select! {
                biased;
                _ = stop.cancelled() => break,
                received = socket.recv_from(&mut buffer) => match received {
                    Ok((size, source)) => {
                        let snapshot = config.lock().await.clone();
                        let query = buffer[..size].to_vec();
                        let socket = socket.clone();
                        let query_stop = stop.child_token();
                        let counters = counters.clone();
                        spawn(async move {
                            select! {
                                biased;
                                _ = query_stop.cancelled() => {}
                                response = resolve_or_error(&snapshot, &query) => {
                                    if let Some(response) = response {
                                        if let Err(e) = counters.add_exchange(
                                            mac,
                                            query.len(),
                                            response.bytes.len(),
                                            response.sent_to_resolver,
                                            response.received_from_resolver,
                                        ) {
                                            report::io("dns.counter", e);
                                        }
                                        if let Err(e) = socket.send_to(&response.bytes, source).await {
                                            if is_udp_reply_unreachable(&e) {
                                                report::stderr!(
                                                    "dns udp response dropped: source={source}: {e}"
                                                );
                                            } else {
                                                let mut details = vec![("source", source.to_string())];
                                                // Temporary diagnostics, sampled after the failure as context
                                                // (not proof) to tell a full conntrack table from an external
                                                // firewall drop before deciding whether to demote this report.
                                                if e.raw_os_error() == Some(libc::EPERM) {
                                                    for key in ["nf_conntrack_count", "nf_conntrack_max"] {
                                                        let path = format!("/proc/sys/net/netfilter/{key}");
                                                        details.push((
                                                            key,
                                                            match tokio::fs::read_to_string(path).await {
                                                                Ok(value) => value.trim().to_owned(),
                                                                Err(e) => format!("unavailable: {e}"),
                                                            },
                                                        ));
                                                    }
                                                }
                                                report::io_with_details("dns.udp_response", e, details);
                                            }
                                        }
                                    }
                                }
                            }
                        });
                    },
                    Err(e) => {
                        let terminal = is_persistent_receive_error(&e);
                        report::io_with_details("dns.udp_recv", e, [("mac", mac_string(&mac))]);
                        if terminal {
                            stop.cancel();
                            closed.notify_one();
                            break;
                        }
                    }
                }
            };
        }
    });
    Ok(())
}

async fn resolve_query_accounted(
    config: &SessionConfig,
    query: &[u8],
) -> (io::Result<Vec<u8>>, bool) {
    if let Some(primary) = config.primary_network {
        return query_network(primary, query).await;
    }
    if let Some(fallback) = config.fallback_network {
        return query_network(fallback, query).await;
    }
    (
        Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "no DNS upstream",
        )),
        false,
    )
}

async fn resolve_or_error(config: &SessionConfig, query: &[u8]) -> Option<DnsResponse> {
    let (result, sent_to_resolver) = resolve_query_accounted(config, query).await;
    match result {
        Ok(response) => Some(DnsResponse {
            bytes: response,
            sent_to_resolver,
            received_from_resolver: true,
        }),
        Err(e) => {
            if !matches!(
                e.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::NotConnected
            ) {
                report::stderr!("dns resolve failed: {e}");
            }
            dns_wire::servfail_response(query).map(|response| DnsResponse {
                bytes: response,
                sent_to_resolver,
                received_from_resolver: false,
            })
        }
    }
}

pub(crate) async fn resolve_or_error_counted(
    config: &SessionConfig,
    query: &[u8],
    counters: &CounterSink,
    mac: [u8; 6],
) -> Option<Vec<u8>> {
    let response = resolve_or_error(config, query).await?;
    if let Err(e) = counters.add_exchange(
        mac,
        query.len(),
        response.bytes.len(),
        response.sent_to_resolver,
        response.received_from_resolver,
    ) {
        report::io("dns.counter", e);
    }
    Some(response.bytes)
}

async fn query_network(network: Network, query: &[u8]) -> (io::Result<Vec<u8>>, bool) {
    let fd = unsafe {
        android_res_nsend(
            network,
            query.as_ptr(),
            query.len(),
            ANDROID_RESOLV_NO_RETRY,
        )
    };
    if fd < 0 {
        return (Err(io::Error::from_raw_os_error(-fd)), false);
    }
    let fd = ResolverQuery { fd: Some(fd) };
    if let Err(e) = set_nonblocking(fd.as_raw_fd()) {
        return (Err(e), true);
    }
    // SAFETY: ResolverQuery owns the fd until finish() or Drop, and as_raw_fd() never changes.
    let fd = match unsafe { AsyncFd::register(fd) } {
        Ok(fd) => fd,
        Err(e) => return (Err(e.into()), true),
    };
    (read_resolver_result(fd).await, true)
}

async fn read_resolver_result(fd: AsyncFd<ResolverQuery>) -> io::Result<Vec<u8>> {
    // android_res_nresult is the public result reader/closer, but it performs synchronous reads.
    // dnsproxyd's resnsend handler writes one result and then drops the client socket, so wait for
    // peer close before handing the nonblocking fd back to the NDK reader.
    loop {
        let mut ready = fd.ready(Interest::READABLE | Interest::ERROR).await?;
        let state = ready.ready();
        if state.is_read_closed() || state.is_error() {
            drop(ready);
            return fd.into_inner().finish();
        }
        ready.clear_ready_matching(Ready::READABLE);
    }
}
