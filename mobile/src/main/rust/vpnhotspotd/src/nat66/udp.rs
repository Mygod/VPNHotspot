use std::collections::HashMap;
use std::io;
use std::net::{SocketAddr, SocketAddrV6, UdpSocket};
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::time::Instant;

use tokio::io::Interest;
use tokio::net::UdpSocket as TokioUdpSocket;
use tokio::sync::mpsc;
use tokio::{select, spawn};
use tokio_util::sync::CancellationToken;

use super::{sleep_until_deadline, IDLE_TIMEOUT};
use crate::dns::{resolve_or_error_counted, DNS_PORT};
use crate::nat66::icmp;
use crate::upstream::{connect_udp, is_selected_network_missing, UpstreamConnectError};
use crate::{
    report,
    socket::{is_kernel_icmp_error, is_route_unreachable},
};
use vpnhotspotd::shared::icmp_nat::{is_special_destination, nat66_hop_limit, Nat66HopLimit};
use vpnhotspotd::shared::listener_error::is_persistent_receive_error;
use vpnhotspotd::shared::model::{mac_string, select_upstream_network, SelectedNetwork};
use vpnhotspotd::shared::nat66_counter::{Nat66CounterSource, Nat66Counters};

mod icmp_error;
mod raw_reply;
mod reply_socket;
mod socket_io;

use icmp_error::send_packet_too_big as send_udp_packet_too_big;
pub(super) use reply_socket::ReplySocketPool;
use reply_socket::{
    report_send_response_error, send_response, ReplySocketLease, SendResponseError,
};
use socket_io::{enable_recv_hop_limit, forward_udp_datagram, recv_packet, UdpForwardResult};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct AssociationKey {
    client: SocketAddrV6,
    destination: SocketAddrV6,
}

struct UdpAssociation {
    id: u64,
    socket: Arc<TokioUdpSocket>,
    icmp_errors: Option<icmp::UdpErrorRegistration>,
    last_active: Instant,
    stop: CancellationToken,
}

enum UdpAssociationEvent {
    Active(AssociationKey, u64),
    Closed(AssociationKey, u64),
}

struct AssociationTask {
    key: AssociationKey,
    mac: [u8; 6],
    downstream: String,
    id: u64,
    socket: Arc<TokioUdpSocket>,
    counters: Nat66Counters,
    reply_socket: ReplySocketLease,
    icmp_errors_registered: bool,
    stop: CancellationToken,
    association_event_tx: mpsc::UnboundedSender<UdpAssociationEvent>,
}

