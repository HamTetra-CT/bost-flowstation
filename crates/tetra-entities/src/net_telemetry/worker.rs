//! Telemetry worker thread — receives events from the core and forwards them
//! over a pluggable network transport.
//!
//! Follows the same pattern as [`crate::brew::worker::BrewWorker`]:
//! - generic over any [`NetworkTransport`] implementation
//! - owns the transport
//! - reconnects on failure
//! - drives the transport's heartbeat via periodic `receive_reliable()` calls
//! - processes items from a channel in a loop

use std::time::{Duration, Instant};
use tetra_config::bluestation::sec_telemetry::CfgTelemetry;

use crate::{
    live_link::LiveLink,
    net_telemetry::{
        channel::{RecvEvent, TELEMETRY_QUEUE_CAP, TelemetrySource},
        codec::TelemetryCodecJson,
        events::{CellRfEvent, TelemetryEvent},
    },
    network::transports::NetworkTransport,
};

/// How long to block waiting for a telemetry event before running a
/// maintenance cycle (heartbeat, reconnect check, etc.).
const POLL_TIMEOUT: Duration = Duration::from_millis(500);

/// How long to wait between reconnection attempts when the transport is down.
const RECONNECT_DELAY: Duration = Duration::from_secs(15);
const LINK_LATENCY_INTERVAL: Duration = Duration::from_secs(2);
const LINK_LATENCY_TIMEOUT: Duration = Duration::from_secs(3);
const LINK_LATENCY_POLL: Duration = Duration::from_millis(20);
const LINK_LATENCY_SOURCE: &str = "station_websocket_ping_pong";

#[derive(Default)]
struct LinkLatencyProbe {
    last_probe_at: Option<Instant>,
    pending: Option<([u8; 16], Instant)>,
}

impl LinkLatencyProbe {
    fn observe(&mut self, payload: &[u8], received_at: Instant) -> Option<Option<u32>> {
        let (nonce, sent_at) = self.pending.as_ref()?;
        if payload != nonce {
            return None;
        }
        let elapsed = received_at.checked_duration_since(*sent_at)?;
        self.pending = None;
        if elapsed >= LINK_LATENCY_TIMEOUT {
            Some(None)
        } else {
            Some(Some(elapsed.as_millis() as u32))
        }
    }

    fn expire(&mut self, now: Instant) -> bool {
        let expired = self
            .pending
            .as_ref()
            .is_some_and(|(_, sent_at)| now.saturating_duration_since(*sent_at) >= LINK_LATENCY_TIMEOUT);
        if expired {
            self.pending = None;
        }
        expired
    }

    fn due(&self, now: Instant) -> bool {
        self.pending.is_none()
            && self
                .last_probe_at
                .is_none_or(|last| now.saturating_duration_since(last) >= LINK_LATENCY_INTERVAL)
    }
}

/// Política aplicada juntamente com o transporte da mesma revisão da configuração.
#[derive(Clone, Copy, Default)]
pub struct TelemetryOptions {
    pub report_link_latency: bool,
    pub automatic_hamtetra: bool,
    pub radio_state_snapshot: bool,
    pub report_system_resources: bool,
}

impl From<&CfgTelemetry> for TelemetryOptions {
    fn from(config: &CfgTelemetry) -> Self {
        Self {
            automatic_hamtetra: config.automatic_hamtetra,
            radio_state_snapshot: config.radio_state_snapshot,
            report_link_latency: config.report_link_latency,
            report_system_resources: config.report_system_resources,
        }
    }
}

pub struct TelemetryWorker<T: NetworkTransport> {
    source: TelemetrySource,
    transport: T,
    connected: bool,
    last_connect_attempt: Option<Instant>,
    radio_snapshot_generation: u64,
    link_latency: Option<LinkLatencyProbe>,
    options: TelemetryOptions,
    /// Follows the `[telemetry]` section at run time (see [`LiveLink`]).
    live: Option<LiveLink<(T, TelemetryOptions)>>,
    /// False while no `[telemetry]` section is configured: events are dropped, nothing connects.
    enabled: bool,
}

impl<T: NetworkTransport> TelemetryWorker<T> {
    pub fn new(source: TelemetrySource, transport: T) -> Self {
        Self {
            source,
            transport,
            connected: false,
            last_connect_attempt: None,
            radio_snapshot_generation: 0,
            link_latency: None,
            options: TelemetryOptions::default(),
            live: None,
            enabled: true,
        }
    }

    /// Follow the configuration: reconnect with new settings, or stop sending when removed.
    /// `enabled` is whether the link is configured now.
    pub fn with_live(mut self, live: LiveLink<(T, TelemetryOptions)>, enabled: bool) -> Self {
        self.live = Some(live);
        self.enabled = enabled;
        self
    }

