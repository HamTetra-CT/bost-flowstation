//! Local tests only: no external listener, RF device or production credentials.
use super::*;
use crate::net_telemetry::channel::telemetry_channel;
use crate::network::transports::mock::MockTransport;
use crate::network::transports::websocket::{WebSocketTransport, WebSocketTransportConfig};
use crate::network::transports::{NetworkError, NetworkMessage, NetworkPong};
use std::{net::TcpListener, sync::mpsc, thread};

struct ProbeTransport {
    inner: MockTransport,
    pings: Vec<Vec<u8>>,
    pongs: Vec<NetworkPong>,
}
impl ProbeTransport {
    fn new() -> Self {
        Self {
            inner: MockTransport::new(),
            pings: vec![],
            pongs: vec![],
        }
    }
}
impl NetworkTransport for ProbeTransport {
    fn connect(&mut self) -> Result<(), NetworkError> {
        self.pongs.clear();
        self.inner.connect()
    }
    fn send_reliable(&mut self, p: &[u8]) -> Result<(), NetworkError> {
        self.inner.send_reliable(p)
    }
    fn send_unreliable(&mut self, p: &[u8]) -> Result<(), NetworkError> {
        self.inner.send_unreliable(p)
    }
    fn receive_reliable(&mut self) -> Vec<NetworkMessage> {
        self.inner.receive_reliable()
    }
    fn receive_unreliable(&mut self) -> Vec<NetworkMessage> {
        vec![]
    }
    fn wait_for_response_reliable(&mut self) -> Result<NetworkMessage, NetworkError> {
        Err(NetworkError::Timeout)
    }
    fn disconnect(&mut self) {
        self.inner.disconnect();
        self.pongs.clear();
    }
    fn is_connected(&self) -> bool {
        self.inner.is_connected()
    }
    fn observe_pongs(&mut self, enabled: bool) -> bool {
        self.pongs.clear();
        enabled
    }
    fn send_ping(&mut self, p: &[u8]) -> Result<(), NetworkError> {
        self.pings.push(p.to_vec());
        Ok(())
    }
    fn take_pongs(&mut self) -> Vec<NetworkPong> {
        std::mem::take(&mut self.pongs)
    }
}

#[test]
fn latency_requires_opt_in_and_does_not_affect_other_transports() {
    let (_, source) = telemetry_channel();
    let mut disabled = TelemetryWorker::new(source, ProbeTransport::new());
    disabled.try_connect();
    disabled.drive_heartbeat();
    assert!(disabled.transport.pings.is_empty());
    assert_eq!(disabled.transport.inner.sent_payloads().len(), 1); // Version only.
    let (_, source) = telemetry_channel();
    let unsupported = TelemetryWorker::new(source, MockTransport::new()).with_link_latency(true);
    assert!(unsupported.link_latency.is_none());
}

#[test]
fn latency_only_accepts_matching_pong_once_and_uses_monotonic_rtt() {
    let start = Instant::now();
    let nonce = [3; 16];
    let mut probe = LinkLatencyProbe {
        last_probe_at: Some(start),
        pending: Some((nonce, start)),
    };
    assert_eq!(probe.observe(&[4; 16], start + Duration::from_millis(1)), None);
    assert!(probe.pending.is_some());
    assert_eq!(probe.observe(&nonce, start + Duration::from_millis(47)), Some(Some(47)));
    assert_eq!(probe.observe(&nonce, start + Duration::from_millis(48)), None);
    assert!(!probe.due(start + Duration::from_millis(1999)));
    assert!(probe.due(start + Duration::from_secs(2)));
}

#[test]
fn latency_timeout_clears_once_and_late_pong_does_not_revive_it() {
    let start = Instant::now();
    let nonce = [3; 16];
    let mut probe = LinkLatencyProbe {
        last_probe_at: Some(start),
        pending: Some((nonce, start)),
    };
    assert!(!probe.expire(start + Duration::from_millis(2999)));
    assert!(probe.expire(start + Duration::from_secs(3)));
    assert!(!probe.expire(start + Duration::from_secs(4)));
    assert_eq!(probe.observe(&nonce, start + Duration::from_millis(3001)), None);
    probe.pending = Some((nonce, start));
    assert_eq!(probe.observe(&nonce, start + Duration::from_secs(3)), Some(None));
}

