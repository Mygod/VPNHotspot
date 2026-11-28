use std::io;

use tokio_util::sync::CancellationToken;

use crate::report;
use vpnhotspotd::shared::model::{mac_string, ClientIpv6NatPorts};
use vpnhotspotd::shared::protocol::daemon_io_error_report_with_details;

pub(super) struct ClientRuntime {
    pub(super) tcp: Option<ClientListenerRuntime>,
    pub(super) udp: Option<ClientListenerRuntime>,
}

pub(super) struct ClientListenerRuntime {
    pub(super) port: u16,
    pub(super) stop: CancellationToken,
}

impl ClientRuntime {
    pub(super) fn ports(&self, mac: [u8; 6]) -> Option<ClientIpv6NatPorts> {
        let tcp = self.tcp.as_ref().map(|runtime| runtime.port);
        let udp = self.udp.as_ref().map(|runtime| runtime.port);
        if tcp.is_some() || udp.is_some() {
            Some(ClientIpv6NatPorts { mac, tcp, udp })
        } else {
            None
        }
    }

    pub(super) fn cancel(&self) {
        if let Some(runtime) = self.tcp.as_ref() {
            runtime.stop.cancel();
        }
        if let Some(runtime) = self.udp.as_ref() {
            runtime.stop.cancel();
        }
    }

    /// Drops the TCP listener runtime if its accept loop cancelled its own stop token after the
    /// listener left `TCP_LISTEN`, the way `Runtime::retain_ports` drops a capability that routing
    /// did not commit, so the next `Runtime::replace_clients` starts a new listener. Owner-side
    /// cancellation always removes the runtime in the same step, so a cancelled token still held
    /// here came from its own loop, and a newer listener for the same MAC is never released.
    pub(super) fn release_closed_tcp(&mut self) -> bool {
        let closed = self
            .tcp
            .as_ref()
            .is_some_and(|runtime| runtime.stop.is_cancelled());
        if closed {
            self.tcp = None;
        }
        closed
    }
}

pub(super) fn report_client_start_error(
    call_id: u64,
    context: &str,
    error: io::Error,
    downstream: &str,
    mac: [u8; 6],
) {
    report::report_for(
        Some(call_id),
        daemon_io_error_report_with_details(
            context,
            error,
            [
                ("downstream", downstream.to_owned()),
                ("mac", mac_string(&mac)),
            ],
        ),
    );
}