    fn apply_live(&mut self) -> bool {
        let Some(change) = self.live.as_mut().and_then(LiveLink::poll) else {
            return false;
        };
        self.transport.disconnect();
        // Eventos já na fila foram gerados para a ligação anterior. Limitar a
        // limpeza à capacidade da fila para que uma origem ativa não bloqueie a troca.
        for _ in 0..TELEMETRY_QUEUE_CAP {
            if self.source.try_recv().is_none() {
                break;
            }
        }
        self.connected = false;
        self.last_connect_attempt = None;
        match change {
            Some((transport, options)) => {
                tracing::info!("Telemetry: configuration changed, reconnecting");
                self.transport = transport;
                self.set_options(options);
                self.enabled = true;
            }
            None => {
                tracing::info!("Telemetry: removed from the configuration, link closed");
                self.enabled = false;
                self.set_options(TelemetryOptions::default());
            }
        }
        true
    }

    /// The transport and its opt-ins always come from the same configuration revision.
    pub fn with_options(mut self, options: TelemetryOptions) -> Self {
        self.set_options(options);
        self
    }

    fn set_options(&mut self, options: TelemetryOptions) {
        self.options = options;
        self.set_link_latency(options.report_link_latency);
    }

    /// Enable only for a receiver that accepts TelemetryLinkLatency. Unsupported transports
    /// keep the feature disabled; this does not change their heartbeat or RF behaviour.
    pub fn with_link_latency(mut self, enabled: bool) -> Self {
        self.set_link_latency(enabled);
        self
    }

    fn set_link_latency(&mut self, enabled: bool) {
        self.options.report_link_latency = enabled;
        let supported = self.transport.observe_pongs(enabled);
        self.link_latency = (enabled && supported).then(LinkLatencyProbe::default);
    }

    /// Limita a configuração automática aos dados usados pelo painel do HamTetra.
    pub fn for_hamtetra_monitoring(mut self, enabled: bool) -> Self {
        self.options.automatic_hamtetra = enabled;
        self
    }

    pub fn run(&mut self) {
        tracing::debug!("Telemetry worker started");
        self.apply_live();
        if self.enabled {
            self.try_connect();
        }

        loop {
            // Block for up to POLL_TIMEOUT waiting for an event.
            // On timeout we still run maintenance (heartbeat / reconnect).
            let poll_timeout = if self.link_latency.as_ref().is_some_and(|p| p.pending.is_some()) {
                LINK_LATENCY_POLL
            } else {
                POLL_TIMEOUT
            };
            let received = self.source.recv_timeout(poll_timeout);
            let changed = self.apply_live();
            match received {
                RecvEvent::Event(event) if !changed => self.forward_queued_event(event),
                RecvEvent::Event(_) => {}
                RecvEvent::Timeout => {
                    // No event — fall through to heartbeat maintenance
                }
                RecvEvent::Closed => {
                    tracing::debug!("Telemetry worker: all sinks dropped, shutting down");
                    break;
                }
            }

            if !self.enabled {
                continue;
            }
            // Drive transport heartbeat: receive_reliable() sends pings and checks timeouts
            self.drive_heartbeat();

            // Detect fresh disconnection
            if !self.transport.is_connected() && self.connected {
                tracing::warn!("Telemetry transport disconnected");
                self.connected = false;
            }

            // Periodically retry connection when disconnected
            if !self.connected && self.reconnect_due() {
                self.try_connect();
            }
        }

        self.transport.disconnect();
        tracing::info!("Telemetry worker exiting");
    }

    fn reconnect_due(&self) -> bool {
        self.last_connect_attempt.is_none_or(|last| last.elapsed() >= RECONNECT_DELAY)
    }

    fn forward_queued_event(&mut self, mut event: TelemetryEvent) {
        if !self.enabled || is_local_only(&event) || (self.options.automatic_hamtetra && !prepare_hamtetra_event(&mut event)) {
            return;
        }
        tracing::debug!("telemetry event received: {:?}", event);
        self.forward_event(&event);
    }