#[test]
fn worker_reports_timeout_directly_without_queue_and_keeps_one_pending_probe() {
    let (_, source) = telemetry_channel();
    let mut worker = TelemetryWorker::new(source, ProbeTransport::new()).with_link_latency(true);
    worker.try_connect();
    assert_eq!(worker.transport.pings.len(), 1);
    let sent = worker.link_latency.as_ref().unwrap().pending.unwrap().1;
    worker.drive_link_latency(sent + Duration::from_secs(1));
    assert_eq!(worker.transport.pings.len(), 1);
    worker.drive_link_latency(sent + Duration::from_secs(3));
    let payloads = worker.transport.inner.sent_payloads();
    assert_eq!(payloads.len(), 2);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&payloads[1]).unwrap(),
        serde_json::json!({
            "TelemetryLinkLatency": { "rtt_ms": null, "source": "station_websocket_ping_pong" }
        })
    );
    assert_eq!(worker.transport.pings.len(), 2); // Timeout cleared the old probe before starting another.
    let second_sent = worker.link_latency.as_ref().unwrap().pending.unwrap().1;
    worker.drive_link_latency(second_sent + Duration::from_secs(1));
    assert_eq!(worker.transport.inner.sent_payloads().len(), 2);
}

#[test]
fn worker_reconnect_discards_old_probe_pong_and_measurement() {
    let (_, source) = telemetry_channel();
    let mut worker = TelemetryWorker::new(source, ProbeTransport::new()).with_link_latency(true);
    worker.try_connect();
    let old_nonce = worker.transport.pings[0].clone();
    worker.transport.disconnect();
    worker.try_connect();
    let (new_nonce, sent) = worker.link_latency.as_ref().unwrap().pending.unwrap();
    assert_ne!(old_nonce, new_nonce);
    worker.transport.pongs.push(NetworkPong {
        payload: old_nonce,
        received_at: sent + Duration::from_millis(2),
    });
    worker.drive_link_latency(sent + Duration::from_millis(2));
    assert_eq!(worker.transport.inner.sent_payloads().len(), 2); // Two version announcements only.
    worker.transport.pongs.push(NetworkPong {
        payload: new_nonce.to_vec(),
        received_at: sent + Duration::from_millis(8),
    });
    worker.drive_link_latency(sent + Duration::from_millis(8));
    let last = worker.transport.inner.sent_payloads().last().unwrap();
    assert!(matches!(
        TelemetryCodecJson.decode(last).unwrap(),
        TelemetryEvent::TelemetryLinkLatency { rtt_ms: Some(8), .. }
    ));
}

fn config(port: u16) -> WebSocketTransportConfig {
    WebSocketTransportConfig {
        host: "127.0.0.1".into(),
        port,
        use_tls: false,
        custom_root_certs: None,
        basic_auth_credentials: None,
        digest_auth_credentials: None,
        endpoint_path: "/".into(),
        subprotocol: None,
        user_agent: "station-local-test".into(),
        heartbeat_interval: Duration::from_secs(10),
        heartbeat_timeout: Duration::from_secs(30),
    }
}

#[test]
fn latency_worker_loopback_websocket_measures_station_initiated_ping_and_reports_it() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (sender, receiver) = mpsc::channel();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut ws = tungstenite::accept(stream).unwrap();
        assert!(matches!(ws.read().unwrap(), tungstenite::Message::Binary(_))); // StationVersion.
        let tungstenite::Message::Ping(nonce) = ws.read().unwrap() else {
            panic!("expected station Ping");
        };
        assert_eq!(nonce.len(), 16);
        ws.send(tungstenite::Message::Pong(nonce)).unwrap();
        let tungstenite::Message::Binary(body) = ws.read().unwrap() else {
            panic!("expected RTT report");
        };
        let sample = TelemetryCodecJson.decode(&body).unwrap();
        assert!(
            matches!(&sample, TelemetryEvent::TelemetryLinkLatency { rtt_ms: Some(0..=2999), source } if source == LINK_LATENCY_SOURCE)
        );
        sender.send(sample).unwrap();
    });
    let (_, source) = telemetry_channel();
    let mut worker = TelemetryWorker::new(source, WebSocketTransport::new(config(port))).with_link_latency(true);
    worker.try_connect();
    let deadline = Instant::now() + Duration::from_secs(2);
    while receiver.try_recv().is_err() {
        assert!(Instant::now() < deadline, "loopback RTT report did not arrive");
        worker.drive_heartbeat();
        thread::sleep(Duration::from_millis(1));
    }
    server.join().unwrap();
}

#[test]
fn latency_websocket_drops_buffered_pong_observations_on_reconnect() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut first = tungstenite::accept(stream).unwrap();
        first.send(tungstenite::Message::Pong(vec![7; 16])).unwrap();
        first.send(tungstenite::Message::Binary(vec![1])).unwrap();
        let (stream, _) = listener.accept().unwrap();
        let _second = tungstenite::accept(stream).unwrap();
    });
    let mut transport = WebSocketTransport::new(config(port));
    assert!(transport.observe_pongs(true));
    transport.connect().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut observed = false;
    while !observed {
        assert!(Instant::now() < deadline);
        // The binary marker follows the Pong, leaving its observation buffered.
        observed = !transport.receive_reliable().is_empty();
        thread::sleep(Duration::from_millis(1));
    }
    transport.connect().unwrap();
    assert!(transport.take_pongs().is_empty());
    server.join().unwrap();
}
