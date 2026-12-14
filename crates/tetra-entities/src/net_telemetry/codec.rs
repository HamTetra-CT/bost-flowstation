//! Telemetry codec — bitcode-based binary serialization of [`TelemetryEvent`]s.

use crate::{net_telemetry::events::TelemetryEvent, network::transports::NetworkError};

// ---------------------------------------------------------------------------
// Codecs
// ---------------------------------------------------------------------------

/// Codec for telemetry events using bitcode for serialization.
#[derive(Default)]
pub struct TelemetryCodecBitcode;

impl TelemetryCodecBitcode {
    /// Encode a [`TelemetryEvent`] to bitcode bytes.
    pub fn encode(&self, event: &TelemetryEvent) -> Vec<u8> {
        bitcode::encode(event)
    }

    /// Decode bitcode bytes into a [`TelemetryEvent`].
    pub fn decode(&self, payload: &[u8]) -> Result<TelemetryEvent, NetworkError> {
        bitcode::decode(payload).map_err(|e| NetworkError::SerializationError(format!("telemetry decode: {}", e)))
    }
}

/// Codec for telemetry events using JSON for serialization.
#[derive(Default)]
pub struct TelemetryCodecJson;

impl TelemetryCodecJson {
    /// Encode a [`TelemetryEvent`] to JSON bytes.
    pub fn encode(&self, event: &TelemetryEvent) -> Vec<u8> {
        if let TelemetryEvent::MsRssi { issi, rssi_dbfs } = event {
            if let Some(reference) = crate::rssi_reference::reading(*rssi_dbfs) {
                return encode_referenced_rssi(*issi, *rssi_dbfs, reference);
            }
        }
        serde_json::to_vec(event).unwrap_or_default()
    }

    /// Decode JSON bytes into a [`TelemetryEvent`].
    pub fn decode(&self, payload: &[u8]) -> Result<TelemetryEvent, NetworkError> {
        serde_json::from_slice(payload).map_err(|e| NetworkError::SerializationError(format!("telemetry decode: {}", e)))
    }
}

