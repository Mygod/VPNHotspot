use std::io;
use std::net::Ipv4Addr;

use tokio_util::sync::CancellationToken;

use crate::report;
use vpnhotspotd::shared::model::{mac_string, ClientDnsPorts};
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
    pub(super) fn ports(&self, mac: [u8; 6]) -> Option<ClientDnsPorts> {
        let tcp = self.tcp.as_ref().map(|runtime| runtime.port);
        let udp = self.udp.as_ref().map(|runtime| runtime.port);
        if tcp.is_some() || udp.is_some() {
            Some(ClientDnsPorts { mac, tcp, udp })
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

    /// Drops each listener runtime whose loop cancelled its own stop token after a terminal error,
    /// the way `Runtime::retain_ports` drops a capability that routing did not commit, so the next
    /// `Runtime::replace_clients` starts a new listener. Owner-side cancellation always removes the
    /// runtime in the same step, so a cancelled token still held here came from its own loop, and
    /// a newer listener for the same MAC is never released. Returns whether any was released.
    pub(super) fn release_closed(&mut self) -> bool {
        let mut released = false;
        for runtime in [&mut self.tcp, &mut self.udp] {
            if runtime
                .as_ref()
                .is_some_and(|runtime| runtime.stop.is_cancelled())
            {
                *runtime = None;
                released = true;
            }
        }
        released
    }
}

pub(super) fn report_start_error(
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
                ("bind_address", Ipv4Addr::UNSPECIFIED.to_string()),
                ("mac", mac_string(&mac)),
            ],
        ),
    );
}
