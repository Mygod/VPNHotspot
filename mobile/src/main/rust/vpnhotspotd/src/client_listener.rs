//! Per-MAC TCP and UDP listener handles owned by the DNS and NAT66 session runtimes.

use std::io;
use std::net::IpAddr;

use tokio_util::sync::CancellationToken;

use crate::report;
use vpnhotspotd::shared::model::mac_string;
use vpnhotspotd::shared::protocol::daemon_io_error_report_with_details;

pub(crate) struct ClientRuntime {
    pub(crate) tcp: Option<ClientListenerRuntime>,
    pub(crate) udp: Option<ClientListenerRuntime>,
}

pub(crate) struct ClientListenerRuntime {
    pub(crate) port: u16,
    pub(crate) stop: CancellationToken,
}

impl ClientRuntime {
    /// TCP and UDP listener ports, or `None` when the client has neither listener.
    pub(crate) fn ports(&self) -> Option<(Option<u16>, Option<u16>)> {
        let tcp = self.tcp.as_ref().map(|runtime| runtime.port);
        let udp = self.udp.as_ref().map(|runtime| runtime.port);
        (tcp.is_some() || udp.is_some()).then_some((tcp, udp))
    }

    pub(crate) fn cancel(&self) {
        if let Some(runtime) = self.tcp.as_ref() {
            runtime.stop.cancel();
        }
        if let Some(runtime) = self.udp.as_ref() {
            runtime.stop.cancel();
        }
    }

    /// Drops each listener runtime whose loop cancelled its own stop token after a terminal error,
    /// the way the owner's `retain_ports` drops a capability that routing did not commit, so its
    /// next `replace_clients` starts a new listener. Owner-side cancellation always removes the
    /// runtime in the same step, so a cancelled token still held here came from its own loop, and
    /// a newer listener for the same MAC is never released. A replacement handled before this
    /// release has already put a successor in the slot (see [`needs_start`]), so the release then
    /// finds nothing to drop for that slot. Returns whether any was released.
    pub(crate) fn release_closed(&mut self) -> bool {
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

/// Whether the owner's `replace_clients` must start a listener for this slot: there is none, or
/// its loop has cancelled its own stop token after a terminal error and only waits for the release
/// wakeup. Treating that dead runtime as absent lets a replacement handled first start the
/// successor at once instead of committing the dead port to routing; assigning the successor drops
/// the dead runtime, whose loop has already ended.
pub(crate) fn needs_start(runtime: Option<&ClientListenerRuntime>) -> bool {
    runtime.is_none_or(|runtime| runtime.stop.is_cancelled())
}

pub(crate) fn report_start_error(
    call_id: u64,
    context: &str,
    error: io::Error,
    downstream: &str,
    bind_address: IpAddr,
    mac: [u8; 6],
) {
    report::report_for(
        Some(call_id),
        daemon_io_error_report_with_details(
            context,
            error,
            [
                ("downstream", downstream.to_owned()),
                ("bind_address", bind_address.to_string()),
                ("mac", mac_string(&mac)),
            ],
        ),
    );
}
