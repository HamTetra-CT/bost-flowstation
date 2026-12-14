# Native telemetry integration

Bost FlowStation can send station state and events to an external monitoring
service through its existing native telemetry connection. This includes cell
frequencies, registered radios, group calls and individual calls. No Brew protocol
extension is needed to consume these events. Current-radio resynchronisation can
be enabled separately for a receiver that supports the new snapshot variants.

## HamTetra-CT default

A base station with a TLS Brew profile for `core.hamtetra.pt` and all active cells
on that network reports station metrics to the HamTetra-CT receiver over WSS on
port 443. It uses the station's existing Brew login and password. The automatic
feed excludes SDS, position, audio and private call identities. Event options
for an explicitly configured receiver remain configurable as described below.

An explicit `[telemetry]` destination overrides the default. Set
`[telemetry]` with `enabled = false` to disable reporting. The station also
suspends automatic reporting when it boots from a recovery configuration.

## Configure a receiver manually

For a manual receiver the three options `radio_state_snapshot`,
`report_link_latency` and `report_system_resources` are independent and
default to `false`. Enable each one only if the receiver supports it.
The last option also sends the SDR inventory in this build. The automatic
HamTetra-CT profile enables all three options for its dedicated receiver.

A [measured reference](rssi-reference.md) can add an estimated dBm value
to the `MsRssi` JSON event. The raw `rssi_dbfs` field remains available
with or without calibration. Radio snapshots retain the original dBFS value.

Add the following section to the station configuration, using the hostname, port
and credentials assigned by the telemetry service operator:

```toml
[telemetry]
host = "telemetry.example.net"
port = 443
use_tls = true
username = "YOUR_STATION_LOGIN"
password = "YOUR_TELEMETRY_PASSWORD"
```

`host` is a hostname or IP address, without a URL scheme or path. The station
connects to **`/`**; there is currently no configurable telemetry path. The remote
endpoint must accept the WebSocket subprotocol **`bluestation-telemetry-v2`**.
When sharing a listener with another protocol, route the upgrade by subprotocol
while preserving authentication headers.

Manual telemetry credentials are independent of `[brew]` and the dashboard
login. Both telemetry credential fields must be present together, or both omitted for a receiver that permits
anonymous access. A monitoring service should authenticate each station and bind
its events to that connection's authorised station identity; events do not carry
an authenticated station login in each payload.

For a private CA, set `ca_cert` to a file containing one DER certificate or one
or more PEM certificates. This option requires `use_tls = true` and replaces the
system trust store for this connection with the supplied CA certificates. TLS
validates the destination certificate. Basic authentication over an unencrypted
connection exposes the credentials to anyone who can observe that connection.

The included `bluestation-telemetry` receiver can be used to inspect the native
events. It accepts `--listen`, `--cert`, `--key` and `--auth-file`. Its auth file
contains `username:<argon2-phc-hash>` entries; `--generate-credential` generates an
entry interactively. This receiver prints events; it is not a persistent
monitoring database or dashboard.

## Transport and encoding

Each event is JSON encoded inside a **WebSocket binary message**. The JSON uses
the externally tagged `TelemetryEvent` enum, for example:

```json
{"GroupCallStarted":{"call_id":42,"gssi":910,"caller_issi":1234567,"carrier_num":1521,"ts":2,"priority":0}}
```

This is different from the local dashboard's flattened JSON representation.
The shared Rust types and JSON codec are the authoritative wire definitions:

- [TelemetryEvent and its payload types](../crates/tetra-entities/src/net_telemetry/events.rs)
- [JSON codec](../crates/tetra-entities/src/net_telemetry/codec.rs)
- [Station transport configuration](../bins/bluestation-bs/src/main.rs)
- [Reference receiver](../bins/bluestation-telemetry/src/main.rs)

The station sends `StationVersion` on each connection. Its `version`, `build` and
`upstream` fields are software identity strings, not station IDs. Receivers should
handle unneeded or future event variants without dropping the connection.

## Cells, frequencies and radio presence

`CellsSnapshot` contains `site_linked` and a `cells` array. The station emits this
snapshot when its snapshot worker starts and then every **10 seconds**, including
the current registration lists. Each cell includes:

