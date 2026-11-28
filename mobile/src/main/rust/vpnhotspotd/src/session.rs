use std::future::pending;
use std::io;
use std::sync::Arc;

use rtnetlink::MulticastGroup;
use tokio::select;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::{dns, downstream, nat66, netlink, report, routing};
use vpnhotspotd::shared::downstream::DownstreamIpv4;
use vpnhotspotd::shared::model::{
    has_client_scoped_ipv6_nat_demand, should_disable_uncommitted_ipv6_nat, Ipv6NatPorts,
    SessionConfig, SessionPorts,
};
use vpnhotspotd::shared::nat66_counter::Nat66Counters;
use vpnhotspotd::shared::protocol::{daemon_io_error_report_with_details, IoResultReportExt};

/// What [`Session::next_event`] woke for.
pub(crate) enum SessionEvent {
    LocalIpv6Changed(io::Result<()>),
    ListenerClosed,
}

pub(crate) struct Session {
    call_id: u64,
    config: Arc<Mutex<SessionConfig>>,
    dns: dns::Runtime,
    nat66: Option<nat66::Runtime>,
    /// Counter store of a NAT66 runtime that releasing its last listener stopped. The next
    /// traffic counter read returns its final counters once and drops it, as removed per-MAC
    /// sources are retired, because that asynchronous stop has no preceding app counter read.
    retired_nat66_counters: Option<Nat66Counters>,
    nat66_resources: nat66::ProcessResources,
    routing: routing::Runtime,
    downstream_ipv4: DownstreamIpv4,
    stop: CancellationToken,
}

impl Session {
    pub(crate) async fn start(
        call_id: u64,
        mut config: SessionConfig,
        nat66_resources: nat66::ProcessResources,
        cancel: &CancellationToken,
    ) -> io::Result<Self> {
        let stop = CancellationToken::new();
        let mut downstream_events =
            netlink::EventConnection::new(&[MulticastGroup::Link, MulticastGroup::Ipv4Ifaddr])
                .with_report_context("session.downstream_ipv4.events")?;
        let mut routing_netlink = netlink::RequestConnection::new()
            .with_report_context("session.downstream_ipv4.netlink")?;
        let (downstream_index, downstream_ipv4) = downstream::wait_ipv4(
            &mut routing_netlink,
            &mut downstream_events,
            &config.downstream,
            cancel,
        )
        .await?;
        drop(downstream_events);
        let shared = Arc::new(Mutex::new(config.clone()));
        let mut dns = dns::Runtime::start(
            call_id,
            &config.downstream,
            config.reply_mark,
            shared.clone(),
            stop.clone(),
            &config,
        );
        let mut nat66 = nat66::Runtime::start(
            call_id,
            &config,
            shared.clone(),
            stop.child_token(),
            dns.counter_sink(),
            &mut routing_netlink,
            nat66_resources.clone(),
        )
        .await;
        if nat66.is_none() && has_client_scoped_ipv6_nat_demand(&config) {
            config.ipv6_nat = None;
            shared.lock().await.ipv6_nat = None;
        }
        let candidate_ports = SessionPorts {
            dns: dns.ports(),
            ipv6_nat: candidate_ipv6_nat_ports(&config, nat66.as_ref()),
        };
        let (mut routing, mut committed_ports) = routing::Runtime::start(
            call_id,
            &config,
            downstream_ipv4,
            downstream_index,
            candidate_ports,
            routing_netlink,
        )
        .await;
        dns.retain_ports(&committed_ports.dns);
        if let Some(nat66) = nat66.as_mut() {
            nat66.retain_ports(committed_ports.ipv6_nat.as_ref());
        }
        if should_disable_uncommitted_ipv6_nat(&config, &committed_ports) {
            let previous = config.clone();
            config.ipv6_nat = None;
            shared.lock().await.ipv6_nat = None;
            committed_ports.ipv6_nat = None;
            committed_ports = routing
                .replace(&previous, &config, downstream_ipv4, committed_ports)
                .await?;
            dns.retain_ports(&committed_ports.dns);
            if let Some(nat66) = nat66.take() {
                nat66
                    .stop(routing.request_connection(), &previous, true)
                    .await;
            }
        }
        Ok(Self {
            call_id,
            config: shared,
            dns,
            nat66,
            retired_nat66_counters: None,
            nat66_resources,
            routing,
            downstream_ipv4,
            stop,
        })
    }