pub(super) fn spawn_loop(
    runtime: &super::Runtime,
    listener: UdpSocket,
    stop: CancellationToken,
    mac: [u8; 6],
) -> io::Result<()> {
    let super::ProcessResources {
        icmp: icmp_dispatcher,
        reply_sockets,
    } = runtime.resources.clone();
    if let Err(e) = enable_recv_hop_limit(&listener) {
        report::io("nat66.udp_hop_limit_setup", e);
    }
    let listener = TokioUdpSocket::from_std(listener)?;
    let config = runtime.shared.clone();
    let counters = runtime.counters.clone();
    let dns = runtime.dns.clone();
    let closed = runtime.listener_closed.clone();
    spawn(async move {
        let listener_fd = listener.as_raw_fd();
        let mut retained_dns = None::<ReplySocketLease>;
        let mut associations = HashMap::<AssociationKey, UdpAssociation>::new();
        let (association_event_tx, mut association_event_rx) = mpsc::unbounded_channel();
        let mut next_association_id = 0u64;
        let mut buffer = [0u8; 65535];
        let handle_association_event =
            |associations: &mut HashMap<AssociationKey, UdpAssociation>, event| match event {
                UdpAssociationEvent::Active(key, id) => {
                    if let Some(association) = associations.get_mut(&key) {
                        if association.id == id {
                            association.last_active = Instant::now();
                        }
                    }
                }
                UdpAssociationEvent::Closed(key, id) => {
                    let remove = associations
                        .get(&key)
                        .is_some_and(|association| association.id == id);
                    if remove {
                        if let Some(association) = associations.remove(&key) {
                            association.stop.cancel();
                        }
                    }
                }
            };
        'listener: loop {
            while let Ok(event) = association_event_rx.try_recv() {
                handle_association_event(&mut associations, event);
            }
            let now = Instant::now();
            associations.retain(|_, association| {
                let active = now.duration_since(association.last_active) < IDLE_TIMEOUT;
                if !active {
                    association.stop.cancel();
                }
                active
            });
            let next_expiry = associations
                .values()
                .map(|association| association.last_active + IDLE_TIMEOUT)
                .min();

            select! {
                biased;
                _ = stop.cancelled() => break,
                _ = sleep_until_deadline(next_expiry) => {}
                event = association_event_rx.recv() => match event {
                    Some(event) => handle_association_event(&mut associations, event),
                    None => break,
                },
                ready = listener.readable() => {
                    if let Err(e) = ready {
                        report::io("nat66.udp_readable", e);
                        break;
                    }
                    loop {
                        match listener.try_io(Interest::READABLE, || recv_packet(listener_fd, &mut buffer)) {
                            Ok((size, client, destination, hop_limit)) => {
                                let activity = Instant::now();
                                let snapshot = config.lock().await.clone();
                                let Some(ipv6_nat) = snapshot.ipv6_nat.as_ref() else {
                                    continue;
                                };
                                if *destination.ip() == ipv6_nat.gateway.address() && destination.port() == DNS_PORT {
                                    let query = buffer[..size].to_vec();
                                    let reply_socket = match retained_dns.as_ref() {
                                        Some(retained) if retained.source() == destination => {
                                            retained.try_clone().map_err(SendResponseError::from)
                                        }
                                        _ => reply_sockets
                                            .lease(destination)
                                            .map_err(SendResponseError::from)
                                            .and_then(|retained| {
                                                retained.prepare()?;
                                                let query = retained.try_clone()?;
                                                retained_dns = Some(retained);
                                                Ok(query)
                                            }),
                                    };
                                    let reply_socket = match reply_socket {
                                        Ok(socket) => socket,
                                        Err(e) => {
                                            report_send_response_error(
                                                "nat66.dns_udp_reply_socket",
                                                e,
                                                mac,
                                                client,
                                                destination,
                                                &snapshot.downstream,
                                            );
                                            continue;
                                        }
                                    };
                                    let query_stop = stop.child_token();
                                    let dns = dns.clone();
                                    spawn(async move {
                                        select! {
                                            biased;
                                            _ = query_stop.cancelled() => {}
                                            response = resolve_or_error_counted(&snapshot, &query, &dns, mac) => {
                                                if let Some(response) = response {
                                                    if let Err(e) = send_response(
                                                        &reply_socket,
                                                        client,
                                                        &response,
                                                    ).await {
                                                        report_send_response_error(
                                                            "nat66.dns_udp_response",
                                                            e,
                                                            mac,
                                                            client,
                                                            destination,
                                                            &snapshot.downstream,
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    });
                                    continue;
                                }
                                if is_special_destination(*destination.ip()) {
                                    continue;
                                }
                                let downstream_hop_limit = match hop_limit {
                                    Some(hop_limit) => hop_limit,
                                    None => {
                                        report::message(
                                            "nat66.udp_hop_limit_missing",
                                            "missing downstream hop limit",
                                            "InvalidData",
                                        );
                                        continue;
                                    }
                                };
                                let upstream_hop_limit = match nat66_hop_limit(Some(downstream_hop_limit)) {
                                    Nat66HopLimit::Expired => {
                                        if let Err(e) = icmp::send_udp_time_exceeded(
                                            &snapshot.downstream,
                                            snapshot.reply_mark,
                                            ipv6_nat.gateway.address(),
                                            client,
                                            destination,
                                            downstream_hop_limit,
                                            &buffer[..size],
                                        ).await {
                                            report::io_with_details(
                                                "nat66.udp_time_exceeded",
                                                e,
                                                [
                                                    ("mac", mac_string(&mac)),
                                                    ("client", client.to_string()),
                                                    ("destination", destination.to_string()),
                                                ],
                                            );
                                        }
                                        continue;
                                    }
                                    Nat66HopLimit::Forward(hop_limit) => hop_limit,
                                    Nat66HopLimit::Missing => continue,
                                };
                                let selection = match select_upstream_network(&snapshot, *destination.ip()) {
                                    Some(selection) => selection,
                                    None => continue,
                                };
                                let key = AssociationKey { client, destination };
                                if let Some((socket, icmp_errors_registered)) = associations
                                    .get(&key)
                                    .map(|association| {
                                        (
                                            association.socket.clone(),
                                            association.icmp_errors.is_some(),
                                        )
                                    })
                                {
                                    match forward_udp_datagram(
                                        &socket,
                                        upstream_hop_limit,
                                        &buffer[..size],
                                        client,
                                        destination,
                                        icmp_errors_registered,
                                    ) {
                                        UdpForwardResult::Sent => {
                                            if let Err(e) = counters.add_sent_packet(
                                                mac,
                                                Nat66CounterSource::Udp,
                                                size,
                                            ) {
                                                report::io("nat66.udp_counter", e);
                                            }
                                            if let Some(association) = associations.get_mut(&key) {
                                                association.last_active = activity;
                                            }
                                        }
                                        UdpForwardResult::Dropped => {}
                                        UdpForwardResult::PacketTooBig(mtu) => {
                                            send_udp_packet_too_big(
                                                icmp::UdpErrorContext {
                                                    downstream: snapshot.downstream.clone(),
                                                    reply_mark: snapshot.reply_mark,
                                                    gateway: ipv6_nat.gateway.address(),
                                                    client,
                                                    client_mac: mac,
                                                    destination,
                                                    counters: counters.clone(),
                                                },
                                                mtu,
                                                downstream_hop_limit,
                                                &buffer[..size],
                                            )
                                            .await;
                                        }
                                        UdpForwardResult::Failed => {
                                            if let Some(association) = associations.remove(&key) {
                                                association.stop.cancel();
                                            }
                                        }
                                    }
                                    continue;
                                }
                                let upstream = match connect_udp(selection.network, destination).await {
                                    Ok(socket) => socket,
                                    Err(UpstreamConnectError::Setup(e)) if is_selected_network_missing(&e) => {
                                        log_connection_error("setup", mac, client, destination, selection, &e);
                                        continue;
                                    }
                                    Err(UpstreamConnectError::Connect(e)) if is_route_unreachable(&e) || e.raw_os_error() == Some(libc::EADDRNOTAVAIL) => {
                                        log_connection_error("connect", mac, client, destination, selection, &e);
                                        continue;
                                    }
                                    Err(UpstreamConnectError::Setup(e) | UpstreamConnectError::Connect(e)) => {
                                        report::io_with_details(
                                            "nat66.udp_connect",
                                            e,
                                            [
                                                ("mac", mac_string(&mac)),
                                                ("client", client.to_string()),
                                                ("destination", destination.to_string()),
                                                ("network", selection.network.to_string()),
                                                ("role", format!("{:?}", selection.role)),
                                            ],
                                        );
                                        continue;
                                    }
                                };
                                let reply_socket = match reply_sockets.lease(destination) {
                                    Ok(socket) => socket,
                                    Err(e) => {
                                        report::io_with_details(
                                            "nat66.udp_reply_reserve",
                                            e,
                                            [
                                                ("mac", mac_string(&mac)),
                                                ("client", client.to_string()),
                                                ("destination", destination.to_string()),
                                            ],
                                        );
                                        continue;
                                    }
                                };
                                let icmp_errors = match upstream.local_addr() {
                                    Ok(SocketAddr::V6(source)) => {
                                        match icmp_dispatcher.register_udp_error(
                                            selection.network,
                                            source,
                                            destination,
                                            icmp::UdpErrorContext {
                                                downstream: snapshot.downstream.clone(),
                                                reply_mark: snapshot.reply_mark,
                                                gateway: ipv6_nat.gateway.address(),
                                                client,
                                                client_mac: mac,
                                                destination,
                                                counters: counters.clone(),
                                            },
                                        ) {
                                            Ok(registration) => Some(registration),
                                            Err(e) => {
                                                report::io_with_details(
                                                    "nat66.udp_icmp_register",
                                                    e,
                                                    [
                                                        ("mac", mac_string(&mac)),
                                                        ("client", client.to_string()),
                                                        ("destination", destination.to_string()),
                                                    ],
                                                );
                                                None
                                            }
                                        }
                                    }
                                    Ok(SocketAddr::V4(_)) => {
                                        report::message(
                                            "nat66.udp_icmp_register",
                                            "unexpected IPv4 upstream socket address",
                                            "InvalidData",
                                        );
                                        None
                                    }
                                    Err(e) => {
                                        report::io_with_details(
                                            "nat66.udp_icmp_register",
                                            e,
                                            [
                                                ("mac", mac_string(&mac)),
                                                ("client", client.to_string()),
                                                ("destination", destination.to_string()),
                                            ],
                                        );
                                        None
                                    }
                                };
                                let icmp_errors_registered = icmp_errors.is_some();
                                let upstream = Arc::new(upstream);
                                match forward_udp_datagram(
                                    &upstream,
                                    upstream_hop_limit,
                                    &buffer[..size],
                                    client,
                                    destination,
                                    icmp_errors_registered,
                                ) {
                                    UdpForwardResult::Sent => {
                                        if let Err(e) = counters.add_sent_packet(
                                            mac,
                                            Nat66CounterSource::Udp,
                                            size,
                                        ) {
                                            report::io("nat66.udp_counter", e);
                                        }
                                    }
                                    UdpForwardResult::Dropped | UdpForwardResult::Failed => continue,
                                    UdpForwardResult::PacketTooBig(mtu) => {
                                        send_udp_packet_too_big(
                                            icmp::UdpErrorContext {
                                                downstream: snapshot.downstream.clone(),
                                                reply_mark: snapshot.reply_mark,
                                                gateway: ipv6_nat.gateway.address(),
                                                client,
                                                client_mac: mac,
                                                destination,
                                                counters: counters.clone(),
                                            },
                                            mtu,
                                            downstream_hop_limit,
                                            &buffer[..size],
                                        )
                                        .await;
                                        continue;
                                    }
                                }
                                let association_stop = stop.child_token();
                                let association_id = next_association_id;
                                next_association_id = next_association_id.wrapping_add(1);
                                spawn(AssociationTask {
                                    key,
                                    mac,
                                    downstream: snapshot.downstream.clone(),
                                    id: association_id,
                                    socket: upstream.clone(),
                                    counters: counters.clone(),
                                    reply_socket,
                                    icmp_errors_registered,
                                    stop: association_stop.clone(),
                                    association_event_tx: association_event_tx.clone(),
                                }.run());
                                associations.insert(
                                    key,
                                    UdpAssociation {
                                        id: association_id,
                                        socket: upstream,
                                        icmp_errors,
                                        last_active: activity,
                                        stop: association_stop,
                                    },
                                );
                            }
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                            Err(e) => {
                                let terminal = is_persistent_receive_error(&e);
                                report::io_with_details(
                                    "nat66.udp_recv",
                                    e,
                                    [("mac", mac_string(&mac))],
                                );
                                if terminal {
                                    // As in the TCP accept loop: the cancelled token tells the
                                    // session owner to release this listener and withdraw its
                                    // TPROXY rule.
                                    stop.cancel();
                                    closed.notify_one();
                                    break 'listener;
                                }
                                break;
                            }
                        }
                    }
                }
            }
        }
        for association in associations.values() {
            association.stop.cancel();
        }
    });
    Ok(())
}

fn log_connection_error(
    operation: &str,
    mac: [u8; 6],
    client: SocketAddrV6,
    destination: SocketAddrV6,
    selection: SelectedNetwork,
    error: &io::Error,
) {
    report::stdout!(
        "udp proxy {operation} failed: mac={} client={client} destination={destination} network={} role={:?}: {error}",
        mac_string(&mac), selection.network, selection.role
    );
}

impl AssociationTask {
    async fn run(self) {
        let mut buffer = [0u8; 65535];
        loop {
            select! {
                biased;
                _ = self.stop.cancelled() => break,
                result = self.socket.recv(&mut buffer) => match result {
                    Ok(size) => {
                        if let Err(e) = self.counters.add_received_packet(
                            self.mac,
                            Nat66CounterSource::Udp,
                            size,
                        ) {
                            report::io("nat66.udp_counter", e);
                        }
                        if let Err(e) = send_response(
                            &self.reply_socket,
                            self.key.client,
                            &buffer[..size],
                        ).await {
                            report_send_response_error(
                                "nat66.udp_response",
                                e,
                                self.mac,
                                self.key.client,
                                self.key.destination,
                                &self.downstream,
                            );
                            break;
                        }
                        self.report_active();
                    }
                    Err(e) if self.icmp_errors_registered && is_kernel_icmp_error(&e) => continue,
                    Err(e) => {
                        report::io_with_details(
                            "nat66.udp_upstream_recv",
                            e,
                            [
                                ("mac", mac_string(&self.mac)),
                                ("client", self.key.client.to_string()),
                                ("destination", self.key.destination.to_string()),
                            ],
                        );
                        break;
                    }
                }
            }
        }
        let cancelled = self.stop.is_cancelled();
        self.stop.cancel();
        if self
            .association_event_tx
            .send(UdpAssociationEvent::Closed(self.key, self.id))
            .is_err()
            && !cancelled
        {
            report::message(
                "nat66.udp_association_closed",
                "association event receiver closed",
                "ChannelClosed",
            );
        }
    }

    fn report_active(&self) {
        if self
            .association_event_tx
            .send(UdpAssociationEvent::Active(self.key, self.id))
            .is_err()
            && !self.stop.is_cancelled()
        {
            report::message(
                "nat66.udp_association_active",
                "association event receiver closed",
                "ChannelClosed",
            );
        }
    }
}