| Field | Meaning |
| --- | --- |
| `id`, `primary` | Cell identity within this station and whether it is the primary cell. |
| `main_carrier`, `secondary_carrier` | Configured carrier numbers; the secondary carrier may be `null`. |
| `carriers[]` | Carrier numbers and their `tx_freq_hz` / `rx_freq_hz`, as integer Hz. |
| `mcc`, `mnc`, `colour_code`, `location_area` | Configured network and cell identity. |
| `sdr_shared_with` | IDs of the other cells on this station that use the same SDR. An empty array means a dedicated SDR. Older versions may omit the field. |
| `registered_issis`, `registered_radios` | Current registered ISSIs and their count on this cell. |
| `rf_state`, `rf_detail` | RF availability and detail; the state is `online`, `offline`, `starting`, `error`, or `null` before it is known. |

**TX is the base station's downlink; RX is its uplink.** Divide the Hz values by
1,000,000 for MHz. For example, 438125000 Hz is 438.1250 MHz. These are configured
carrier frequencies derived from the cell band plan, not measurements from a
frequency counter.

`MsRegistration` and `MsDeregistration` update presence between snapshots.
`MsTimeoutDrop` accompanies deregistration when a radio times out; coalesce the
two events rather than showing two departures. `MsCell` identifies a radio's cell
in a multi-cell station. A registration means the station still considers the
radio registered, not proof that a silent radio is currently reachable; see
[Radio presence](radio-presence.md).

`MsGroupsSnapshot` lists attached groups. `MsGroupCatalogSnapshot` additionally
describes group attachment and DGNA/static classification. Neither is a dedicated
report of the talkgroup currently selected on the radio. Keep group membership
separate from the destination last observed in a call.

## Optional current-radio and control-slot snapshots

Receivers supporting `RadioStateSnapshot` and `CellControlSnapshot` can recover
current radio details and explicit MCCH roles even when they missed earlier
events. Enable both snapshots explicitly in the existing telemetry section:

```toml
[telemetry]
host = "telemetry.example.net"
port = 443
use_tls = true
username = "YOUR_STATION_LOGIN"
password = "YOUR_TELEMETRY_PASSWORD"
radio_state_snapshot = true
```

The default is **false**, preserving the event set sent to older receivers. The
new variants leave all existing event payloads unchanged:

```json
{"RadioStateSnapshot":{"cell":0,"generation":2,"radios":[{"issi":1234567,"energy_saving_mode":1,"rssi_dbfs":-33.5,"last_uplink_age_ms":1500,"authenticated":null,"registration_encrypted":false}]}}
```

Each cell's MM owner emits its attached, currently registered radios every
**5 seconds**, on accepted registration, and in response to a telemetry reconnect.
Registration bursts are coalesced over 200 ms. After connecting, the worker asks
all MM/UMAC cell owners for fresh snapshots using a shared request generation; it drops
queued snapshots from a previous generation rather than replaying stale state.
No RF presence probe, registration command or radio timer change is involved.

The snapshot is scoped by the authenticated station and `cell`. An empty `radios`
list means that cell currently has no registered radios. `generation` is a u64
reconnect-request counter for this running station, shared by all cells; it is
not a globally unique station or boot ID.

`energy_saving_mode` is the granted mode. `rssi_dbfs` is the last finite uplink
RSSI, or null if unknown. `last_uplink_age_ms` is the elapsed age of the last
observed uplink, including an accepted registration even without an RSSI sample.
It does not depend on the station's wall clock. A receiver can reference this age
to its reception time, allowing for transport delay, and must not reset it when
merely refreshing the page or receiving another cell's state.

Contact age is **not RSSI sample age**. An accepted registration can update the
contact timestamp without supplying a new signal measurement. Do not use
`last_uplink_age_ms` to date or freshen `rssi_dbfs`; this snapshot does not carry
the signal sample's acquisition time. Keep it unknown unless a separate
`MsRssi` observation provides the required timing evidence.

`registration_encrypted` reports the ciphering decision from an accepted
registration: false means CLEAR, true means encrypted, and null means a
provisional/recovery client whose ciphering decision is not yet known. It is
separate from `MsSecurity.encrypting`, which reports observation of encrypted
uplink PDUs. `authenticated` remains null until a durable, registration-scoped
proof is available; the short-lived authentication gate cache is not proof.
A separately received positive `MsSecurity` observation still has its own meaning.