    fn forward_event(&mut self, event: &TelemetryEvent) {
        if !self.connected {
            // Events keep arriving during an outage. They must not bypass reconnect backoff.
            if !self.reconnect_due() {
                return;
            }
            self.try_connect();
            if !self.connected {
                return;
            }
        }

        // Queued state from before reconnect must not become fresh on the new connection.
        // Accept state only from producers that read the current request generation.
        let permitted = match event {
            TelemetryEvent::RadioStateSnapshot { generation, .. } | TelemetryEvent::CellControlSnapshot { generation, .. } => {
                self.options.radio_state_snapshot && *generation == self.radio_snapshot_generation
            }
            TelemetryEvent::SysResourceSnapshot { generation, .. } | TelemetryEvent::SdrInventorySnapshot { generation, .. } => {
                self.options.report_system_resources && *generation == self.radio_snapshot_generation
            }
            // Only drive_link_latency can produce samples for the current transport.
            TelemetryEvent::TelemetryLinkLatency { .. } => false,
            _ => true,
        };
        if !permitted {
            return;
        }

        let codec = TelemetryCodecJson;
        let payload = codec.encode(event);
        if let Err(e) = self.transport.send_reliable(&payload) {
            tracing::warn!("Telemetry transport send failed: {}, will reconnect", e);
            self.transport.disconnect();
            self.connected = false;
        }
    }

    /// Call `receive_reliable()` on the transport to drive its internal
    /// heartbeat machinery (ping/pong, timeout detection).
    /// Any unexpected inbound messages are logged and discarded.
    fn drive_heartbeat(&mut self) {
        if !self.connected {
            return;
        }

        let msgs = self.transport.receive_reliable();
        for msg in msgs {
            tracing::trace!(
                "Telemetry: unexpected inbound message ({} bytes) from {:?}",
                msg.payload.len(),
                msg.source
            );
        }

        if self.transport.is_connected() {
            self.drive_link_latency(Instant::now());
        }

        // After receive_reliable, transport may have detected a timeout.
        // Note: we only log here; the run() loop handles the state transition
        // and reconnection to avoid conflicting with its own detection logic.
        if !self.transport.is_connected() {
            tracing::warn!("Telemetry transport heartbeat timeout detected");
        }
    }

    /// Measurements are emitted directly on the current connection, never via the MM queue.
    fn drive_link_latency(&mut self, now: Instant) {
        let Some(probe) = self.link_latency.as_mut() else {
            return;
        };
        let mut result = None;
        for pong in self.transport.take_pongs() {
            if let Some(measured) = probe.observe(&pong.payload, pong.received_at) {
                result = Some(measured);
            }
        }
        if probe.expire(now) {
            result = Some(None);
        }
        if let Some(rtt_ms) = result {
            let event = TelemetryEvent::TelemetryLinkLatency {
                rtt_ms,
                source: LINK_LATENCY_SOURCE.into(),
            };
            if let Err(e) = self.transport.send_reliable(&TelemetryCodecJson.encode(&event)) {
                tracing::warn!("Telemetry latency report failed: {e}");
                self.transport.disconnect();
                self.connected = false;
                return;
            }
        }
        if probe.due(now) {
            let nonce: [u8; 16] = rand::random();
            // Start immediately before the actual control-frame send, using a monotonic clock.
            let sent_at = Instant::now();
            if let Err(e) = self.transport.send_ping(&nonce) {
                tracing::warn!("Telemetry latency Ping failed: {e}");
                self.transport.disconnect();
                self.connected = false;
                return;
            }
            probe.last_probe_at = Some(sent_at);
            probe.pending = Some((nonce, sent_at));
        }
    }

    fn try_connect(&mut self) {
        if let Some(probe) = self.link_latency.as_mut() {
            *probe = LinkLatencyProbe::default();
        }
        self.last_connect_attempt = Some(Instant::now());
        match self.transport.connect() {
            Ok(()) => {
                tracing::info!("Telemetry transport connected");
                self.connected = true;
                // Announce the release first so the server can label this BTS. Sent directly, not
                // via forward_event, which reconnects on failure and would recurse.
                let payload = TelemetryCodecJson.encode(&TelemetryEvent::station_version());
                if let Err(e) = self.transport.send_reliable(&payload) {
                    tracing::warn!("Telemetry version announce failed: {}, will reconnect", e);
                    self.transport.disconnect();
                    self.connected = false;
                } else {
                    self.radio_snapshot_generation = self.source.request_radio_snapshot();
                    self.drive_link_latency(Instant::now());
                }
            }
            Err(e) => {
                tracing::warn!("Telemetry transport connection failed: {}, will retry in {:?}", e, RECONNECT_DELAY);
                self.connected = false;
            }
        }
    }
}

/// Spectrum + constellation snapshots (`TxVisual`, ~5 KB five times a second per cell) only feed
/// the local RF page; the telemetry server has no use for them, so they stay off the backhaul.
/// The slow RF metrics (`TxQuality`, `SdrHealth`) are still sent.
fn is_local_only(event: &TelemetryEvent) -> bool {
    matches!(
        event,
        TelemetryEvent::TxVisual { .. }
            | TelemetryEvent::BrewServerNotice { .. }
            | TelemetryEvent::CellRf {
                event: CellRfEvent::TxVisual { .. },
                ..
            }
    )
}