    pub(crate) async fn replace_config(&mut self, config: SessionConfig) -> io::Result<()> {
        let mut config = config;
        let mut nat66_to_stop = None;
        let mut nat66_stop_snapshot = None;
        if self.nat66.is_none() {
            let current = self.config.lock().await.clone();
            if current.ipv6_nat.is_some() && has_client_scoped_ipv6_nat_demand(&config) {
                self.nat66 = nat66::Runtime::start(
                    self.call_id,
                    &config,
                    self.config.clone(),
                    self.stop.child_token(),
                    self.dns.counter_sink(),
                    self.routing.request_connection(),
                    self.nat66_resources.clone(),
                )
                .await;
            }
            if self.nat66.is_none()
                && (current.ipv6_nat.is_none() || has_client_scoped_ipv6_nat_demand(&config))
            {
                config.ipv6_nat = None;
            }
        }
        {
            let mut current = self.config.lock().await;
            self.dns.replace_clients(&config);
            if let Some(nat66) = self.nat66.as_mut() {
                nat66.replace_clients(&config);
            }
            let candidate_ports = SessionPorts {
                dns: self.dns.ports(),
                ipv6_nat: candidate_ipv6_nat_ports(&config, self.nat66.as_ref()),
            };
            let committed_ports = match self
                .routing
                .replace(&current, &config, self.downstream_ipv4, candidate_ports)
                .await
            {
                Ok(ports) => ports,
                Err(e) => {
                    self.dns.replace_clients(&current);
                    if let Some(nat66) = self.nat66.as_mut() {
                        nat66.replace_clients(&current);
                    }
                    return Err(e);
                }
            };
            self.dns.retain_ports(&committed_ports.dns);
            if config.ipv6_nat.is_none() || has_client_scoped_ipv6_nat_demand(&config) {
                if let Some(nat66) = self.nat66.as_mut() {
                    nat66.retain_ports(committed_ports.ipv6_nat.as_ref());
                }
            }
            if config.ipv6_nat.is_none() {
                nat66_to_stop = self.nat66.take();
                nat66_stop_snapshot = Some(current.clone());
            } else if should_disable_uncommitted_ipv6_nat(&config, &committed_ports) {
                let previous = config.clone();
                config.ipv6_nat = None;
                let ports = SessionPorts {
                    dns: self.dns.ports(),
                    ipv6_nat: None,
                };
                let committed_ports = self
                    .routing
                    .replace(&previous, &config, self.downstream_ipv4, ports)
                    .await?;
                self.dns.retain_ports(&committed_ports.dns);
                nat66_to_stop = self.nat66.take();
                nat66_stop_snapshot = Some(previous);
            }
            if let Some(nat66) = self.nat66.as_mut() {
                nat66.record_config_replacement(&current, &config);
            }
            *current = config;
        }
        if let (Some(nat66), Some(snapshot)) = (nat66_to_stop, nat66_stop_snapshot) {
            nat66
                .stop(self.routing.request_connection(), &snapshot, true)
                .await;
        }
        if let Some(nat66) = self.nat66.as_ref() {
            nat66.notify_config_changed();
        }
        Ok(())
    }

    /// Waits for a phone IPv6 address notification or a closed listener. Every wait is cancel-safe,
    /// a netlink event receive or a `Notify`, so the session owner races this against its commands
    /// and applies the event once the wait has won, with [`Self::refresh_local_ipv6`] or
    /// [`Self::release_closed_listeners`]. Each wait borrows only the field it needs, so all of them
    /// can be pending at once.
    pub(crate) async fn next_event(&mut self) -> SessionEvent {
        let dns = &self.dns;
        let nat66 = self.nat66.as_ref();
        select! {
            changed = self.routing.local_ipv6_changed() => SessionEvent::LocalIpv6Changed(changed),
            _ = dns.listener_closed() => SessionEvent::ListenerClosed,
            _ = async {
                match nat66 {
                    Some(nat66) => nat66.listener_closed().await,
                    None => pending().await,
                }
            } => SessionEvent::ListenerClosed,
        }
    }