If the stack enters standby or telemetry becomes unavailable, mark the snapshot
stale instead of continuing to claim current RF reachability. These snapshots
recover radio and control-role state; they do not add active-call or group-catalog
replay.

## Timeslots and calls

Native `ts` and `peer_ts` values are **1-based, from 1 to 4**; do not add one.
Identify a slot by authenticated station, cell, carrier number and timeslot, not
by timeslot alone. Do not infer an MCCH label just from TS1 or `main_carrier`.

With the snapshot opt-in enabled, each running UMAC owner emits its schedulers'
explicit MCCH slot roles every **5 seconds** and promptly after a reconnect:

```json
{"CellControlSnapshot":{"cell":0,"generation":2,"mcch_slots":[{"carrier_num":1527,"ts":1}]}}
```

`generation` follows the same reconnect-request counter and stale-queue barrier
as `RadioStateSnapshot`. The reported role uses the same scheduler predicate as
actual common-control AACH generation. A normal primary scheduler reports its
TS1; a secondary scheduler in no-MCCH mode does not, because its TS1 can carry
traffic. Receivers must use the explicit cell/carrier/slot report, not recreate
that rule from configuration.

An empty `mcch_slots` list explicitly reports no MCCH on that cell. No report or
an expired report means unknown. Keep report freshness and RF availability
separate: this is the running scheduler's control-channel role, not a measurement
of radiated RF, instantaneous packet occupancy or subscriber coverage. An RF
error or a disconnected/stalled station must not retain an active MCCH indicator.

| Event | Useful fields and interpretation |
| --- | --- |
| `GroupCallStarted` | `call_id`, `gssi`, `caller_issi`, `carrier_num`, `ts`, `priority`. Starts a group call on a traffic channel. |
| `CallSpeakerChanged` | `call_id`, `is_group`, `dest_addr`, `speaker_issi`, `carrier_num`, `ts`. Updates the speaker and destination; `dest_addr` is a GSSI for a group or peer ISSI for an individual call. |
| `TsVoiceActivity` | `carrier_num`, `ts`, optional `speaker_issi`. A voice activity indication; it does **not** include a TG or call ID. |
| `GroupCallEnded` | `call_id`, `gssi`. Ends the group call and releases its displayed allocation. |
| `IndividualCallStarted` | `call_id`, `calling_issi`, `called_issi`, `simplex`, `carrier_num`, `ts`, optional `peer_carrier_num` / `peer_ts`, `priority`. `simplex = true` denotes half-duplex; `false` denotes full-duplex. |
| `IndividualCallEnded` | `call_id`. Ends the individual call; clear both allocations when peer-slot fields were present. |

Individual calls can be local to the RF station. A Brew voice feed alone is not
an adequate source for displaying all of those calls. Preserve the two different
endpoint ISSIs and both slot allocations when supplied.

Call IDs are local to a station and may be reused. Scope call state by the
authenticated station and call ID. Multi-cell stations also remap additional-cell
call IDs; do not interpret that remapping as a network-wide ID.

An allocated call can remain open during hangtime while nobody speaks. Display
call allocation separately from recent voice activity. There is no general
floor-release event in this stream: expire the voice highlight according to its
last activity timestamp, while keeping the call until its end event. A bare
`TsVoiceActivity` is insufficient to infer an unknown TG from a radio's list of
attached groups.

## Existing power and temperature reports

The existing `SysHealth` event carries `total_power_w` and a list of sensors.
Each sensor has `name`, `kind` and `value`; a `temperature` value is in degrees
Celsius. For example:

```json
{"SysHealth":{"total_power_w":2.8,"sensors":[{"name":"cpu_thermal temp1","kind":"temperature","value":60.0}]}}
```

These reports are collected approximately every two seconds. Available readings
depend on the host: Raspberry Pi 5 PMIC rails, x86 RAPL package energy and battery
discharge do not describe the same electrical boundary. `total_power_w` is the
existing platform-dependent system estimate; it is neither calibrated wall-input
power nor RF transmitter output. Missing readings remain null. The additional
resource sampler below does not wait for these potentially slower firmware
queries and does not change their existing event format.

## Existing RF and stack diagnostics