/// Os novos eventos ficam fora do envio automático até serem revistos.
fn prepare_hamtetra_event(event: &mut TelemetryEvent) -> bool {
    match event {
        TelemetryEvent::CellsSnapshot { cells, .. } => {
            for cell in cells {
                // Os argumentos do SDR e os erros do driver podem conter endereços ou números de série.
                cell.device = None;
                cell.rf_detail = None;
                cell.network.clear();
            }
            true
        }
        TelemetryEvent::HealthSnapshot(health) => {
            health.last_action = None;
            for domain in &mut health.domains {
                domain.detail.clear();
            }
            true
        }
        TelemetryEvent::MsGroupCatalogSnapshot { groups, .. } => {
            groups.retain(|group| group.is_attached);
            for group in groups {
                group.mnemonic = None;
                group.attachment_mode = None;
            }
            true
        }
        TelemetryEvent::TsVoiceActivity { speaker_issi, .. } => {
            // A ocupação do canal é suficiente quando a atividade não distingue chamadas privadas e de grupo.
            *speaker_issi = None;
            true
        }
        TelemetryEvent::StationVersion { .. }
        | TelemetryEvent::MsRegistration { .. }
        | TelemetryEvent::MsDeregistration { .. }
        | TelemetryEvent::MsTimeoutDrop { .. }
        | TelemetryEvent::MsGroupAttach { .. }
        | TelemetryEvent::MsGroupsSnapshot { .. }
        | TelemetryEvent::MsGroupDetach { .. }
        | TelemetryEvent::MsRssi { .. }
        | TelemetryEvent::MsCell { .. }
        | TelemetryEvent::MsEnergySaving { .. }
        | TelemetryEvent::MsSecurity { .. }
        | TelemetryEvent::GroupCallStarted { .. }
        | TelemetryEvent::GroupCallEnded { .. }
        | TelemetryEvent::CallSpeakerChanged { is_group: true, .. }
        | TelemetryEvent::SysHealth { .. }
        | TelemetryEvent::RadioStateSnapshot { .. }
        | TelemetryEvent::CellControlSnapshot { .. }
        | TelemetryEvent::SysResourceSnapshot { .. }
        | TelemetryEvent::SdrInventorySnapshot { .. }
        | TelemetryEvent::SdrHealth { .. }
        | TelemetryEvent::TxQuality { .. }
        | TelemetryEvent::CellRf {
            event: CellRfEvent::SdrHealth { .. } | CellRfEvent::TxQuality { .. },
            ..
        } => true,
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tetra_core::debug::setup_logging_verbose;

    use super::*;
    use crate::net_telemetry::channel::telemetry_channel;
    use crate::network::transports::NetworkAddress;
    use crate::network::transports::mock::MockTransport;
    use crate::network::transports::quic::QuicTransport;
    use crate::network::transports::websocket::{WebSocketTransport, WebSocketTransportConfig};

    #[test]
    fn hamtetra_monitoring_filters_the_wire_stream_without_changing_manual_telemetry() {
        let fixture = include_str!("fixtures/native-station-monitoring.json");
        let mut events: Vec<TelemetryEvent> = serde_json::from_str(fixture).unwrap();
        events.push(TelemetryEvent::SdsLog {
            direction: "rx".into(),
            source_issi: 2680001,
            dest_issi: 2680002,
            is_group: false,
            protocol_id: 130,
            text: "TESTE-SDS-PRIVADO".into(),
            message_ref: None,
        });
        events.push(TelemetryEvent::SiteLocation {
            name: None,
            lat: 38.8,
            lon: -9.1,
        });

        for automatic in [false, true] {
            let (_, source) = telemetry_channel();
            let mut worker = TelemetryWorker::new(source, MockTransport::new()).with_options(TelemetryOptions {
                automatic_hamtetra: automatic,
                report_system_resources: true,
                radio_state_snapshot: true,
                report_link_latency: true,
            });
            worker.try_connect();
            worker.radio_snapshot_generation = 7; // Geração usada pela amostra.
            for event in events.iter().cloned() {
                worker.forward_queued_event(event);
            }
            let wire: Vec<serde_json::Value> = worker
                .transport
                .sent_payloads()
                .iter()
                .map(|bytes| serde_json::from_slice(bytes).unwrap())
                .collect();
            for name in [
                "SysResourceSnapshot",
                "SdrInventorySnapshot",
                "GroupCallStarted",
                "CellControlSnapshot",
            ] {
                assert!(wire.iter().any(|event| event.get(name).is_some()), "{name}");
            }
            for name in ["SdsLog", "SiteLocation", "IndividualCallStarted", "IndividualCallEnded"] {
                assert_eq!(wire.iter().any(|event| event.get(name).is_some()), !automatic, "{name}");
            }
            let group_floor = |event: &serde_json::Value| event["CallSpeakerChanged"]["is_group"].as_bool();
            assert!(wire.iter().any(|event| group_floor(event) == Some(true)));
            assert_eq!(wire.iter().any(|event| group_floor(event) == Some(false)), !automatic);
            let voice = wire.iter().filter_map(|event| event.get("TsVoiceActivity"));
            assert_eq!(voice.clone().any(|event| !event["speaker_issi"].is_null()), !automatic);
            assert!(voice.count() > 0);
            let cells = wire.iter().find_map(|event| event.get("CellsSnapshot")).unwrap();
            let cell = &cells["cells"][0];
            assert_eq!(cell["main_carrier"], 1527);
            assert_eq!(cell["device"].is_null(), automatic);
            assert_eq!(cell["rf_detail"].is_null(), automatic);
        }
    }

    #[test]
    fn live_link_replaces_endpoint_and_privacy_policy_together() {
        use tetra_config::bluestation::{SharedConfig, debug_with_secrets, parsing};

        let config = |telemetry: &str| {
            parsing::from_toml_str(&format!(
                "{}\n[brew]\nhost='core.hamtetra.pt'\ntls=true\nusername=1000001\npassword='test'\n{}",
                include_str!("../../../../example_config/config.toml"),
                telemetry
            ))
            .unwrap()
        };
        let manual = "[telemetry]\nhost='manual.example'\nport=443\nuse_tls=true\n";
        let shared = SharedConfig::from_parts(config(manual), None);
        let live = LiveLink::new(
            shared.clone(),
            |cfg| debug_with_secrets(&cfg.telemetry),
            Box::new(|cfg| {
                let t = cfg.telemetry.as_ref()?;
                let transport = MockTransport::new().with_brew_extensions(&[t.host.as_str()]);
                Some((transport, TelemetryOptions::from(t)))
            }),
        );
        let (sink, source) = telemetry_channel();
        let mut worker = TelemetryWorker::new(source, MockTransport::new().with_brew_extensions(&["manual.example"])).with_live(live, true);
        let site = || TelemetryEvent::SiteLocation {
            name: None,
            lat: 38.8,
            lon: -9.1,
        };
        worker.forward_queued_event(site());
        assert_eq!(worker.transport.sent_payloads().len(), 2);
        sink.send(site());

        shared.replace_config(config("")).unwrap();
        assert!(worker.apply_live());
        assert!(worker.options.automatic_hamtetra);
        assert!(worker.options.radio_state_snapshot && worker.options.report_system_resources && worker.options.report_link_latency);
        assert_eq!(worker.transport.server_brew_extensions(), ["core.hamtetra.pt"]);
        assert!(
            worker.source.try_recv().is_none(),
            "the former endpoint's queue must not cross to the new one"
        );
        worker.forward_queued_event(site());
        assert!(
            worker.transport.sent_payloads().is_empty(),
            "the automatic receiver must not receive the site location"
        );
        worker.forward_queued_event(TelemetryEvent::MsRegistration { issi: 2680001 });
        assert_eq!(worker.transport.sent_payloads().len(), 2); // Version then registration.

        shared.replace_config(config("[telemetry]\nenabled=false\n")).unwrap();
        assert!(worker.apply_live());
        let snapshot = sink.radio_snapshot_generation();
        worker.forward_queued_event(TelemetryEvent::MsRegistration { issi: 2680002 });
        assert!(!worker.enabled && !worker.connected && !worker.transport.is_connected());
        assert_eq!(sink.radio_snapshot_generation(), snapshot);

        shared.replace_config(config(manual)).unwrap();
        assert!(worker.apply_live());
        assert!(!worker.options.automatic_hamtetra);
        assert!(!worker.options.radio_state_snapshot && !worker.options.report_system_resources && !worker.options.report_link_latency);
        assert_eq!(worker.transport.server_brew_extensions(), ["manual.example"]);
        worker.forward_queued_event(site());
        assert_eq!(worker.transport.sent_payloads().len(), 2);
    }

    #[test]
    fn snapshot_opt_in_and_generation_gate_reports() {
        let events: Vec<TelemetryEvent> = serde_json::from_str(include_str!("fixtures/native-station-monitoring.json")).unwrap();
        let (_, source) = telemetry_channel();
        let mut worker = TelemetryWorker::new(source, MockTransport::new());
        worker.try_connect();
        for radio in [false, true] {
            for resources in [false, true] {
                worker.set_options(TelemetryOptions {
                    radio_state_snapshot: radio,
                    report_system_resources: resources,
                    ..Default::default()
                });
                for fresh in [true, false] {
                    worker.radio_snapshot_generation = if fresh { 7 } else { 8 };
                    for event in &events {
                        let allowed = match event {
                            TelemetryEvent::RadioStateSnapshot { .. } | TelemetryEvent::CellControlSnapshot { .. } => radio,
                            TelemetryEvent::SysResourceSnapshot { .. } | TelemetryEvent::SdrInventorySnapshot { .. } => resources,
                            TelemetryEvent::TelemetryLinkLatency { .. } => false,
                            _ => continue,
                        };
                        let before = worker.transport.sent_payloads().len();
                        worker.forward_queued_event(event.clone());
                        assert_eq!(worker.transport.sent_payloads().len() > before, fresh && allowed, "{event:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn brew_update_notice_stays_local_for_every_receiver() {
        let notice = TelemetryEvent::BrewServerNotice {
            seq: 1,
            started_ms: 1,
            update: true,
            phase: 1,
            from: "1".into(),
            to: "2".into(),
        };
        for automatic in [false, true] {
            let (_, source) = telemetry_channel();
            let mut worker = TelemetryWorker::new(source, MockTransport::new()).for_hamtetra_monitoring(automatic);
            worker.try_connect();
            worker.forward_queued_event(notice.clone());
            assert_eq!(worker.transport.sent_payloads().len(), 1, "only the version announcement should be sent");
        }
    }

    #[test]
    fn queued_events_cannot_bypass_reconnect_backoff() {
        let (_, source) = telemetry_channel();
        let mut worker = TelemetryWorker::new(source, MockTransport::new());
        worker.last_connect_attempt = Some(Instant::now());
        for _ in 0..4096 {
            worker.forward_event(&TelemetryEvent::MsRegistration { issi: 1234 });
        }
        assert!(!worker.connected);
        assert!(worker.transport.sent_payloads().is_empty());
        worker.last_connect_attempt = Some(Instant::now() - RECONNECT_DELAY);
        worker.forward_event(&TelemetryEvent::MsRegistration { issi: 1234 });
        assert!(worker.connected);
        assert_eq!(worker.transport.sent_payloads().len(), 2); // Version then the current event.
    }

    #[test]
    fn radio_snapshot_is_requested_after_each_successful_connect() {
        let (sink, source) = telemetry_channel();
        let mut worker = TelemetryWorker::new(source, MockTransport::new());
        worker.try_connect();
        assert_eq!(sink.radio_snapshot_generation(), 1);
        worker.transport.disconnect();
        worker.try_connect();
        assert_eq!(sink.radio_snapshot_generation(), 2);
        assert_eq!(worker.transport.sent_payloads().len(), 2);
        for payload in worker.transport.sent_payloads() {
            assert!(matches!(
                TelemetryCodecJson.decode(payload).unwrap(),
                TelemetryEvent::StationVersion { .. }
            ));
        }
    }

    #[test]
    fn radio_snapshot_queued_before_reconnect_is_not_forwarded_as_fresh() {
        let (_, source) = telemetry_channel();
        let mut worker = TelemetryWorker::new(source, MockTransport::new()).with_options(TelemetryOptions {
            radio_state_snapshot: true,
            report_system_resources: true,
            ..Default::default()
        });
        let snapshot = |generation| TelemetryEvent::RadioStateSnapshot {
            cell: 0,
            generation,
            radios: vec![],
        };
        worker.try_connect();
        worker.forward_event(&snapshot(0));
        assert_eq!(worker.transport.sent_payloads().len(), 1); // StationVersion only.
        worker.forward_event(&snapshot(1));
        assert_eq!(worker.transport.sent_payloads().len(), 2);
        worker.transport.disconnect();
        worker.connected = false;
        worker.last_connect_attempt = Some(Instant::now() - RECONNECT_DELAY);
        worker.forward_event(&snapshot(1)); // Held old event itself triggers reconnect.
        assert_eq!(worker.radio_snapshot_generation, 2);
        assert_eq!(worker.transport.sent_payloads().len(), 3); // New StationVersion, no old snapshot.
        worker.forward_event(&snapshot(2));
        assert_eq!(worker.transport.sent_payloads().len(), 4);
        let last = TelemetryCodecJson.decode(worker.transport.sent_payloads().last().unwrap()).unwrap();
        assert!(matches!(last, TelemetryEvent::RadioStateSnapshot { generation: 2, .. }));
    }

    #[test]
    fn control_snapshot_queued_before_reconnect_is_not_forwarded_as_fresh() {
        let (_, source) = telemetry_channel();
        let mut worker = TelemetryWorker::new(source, MockTransport::new()).with_options(TelemetryOptions {
            radio_state_snapshot: true,
            report_system_resources: true,
            ..Default::default()
        });
        let snapshot = |generation| TelemetryEvent::CellControlSnapshot {
            cell: 1,
            generation,
            mcch_slots: vec![],
        };
        worker.try_connect();
        worker.forward_event(&snapshot(0));
        assert_eq!(worker.transport.sent_payloads().len(), 1);
        worker.forward_event(&snapshot(1));
        assert_eq!(worker.transport.sent_payloads().len(), 2);
        worker.transport.disconnect();
        worker.connected = false;
        worker.last_connect_attempt = Some(Instant::now() - RECONNECT_DELAY);
        worker.forward_event(&snapshot(1));
        assert_eq!(worker.radio_snapshot_generation, 2);
        assert_eq!(worker.transport.sent_payloads().len(), 3); // New version, no stale role report.
        worker.forward_event(&snapshot(2));
        let last = TelemetryCodecJson.decode(worker.transport.sent_payloads().last().unwrap()).unwrap();
        assert!(matches!(
            last,
            TelemetryEvent::CellControlSnapshot {
                cell: 1,
                generation: 2,
                ..
            }
        ));
    }

    #[test]
    fn system_resource_snapshot_queued_before_reconnect_is_not_forwarded_as_fresh() {
        let (_, source) = telemetry_channel();
        let mut worker = TelemetryWorker::new(source, MockTransport::new()).with_options(TelemetryOptions {
            radio_state_snapshot: true,
            report_system_resources: true,
            ..Default::default()
        });
        let snapshot = |generation| TelemetryEvent::SysResourceSnapshot {
            generation,
            cpu_logical_cores: Some(4),
            cpu_busy_percent: Some(25.0),
            memory_total_bytes: Some(8192),
            memory_available_bytes: Some(4096),
            board_model: None,
            memory_installed_bytes: None,
        };
        worker.try_connect();
        worker.forward_event(&snapshot(1));
        assert_eq!(worker.transport.sent_payloads().len(), 2);
        worker.transport.disconnect();
        worker.connected = false;
        worker.last_connect_attempt = Some(Instant::now() - RECONNECT_DELAY);
        worker.forward_event(&snapshot(1));
        assert_eq!(worker.radio_snapshot_generation, 2);
        assert_eq!(worker.transport.sent_payloads().len(), 3); // Version only; no stale resources.
        worker.forward_event(&snapshot(2));
        assert_eq!(worker.transport.sent_payloads().len(), 4);
    }

    #[test]
    fn test_worker_forwards_events_and_exits() {
        setup_logging_verbose();
        let (sink, source) = telemetry_channel();

        let handle = std::thread::spawn(move || {
            let mut worker = TelemetryWorker::new(source, MockTransport::new());
            worker.run();
        });

        sink.send(TelemetryEvent::MsRegistration { issi: 1234 });

        sink.send(TelemetryEvent::MsDeregistration { issi: 1234 });

        drop(sink);
        handle.join().expect("telemetry worker panicked");
    }

    /// Integration test: spins up a TelemetryWorker with a real WebSocketTransport
    /// connected to a locally running `bluestation-telemetry` on `ws://127.0.0.1:9001`.
    /// Mirrors `test_worker_forwards_events_and_exits` but goes over the network.
    ///
    /// Run with: `cargo test -p tetra-entities -- --ignored test_websocket_to_telemetry_endpoint`
    #[test]
    #[ignore] // Not run by default as it requires a running local listener
    fn test_websocket_to_telemetry_endpoint() {
        setup_logging_verbose();

        let config = WebSocketTransportConfig {
            host: "127.0.0.1".to_string(),
            port: 9001,
            use_tls: false,
            digest_auth_credentials: None,
            basic_auth_credentials: None,
            endpoint_path: "/".to_string(),
            subprotocol: None,
            user_agent: "bluestation-test".to_string(),
            heartbeat_interval: Duration::from_secs(10),
            heartbeat_timeout: Duration::from_secs(30),
            custom_root_certs: None,
        };

        let (sink, source) = telemetry_channel();

        let handle = std::thread::spawn(move || {
            let transport = WebSocketTransport::new(config);
            let mut worker = TelemetryWorker::new(source, transport);
            worker.run();
        });

        sink.send(TelemetryEvent::MsRegistration { issi: 1234 });

        sink.send(TelemetryEvent::MsDeregistration { issi: 1234 });

        drop(sink);
        handle.join().expect("telemetry worker panicked");
    }

    /// Integration test: spins up a TelemetryWorker with a real QuicTransport
    /// connected to a locally running `bluestation-telemetry-quic` on `127.0.0.1:4434`.
    /// Mirrors `test_worker_forwards_events_and_exits` but goes over QUIC.
    ///
    /// Run with: `cargo test -p tetra-entities -- --ignored test_quic_to_telemetry_endpoint`
    #[test]
    #[ignore] // Not run by default as it requires a running local QUIC listener
    fn test_quic_to_telemetry_endpoint() {
        setup_logging_verbose();

        let runtime = tokio::runtime::Runtime::new().expect("failed to create tokio runtime");

        let server_addr = NetworkAddress::Udp {
            host: "127.0.0.1".to_string(),
            port: 4434,
        };

        let transport = QuicTransport::new(
            server_addr,
            Duration::from_secs(5),
            true, // skip cert verification for self-signed test cert
            runtime,
        )
        .expect("failed to create QUIC transport");

        let (sink, source) = telemetry_channel();

        let handle = std::thread::spawn(move || {
            let mut worker = TelemetryWorker::new(source, transport);
            worker.run();
        });

        sink.send(TelemetryEvent::MsRegistration { issi: 1234 });

        sink.send(TelemetryEvent::MsDeregistration { issi: 1234 });

        drop(sink);
        handle.join().expect("telemetry worker panicked");
    }

    /// Integration test: connect to localhost:19001 with correct Basic Auth credentials.
    ///
    /// Requires a running telemetry service:
    /// ```sh
    /// printf 'testuser:testpass\n' > /tmp/test_authfile.txt
    /// ./target/debug/bluestation-telemetry-service --listen 127.0.0.1:19001 --auth-file /tmp/test_authfile.txt
    /// ```
    ///
    /// Run: `cargo test -p tetra-entities -- --ignored test_basic_auth_accepted`
    #[test]
    #[ignore]
    fn test_basic_auth_accepted() {
        setup_logging_verbose();

        let config = WebSocketTransportConfig {
            host: "127.0.0.1".to_string(),
            port: 19001,
            use_tls: false,
            digest_auth_credentials: None,
            basic_auth_credentials: Some(("testuser".to_string(), "testpass".to_string())),
            endpoint_path: "/".to_string(),
            subprotocol: Some(crate::net_telemetry::TELEMETRY_PROTOCOL_VERSION.to_string()),
            user_agent: "bluestation-test".to_string(),
            heartbeat_interval: Duration::from_secs(10),
            heartbeat_timeout: Duration::from_secs(30),
            custom_root_certs: None,
        };

        let mut transport = WebSocketTransport::new(config);
        let result = transport.connect();
        assert!(result.is_ok(), "connect with valid Basic Auth should succeed: {:?}", result);
        assert!(transport.is_connected());
    }

    /// Integration test: connect to localhost:19001 with wrong credentials (should be rejected).
    ///
    /// Run: `cargo test -p tetra-entities -- --ignored test_basic_auth_rejected`
    #[test]
    #[ignore]
    fn test_basic_auth_rejected() {
        setup_logging_verbose();

        let config = WebSocketTransportConfig {
            host: "127.0.0.1".to_string(),
            port: 19001,
            use_tls: false,
            digest_auth_credentials: None,
            basic_auth_credentials: Some(("wrong".to_string(), "creds".to_string())),
            endpoint_path: "/".to_string(),
            subprotocol: Some(crate::net_telemetry::TELEMETRY_PROTOCOL_VERSION.to_string()),
            user_agent: "bluestation-test".to_string(),
            heartbeat_interval: Duration::from_secs(10),
            heartbeat_timeout: Duration::from_secs(30),
            custom_root_certs: None,
        };

        let mut transport = WebSocketTransport::new(config);
        let result = transport.connect();
        assert!(result.is_err(), "connect with wrong credentials should fail");
    }

    /// Integration test: connect without credentials to an auth-required endpoint (should fail).
    ///
    /// Run: `cargo test -p tetra-entities -- --ignored test_basic_auth_missing`
    #[test]
    #[ignore]
    fn test_basic_auth_missing() {
        setup_logging_verbose();

        let config = WebSocketTransportConfig {
            host: "127.0.0.1".to_string(),
            port: 19001,
            use_tls: false,
            digest_auth_credentials: None,
            basic_auth_credentials: None,
            endpoint_path: "/".to_string(),
            subprotocol: Some(crate::net_telemetry::TELEMETRY_PROTOCOL_VERSION.to_string()),
            user_agent: "bluestation-test".to_string(),
            heartbeat_interval: Duration::from_secs(10),
            heartbeat_timeout: Duration::from_secs(30),
            custom_root_certs: None,
        };

        let mut transport = WebSocketTransport::new(config);
        let result = transport.connect();
        assert!(result.is_err(), "connect without credentials to auth endpoint should fail");
    }
}

#[cfg(test)]
#[path = "worker_latency_tests.rs"]
mod latency_tests;