/// Extend the externally tagged JSON event without changing the existing Rust event or bitcode.
fn encode_referenced_rssi(issi: u32, rssi_dbfs: f32, reference: crate::rssi_reference::ReferencedRssi) -> Vec<u8> {
    #[derive(serde::Serialize)]
    enum Event {
        MsRssi {
            issi: u32,
            rssi_dbfs: f32,
            #[serde(flatten)]
            reference: crate::rssi_reference::ReferencedRssi,
        },
    }
    serde_json::to_vec(&Event::MsRssi { issi, rssi_dbfs, reference }).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_reports_preserve_json_and_bitcode_wire_values() {
        let samples = [
            serde_json::json!({"RadioStateSnapshot":{"cell":0,"generation":2,"radios":[{
                "issi":1234567,"energy_saving_mode":1,"rssi_dbfs":-33.5,
                "last_uplink_age_ms":1500,"authenticated":null,"registration_encrypted":false
            }]}}),
            serde_json::json!({"CellControlSnapshot":{"cell":0,"generation":2,
                "mcch_slots":[{"carrier_num":1527,"ts":1}]
            }}),
            serde_json::json!({"CellControlSnapshot":{"cell":1,"generation":2,"mcch_slots":[]}}),
            serde_json::json!({"TelemetryLinkLatency":{"rtt_ms":null,"source":"station_websocket_ping_pong"}}),
            serde_json::json!({"SysResourceSnapshot":{"generation":2,"cpu_logical_cores":4,
                "cpu_busy_percent":null,"memory_total_bytes":8000000000u64,
                "memory_available_bytes":6000000000u64,
                "board_model":"Raspberry Pi 5 Model B Rev 1.0","memory_installed_bytes":8589934592u64
            }}),
        ];
        for expected in samples {
            let event: TelemetryEvent = serde_json::from_value(expected.clone()).unwrap();
            let json = TelemetryCodecJson.encode(&event);
            assert_eq!(serde_json::from_slice::<serde_json::Value>(&json).unwrap(), expected);
            let binary = TelemetryCodecBitcode.encode(&event);
            let restored = TelemetryCodecBitcode.decode(&binary).unwrap();
            assert_eq!(serde_json::to_value(restored).unwrap(), expected);
        }
    }

    #[test]
    fn default_registration_bitcode_bytes_unchanged() {
        let bytes = [0x00, 0x00, 0x87, 0xd6, 0x12, 0x00];
        let event = TelemetryCodecBitcode.decode(&bytes).unwrap();
        assert!(matches!(event, TelemetryEvent::MsRegistration { issi: 1234567 }));
        assert_eq!(TelemetryCodecBitcode.encode(&event), bytes);
    }

    #[test]
    fn monitoring_receiver_contract_matches_native_json_and_bitcode_events() {
        // The monitoring receiver independently validates the same synthetic stream.
        // Re-encoding also catches extra JSON fields that Serde would otherwise ignore.
        let fixture: Vec<serde_json::Value> = serde_json::from_str(include_str!("fixtures/native-station-monitoring.json")).unwrap();
        assert_eq!(fixture.len(), 27);
        for (index, expected) in fixture.into_iter().enumerate() {
            let bytes = serde_json::to_vec(&expected).unwrap();
            let event = TelemetryCodecJson
                .decode(&bytes)
                .unwrap_or_else(|error| panic!("event {index}: {error}"));
            let json = TelemetryCodecJson.encode(&event);
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&json).unwrap(),
                expected,
                "JSON event {index}"
            );
            let binary = TelemetryCodecBitcode.encode(&event);
            let decoded = TelemetryCodecBitcode.decode(&binary).unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&TelemetryCodecJson.encode(&decoded)).unwrap(),
                expected,
                "bitcode event {index}"
            );
        }
    }

    #[test]
    fn radio_snapshot_extension_keeps_legacy_v2_json_and_bitcode_bytes() {
        // Captured by executing the unmodified codec at the stated upstream revision.
        let fixtures: serde_json::Value = serde_json::from_str(include_str!("fixtures/legacy-v2-3a7e896.json")).unwrap();
        assert_eq!(fixtures["source_commit"], "3a7e896222d46777d01ee8aaa63e67ed191220d1");
        for sample in fixtures["samples"].as_array().unwrap() {
            let payload = sample["event"].clone();
            let event: TelemetryEvent = serde_json::from_value(payload.clone()).unwrap();
            let hex = TelemetryCodecBitcode
                .encode(&event)
                .iter()
                .map(|value| format!("{value:02x}"))
                .collect::<String>();
            assert_eq!(hex, sample["bitcode_hex"].as_str().unwrap());
            let legacy: Vec<u8> = sample["bitcode_hex"]
                .as_str()
                .unwrap()
                .as_bytes()
                .chunks_exact(2)
                .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
                .collect();
            let restored = TelemetryCodecBitcode.decode(&legacy).unwrap();
            assert_eq!(serde_json::to_value(restored).unwrap(), payload);
        }
    }

    #[test]
    fn radio_state_snapshot_json_and_bitcode_roundtrip_preserve_unknown_and_clear() {
        let event = TelemetryEvent::RadioStateSnapshot {
            cell: 1,
            generation: 2,
            radios: vec![crate::net_telemetry::events::RadioStateInfo {
                issi: 1234567,
                energy_saving_mode: 1,
                rssi_dbfs: Some(-33.5),
                last_uplink_age_ms: 1500,
                authenticated: None,
                registration_encrypted: Some(false),
            }],
        };
        let expected = serde_json::json!({"RadioStateSnapshot":{"cell":1,"generation":2,"radios":[{
            "issi":1234567,"energy_saving_mode":1,"rssi_dbfs":-33.5,
            "last_uplink_age_ms":1500,"authenticated":null,"registration_encrypted":false
        }]}});
        let json = TelemetryCodecJson.encode(&event);
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&json).unwrap(), expected);
        let binary = TelemetryCodecBitcode.encode(&event);
        let restored = TelemetryCodecBitcode.decode(&binary).unwrap();
        assert_eq!(serde_json::to_value(restored).unwrap(), expected);
    }

    #[test]
    fn control_snapshot_json_and_bitcode_roundtrip_preserve_explicit_empty_and_slot_roles() {
        for (slots, expected_slots) in [
            (vec![], serde_json::json!([])),
            (
                vec![crate::net_telemetry::events::McchSlotInfo { carrier_num: 1527, ts: 1 }],
                serde_json::json!([{"carrier_num":1527,"ts":1}]),
            ),
        ] {
            let event = TelemetryEvent::CellControlSnapshot {
                cell: 1,
                generation: 2,
                mcch_slots: slots,
            };
            let expected = serde_json::json!({"CellControlSnapshot":{"cell":1,"generation":2,"mcch_slots":expected_slots}});
            let json = TelemetryCodecJson.encode(&event);
            assert_eq!(serde_json::from_slice::<serde_json::Value>(&json).unwrap(), expected);
            let binary = TelemetryCodecBitcode.encode(&event);
            assert_eq!(
                serde_json::to_value(TelemetryCodecBitcode.decode(&binary).unwrap()).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn station_link_latency_json_and_bitcode_roundtrip() {
        for rtt_ms in [None, Some(0), Some(73), Some(3000)] {
            let event = TelemetryEvent::TelemetryLinkLatency {
                rtt_ms,
                source: "station_websocket_ping_pong".into(),
            };
            let expected = serde_json::json!({"TelemetryLinkLatency":{"rtt_ms":rtt_ms,"source":"station_websocket_ping_pong"}});
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&TelemetryCodecJson.encode(&event)).unwrap(),
                expected
            );
            assert_eq!(
                serde_json::to_value(TelemetryCodecBitcode.decode(&TelemetryCodecBitcode.encode(&event)).unwrap()).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn system_resource_snapshot_json_and_bitcode_roundtrip_preserve_unknown_values() {
        for cpu_busy_percent in [None, Some(0.0), Some(25.5), Some(100.0)] {
            let event = TelemetryEvent::SysResourceSnapshot {
                generation: 2,
                cpu_logical_cores: Some(4),
                cpu_busy_percent,
                memory_total_bytes: Some(8589934592),
                memory_available_bytes: Some(6442450944),
                board_model: Some("Raspberry Pi 5 Model B Rev 1.0".into()),
                memory_installed_bytes: Some(8589934592),
            };
            let expected = serde_json::json!({"SysResourceSnapshot":{"generation":2,"cpu_logical_cores":4,
                "cpu_busy_percent":cpu_busy_percent,"memory_total_bytes":8589934592u64,
                "memory_available_bytes":6442450944u64,"board_model":"Raspberry Pi 5 Model B Rev 1.0","memory_installed_bytes":8589934592u64}});
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&TelemetryCodecJson.encode(&event)).unwrap(),
                expected
            );
            assert_eq!(
                serde_json::to_value(TelemetryCodecBitcode.decode(&TelemetryCodecBitcode.encode(&event)).unwrap()).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn test_roundtrip_bitcode_registration() {
        let codec = TelemetryCodecBitcode;
        let event = TelemetryEvent::MsRegistration { issi: 1234 };
        let bytes = codec.encode(&event);
        let decoded = codec.decode(&bytes).unwrap();
        let TelemetryEvent::MsRegistration { issi } = decoded else {
            panic!("expected Registration");
        };
        assert_eq!(issi, 1234);
    }

    #[test]
    fn test_json_rssi_unchanged_without_a_reference() {
        let event = TelemetryEvent::MsRssi { issi: 1234, rssi_dbfs: -35.0 };
        assert_eq!(TelemetryCodecJson.encode(&event), serde_json::to_vec(&event).unwrap());
    }

    #[test]
    fn test_referenced_rssi_preserves_raw_event_and_legacy_decode() {
        let reference = crate::rssi_reference::reading_from_offset(-35.0, -50.0).unwrap();
        let payload = encode_referenced_rssi(1234, -35.0, reference);
        let value: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        let rssi = &value["MsRssi"];
        assert_eq!(rssi["rssi_dbfs"], -35.0);
        assert_eq!(rssi["rssi_dbm"], -85.0);
        assert_eq!(rssi["rssi_dbm_mode"], "one-point-reference");
        assert_eq!(rssi["rssi_offset_db"], -50.0);
        assert!(matches!(TelemetryCodecJson.decode(&payload), Ok(TelemetryEvent::MsRssi { issi: 1234, rssi_dbfs }) if rssi_dbfs == -35.0));
    }

    #[test]
    fn test_roundtrip_json_registration() {
        let codec = TelemetryCodecJson;
        let event = TelemetryEvent::MsRegistration { issi: 1234 };
        let bytes = codec.encode(&event);
        let decoded = codec.decode(&bytes).unwrap();
        let TelemetryEvent::MsRegistration { issi } = decoded else {
            panic!("expected Registration");
        };
        assert_eq!(issi, 1234);
    }

    #[test]
    fn test_decode_invalid_bytes() {
        let codec = TelemetryCodecBitcode;
        assert!(codec.decode(&[0xFF, 0x00]).is_err());
    }
}