The native worker already forwards `SdrHealth` and `TxQuality` when the SDR
path produces them. They apply to the primary cell (cell 0) when sent as
top-level events. In additional cells the same payload is nested under
`CellRf.event`, with the cell number given by `CellRf.cell`.

- `SdrHealth` contains optional SDR temperature in degrees Celsius and the
  actual RX and TX stage-gain readbacks in dB. Unknown temperature is null.
- `TxQuality` reports PAPR, EVM, I/Q offsets and imbalance, carrier leakage and
  occupied bandwidth. These are measurements of station-generated baseband,
  before the RF amplifier. `evm_carrier` identifies the measured carrier when
  available.
- `HealthSnapshot` reports the station monitor's overall level, individual
  health domains and uptime. It depends on the station's `[health]`
  configuration.

Receivers can expire RF metrics independently of system measurements or link
latency. The worker keeps `TxVisual` spectrum and constellation arrays local
to the dashboard. External monitoring receives the scalar RF diagnostics.

## Optional local system resources

A receiver supporting `SysResourceSnapshot` can enable
`report_system_resources = true` in the existing `[telemetry]` section. The flag
also enables the SDR inventory below and defaults to false. It adds no fields to the existing
`SysHealth` event, preserving its JSON and bitcode representation.

A dedicated kernel-reader thread samples the station host about every two
seconds, outside the RF stack. It reads only bounded `/proc/stat`,
`/proc/meminfo` and DeviceTree model properties; it does not wait for the firmware
commands used by the existing power/temperature collector. Reconnect requests
are coalesced within a 200 ms poll. The current connection generation is captured
before reading; the worker rejects queued reports from a previous generation.

```json
{"SysResourceSnapshot":{"generation":2,"cpu_logical_cores":4,"cpu_busy_percent":25.0,"memory_total_bytes":8000000000,"memory_available_bytes":6000000000,"board_model":"Raspberry Pi 5 Model B Rev 1.0","memory_installed_bytes":8589934592}}
```

All reading fields are nullable. CPU count is the number of online logical CPUs
reported by Linux, not a guessed board specification or a process CPU quota.
CPU percentage uses differences in the aggregate CPU counters, normalized to
0–100 for the whole host. Guest time is not double-counted; idle plus I/O wait is
treated as inactive. The first sample, counter reset/decrease, zero elapsed CPU
ticks, unavailable input or CPU hotplug leaves the percentage unknown. A new
connection resets the baseline rather than replaying an older percentage.

Memory is in bytes: Linux `MemTotal` is usable host RAM, and `MemAvailable` is
the kernel's estimate of memory available to new applications without swapping.
A receiver may derive used memory as total minus available and its percentage
from those two values. Do not substitute `MemFree` or process RSS. If available
memory is missing or invalid, capacity may remain known while used/percentage
stay unknown. This does not infer the board's commercial RAM capacity.

`board_model` is read from `/proc/device-tree/model`, with
`/sys/firmware/devicetree/base/model` as fallback. Reads are limited to 256 bytes;
only a bounded printable Raspberry Pi model label is exported, with trailing NUL
termination removed. Other hardware or unavailable/invalid model data yields
null. No serial number, hostname, MAC address or equipment identity is read or
inferred. Keep model independent of CPU count and RAM size.

`memory_installed_bytes` is a separate optional nominal hardware capacity. On a
confirmed Raspberry Pi model it is decoded from the documented DeviceTree
`system/linux,revision` property (four bytes, big-endian). For new-style revisions,
bit 23 selects the encoding and memory bits 20..22 identify capacities from
256 MiB through 16 GiB. Code 7 means Other and stays unknown; it is not assumed to
mean 32 GiB. Only unambiguous old-style entries in the official table are used;
ambiguous/unknown values stay unknown. The raw revision and serial are not
exported, and `/proc/cpuinfo` is not read.

Keep nominal capacity separate from usable Linux `memory_total_bytes` and from
used memory. A Pi marketed with 8 GB of RAM can report an installed capacity of
8 GiB while MemTotal is smaller because some RAM is reserved. Do not round up
MemTotal to guess installed capacity. If nominal capacity is unknown, label a
fallback explicitly as usable Linux RAM. Used memory and its percentage remain
based on MemTotal and MemAvailable, without counting hardware-reserved RAM as a
running application's usage.