    pub(crate) async fn refresh_local_ipv6(&mut self, changed: io::Result<()>) {
        let config = self.config.lock().await.clone();
        self.routing.refresh_local_ipv6(&config, changed).await;
    }

    /// Withdraws routing for DNS and NAT66 listeners whose loop ended on a terminal error,
    /// reconciling an unchanged config snapshot against the remaining listeners like a replacement
    /// that commits fewer ports. The config lock is not held across routing, because nothing is
    /// published unless NAT66 is disabled, and that is published only after routing commits. The
    /// next replacement starts a new listener for the affected MAC. If no NAT66 listener remains
    /// committed, NAT66 is disabled for the session as `replace_config` disables it, which also
    /// stops its router advertisements.
    pub(crate) async fn release_closed_listeners(&mut self) {
        let dns_released = self.dns.release_closed_listeners();
        let nat66_released = self
            .nat66
            .as_mut()
            .is_some_and(|nat66| nat66.release_closed_listeners());
        if !dns_released && !nat66_released {
            return;
        }
        let snapshot = self.config.lock().await.clone();
        let result: io::Result<()> = async {
            let candidate_ports = SessionPorts {
                dns: self.dns.ports(),
                ipv6_nat: candidate_ipv6_nat_ports(&snapshot, self.nat66.as_ref()),
            };
            let committed_ports = self
                .routing
                .replace(&snapshot, &snapshot, self.downstream_ipv4, candidate_ports)
                .await?;
            self.dns.retain_ports(&committed_ports.dns);
            if snapshot.ipv6_nat.is_none() || has_client_scoped_ipv6_nat_demand(&snapshot) {
                if let Some(nat66) = self.nat66.as_mut() {
                    nat66.retain_ports(committed_ports.ipv6_nat.as_ref());
                }
            }
            if self.nat66.is_none()
                || !should_disable_uncommitted_ipv6_nat(&snapshot, &committed_ports)
            {
                return Ok(());
            }
            let mut config = snapshot.clone();
            config.ipv6_nat = None;
            let ports = SessionPorts {
                dns: self.dns.ports(),
                ipv6_nat: None,
            };
            let committed_ports = self
                .routing
                .replace(&snapshot, &config, self.downstream_ipv4, ports)
                .await?;
            self.dns.retain_ports(&committed_ports.dns);
            self.config.lock().await.ipv6_nat = None;
            if let Some(nat66) = self.nat66.take() {
                self.retired_nat66_counters = Some(nat66.counter_store());
                nat66
                    .stop(self.routing.request_connection(), &snapshot, true)
                    .await;
            }
            Ok(())
        }
        .await;
        if let Err(e) = result {
            report::report_for(
                Some(self.call_id),
                daemon_io_error_report_with_details(
                    "session.release_listener",
                    e,
                    [("downstream", snapshot.downstream.clone())],
                ),
            );
        }
    }

    pub(crate) async fn config_snapshot(&self) -> SessionConfig {
        self.config.lock().await.clone()
    }

    pub(crate) async fn traffic_counters(
        &mut self,
    ) -> Vec<vpnhotspotd::shared::proto::daemon::TrafficCounter> {
        let mut counters = self.dns.counters().await;
        if let Some(nat66) = self.nat66.as_ref() {
            counters.extend(nat66.traffic_counters().await);
        }
        if let Some(retired) = self.retired_nat66_counters.take() {
            let downstream = self.config.lock().await.downstream.clone();
            match retired.counters(&downstream, []) {
                Ok(retired) => counters.extend(retired),
                Err(e) => report::io("nat66.counter", e),
            }
        }
        counters
    }

    pub(crate) async fn stop(mut self, withdraw_cleanup: bool) {
        let snapshot = self.config.lock().await.clone();
        self.stop.cancel();
        self.routing.drain_applied().await;
        if let Some(nat66) = self.nat66 {
            nat66
                .stop(
                    self.routing.request_connection(),
                    &snapshot,
                    withdraw_cleanup,
                )
                .await;
        }
    }
}

fn candidate_ipv6_nat_ports(
    config: &SessionConfig,
    nat66: Option<&nat66::Runtime>,
) -> Option<Ipv6NatPorts> {
    if has_client_scoped_ipv6_nat_demand(config) {
        nat66.map(|runtime| runtime.ports.clone())
    } else {
        None
    }
}