Revision semantics: [official Raspberry Pi revision documentation](https://www.raspberrypi.com/documentation/computers/raspberry-pi.html#new-style-revision-codes).

Mark resource samples stale independently of RF and Ping data; six seconds is a
suitable receiver freshness bound for this cadence. Unknown readings must not
be displayed as zero utilization or zero capacity. Complete active-call replay
is still outside this resource event.

Linux field semantics: [kernel proc filesystem documentation](https://www.kernel.org/doc/html/latest/filesystems/proc.html).

## Optional active SDR inventory

With `report_system_resources = true`, each `CellsSnapshot` is followed by a
complete `SdrInventorySnapshot` for the current connection generation. The
station reports only known SoapySDR models whose devices have opened successfully
and whose cells have registered their PHY. Cells sharing a device report the
same label individually. The model is the label Bost resolves from the opened
device. The report omits configured device arguments, addresses and serials.

```json
{"SdrInventorySnapshot":{"generation":2,"cells":[{"cell":0,"model":"µCell BB"}]}}
```

Each snapshot replaces the previous inventory, including when the list is empty.
If no current model is known for an online cell, that cell is omitted. Receivers
should clear stale inventory after reconnect, when RF is no longer online, or
after missing several 10-second reports. The host board (`board_model`) and the
radio hardware (`model`) are separate observations. The existing
`CellsSnapshot` and `SdrHealth` payloads are unchanged.

## Optional station-measured link latency

A receiver that implements `TelemetryLinkLatency` can opt in with:

```toml
[telemetry]
# Keep the host, port, TLS and credentials configured above.
report_link_latency = true
```

The flag defaults to `false` for compatibility with receivers that reject unknown
event variants. It is independent of radio-state and equipment-identity export.
The station's telemetry worker initiates an RFC 6455 Ping every two seconds on
its existing authenticated WebSocket, with a random 16-byte nonce and at most one
probe pending. Only a Pong with the same nonce on that connection completes the
sample. Elapsed time comes from the station's monotonic clock:

```json
{"TelemetryLinkLatency":{"rtt_ms":47,"source":"station_websocket_ping_pong"}}
```

This measures the telemetry WebSocket round trip as observed by the station,
including transport and worker scheduling; it is not an ICMP ping, RF latency or
one-way delay. Milliseconds are whole numbers; a sub-millisecond result is zero.
The worker polls at up to 20 ms while awaiting a Pong; receiver and OS scheduling
can also contribute to the observed RTT. A three-second probe timeout reports
`rtt_ms: null`, which must clear any previously displayed RTT. Unmatched,
duplicate and late Pongs cannot refresh a sample. Disconnect/reconnect discards
pending probes and control-frame observations; an old measurement is never
queued onto a new connection. Samples are sent directly by the worker, with no
RF query, extra listener, configurable probe target or new dependency.

Receivers should mark samples stale after ten seconds without a fresh report and
clear them when the authenticated WebSocket ends. The existing ten-second
transport heartbeat and thirty-second disconnect timeout remain unchanged;
a failed latency sample alone does not disconnect the station or its radios.

## Reconnects and freshness

The WebSocket transport uses a 10-second heartbeat and a 30-second timeout. Failed connection attempts wait at least 15 seconds before retrying, even while local telemetry events continue arriving. Call
and registration events are sent as they are generated; the 10-second cell
snapshot interval is not the PTT update interval. The event queue is bounded and
events can be dropped, so the stream is not a durable audit log.

Mark connection freshness separately from the last reported cell configuration.
On loss of telemetry, mark the station's live call state unavailable rather than
leaving a speaker displayed indefinitely. Do not report every RF radio as
deregistered solely because its station's telemetry link disconnected.

After a reconnect, `StationVersion` is sent again and the next `CellsSnapshot`
can restore the current registration list and cell settings. **There is currently
no full active-call or group-catalog replay on reconnect.** A call which began
while the receiver was disconnected may therefore have an unknown destination
until a subsequent call event supplies it. Do not invent its start time, TG or
duration. Receivers that require complete call history must account for these
gaps explicitly.

High-rate `TxVisual` spectrum/constellation data stays on the local RF dashboard
and is filtered out of the network telemetry feed. Other event types, including
health, SDS and position data, may be present; consume and retain only the fields
required by the monitoring service.
