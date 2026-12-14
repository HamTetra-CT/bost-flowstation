//! Offline evidence checks for a possible future BREW extension.
//! This is an integration-test binary only. It has no network, SDR, scheduler,
//! capability, READY or RECEIPT output. Matching a synthetic trace proves
//! consistency, never that a particular radio heard anything.
use serde::Deserialize;
use std::collections::HashSet;
use tetra_core::{BitBuffer, TxState};
use tetra_pdus::cmce::{
    enums::{call_timeout::CallTimeout, transmission_grant::TransmissionGrant},
    fields::basic_service_information::BasicServiceInformation,
    pdus::{d_info::DInfo, d_setup::DSetup, u_info::UInfo},
};
use tetra_saps::control::enums::{circuit_mode_type::CircuitModeType, communication_type::CommunicationType as Mode};
use tetra_saps::lcmc::enums::ul_dl_assignment::UlDlAssignment;
use uuid::Uuid;

// The assignment is an immutable observation of one authorised group leg.
// The network epoch and assignment generation must be captured at ingress,
// not inferred later from a current 14-bit ID.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Leg {
    session: Uuid,
    call: Uuid,
    rf_call: u16,
    cell: u32,
    assignment: u64,
    source: u32,
    group: u32,
}
impl Leg {
    fn valid(self) -> bool {
        !self.session.is_nil()
            && !self.call.is_nil()
            && (1..=0x3fff).contains(&self.rf_call)
            && self.cell != 0
            && self.assignment != 0
            && (1..0xff_ffff).contains(&self.source)
            && (1..0xff_ffff).contains(&self.group)
            && self.group != 9990
    }
    fn matches(self, bits: &BitBuffer, mode: Mode) -> bool {
        let mut b = bits.clone();
        let Ok(p) = DSetup::from_bitbuf(&mut b) else {
            return false;
        };
        let profile = &p.basic_service_information;
        self.valid()
            && b.get_len_remaining() == 0
            && self.rf_call == p.call_identifier
            && profile.communication_type == mode
            && profile.circuit_mode_type == CircuitModeType::TchS
            && !profile.encryption_flag
            && profile.speech_service == Some(0)
            && !p.simplex_duplex_selection
            && !p.hook_method_selection
            && p.calling_party_address_ssi == Some(self.source)
            && p.calling_party_extension.is_none()
            && p.temporary_address.is_none()
            && p.external_subscriber_number.is_none()
            && p.dm_ms_address.is_none()
            && p.facility.is_none()
            && p.proprietary.is_none()
            && p.notification_indicator.is_none()
            && p.call_priority == 0
            && (mode != Mode::Broadcast
                || (p.call_time_out == CallTimeout::T30s
                    && !p.transmission_request_permission
                    && matches!(
                        p.transmission_grant,
                        TransmissionGrant::GrantedToOtherUser | TransmissionGrant::NotGranted
                    )))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Trace {
    Invalid,
    SetupOnly,
    IndividualResponseOnly,
    Duplicate,
}

// This profile accepts only an explicit TG. ALL_MOBILES is intentionally
// excluded even when the binary Core control would otherwise be valid.
fn broadcast_trace(
    control: &[u8],
    leg: Leg,
    current: Leg,
    setup: &BitBuffer,
    allocation: UlDlAssignment,
    tx: TxState,
    elapsed_ms: u64,
) -> Trace {
    if control.len() != 28
        || control[..4] != [0xf4, 0x32, 1, 1]
        || control[4..20] != *leg.call.as_bytes()
        || control[20..24] != leg.source.to_le_bytes()
        || control[24..28] != leg.group.to_le_bytes()
        || leg != current
        || elapsed_ms >= 3000
        || allocation != UlDlAssignment::Dl
        || tx != TxState::Transmitted
        || !leg.matches(setup, Mode::Broadcast)
    {
        return Trace::Invalid;
    }
    Trace::SetupOnly
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Poll {
    op: String,
    key: Key,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Key {
    call: String,
    request: String,
    group: u32,
}
fn valid_poll(control: &[u8], leg: Leg, expected: Uuid) -> bool {
    if control.len() > 512 || expected.is_nil() || expected == leg.call {
        return false;
    }
    let Some(body) = control.strip_prefix(&[0xf4, 0x33, 1]).and_then(|b| b.strip_suffix(&[0])) else {
        return false;
    };
    let Ok(p) = serde_json::from_slice::<Poll>(body) else {
        return false;
    };
    p.op == "poll" && p.key.group == leg.group && p.key.call == leg.call.to_string() && p.key.request == expected.to_string()
}

// These values must come from the authenticated registration at reception
// and its current status, independently of any name in the BREW poll.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Member {
    issi: u32,
    generation: u64,
    affiliated_ms: u64,
    group: u32,
    cell: u32,
    eligible: bool,
}
#[derive(Clone, Copy, PartialEq, Eq)]
struct Context {
    leg: Leg,
    request: Uuid,
}
struct Window {
    context: Context,
    from_ms: u64,
    deadline_ms: u64,
    seen: HashSet<u32>,
}

// One cell per replay. Never assume that the same 14-bit call ID can be
// reused safely in a different session. No retirement interval is proven.
struct Replay {
    cell: u32,
    used: HashSet<u16>,
    active: Option<Window>,
}
impl Replay {
    fn new(cell: u32) -> Self {
        Self {
            cell,
            used: HashSet::new(),
            active: None,
        }
    }
    fn close(&mut self) {
        self.active = None;
    }
    fn arm(
        &mut self,
        ctx: Context,
        control: &[u8],
        setup: &BitBuffer,
        request: &BitBuffer,
        tx: TxState,
        requested_ms: u64,
        transmitted_ms: u64,
        parent_deadline_ms: u64,
    ) -> bool {
        let leg = ctx.leg;
        let deadline_ms = parent_deadline_ms.min(requested_ms.saturating_add(5000));
        if self.active.is_some()
            || self.cell != leg.cell
            || self.used.contains(&leg.rf_call)
            || transmitted_ms < requested_ms
            || transmitted_ms >= deadline_ms
            || tx != TxState::Transmitted
            || !valid_poll(control, leg, ctx.request)
            || !leg.matches(setup, Mode::P2MpAcked)
        {
            return false;
        }
        if !Self::valid_request(leg, request) {
            return false;
        }
        self.used.insert(leg.rf_call);
        self.active = Some(Window {
            context: ctx,
            from_ms: transmitted_ms,
            deadline_ms,
            seen: HashSet::new(),
        });
        true
    }
    fn valid_request(leg: Leg, request: &BitBuffer) -> bool {
        // Minimal D-INFO only. Optional modifications, subsets and address
        // lists require separate radio evidence and are outside this model.
        let mut bits = request.clone();
        if bits.get_len_remaining() != 22 {
            return false;
        }
        let Ok(info) = DInfo::from_bitbuf(&mut bits) else {
            return false;
        };
        if bits.get_len_remaining() != 0
            || !info.poll_request
            || info.reset_call_time_out_timer_t310_
            || info.call_identifier != leg.rf_call
        {
            return false;
        }
        true
    }
    // A listener joining after the last poll cannot be attributed a response
    // until another D-INFO for this same transaction is independently observed.
    // Repetitions never restart the collection window or clear the seen set.
    fn repeat_observed(&mut self, ctx: Context, request: &BitBuffer, tx: TxState, at_ms: u64) -> bool {
        let Some(w) = self.active.as_mut() else {
            return false;
        };
        if ctx != w.context || at_ms >= w.deadline_ms {
            self.close();
            return false;
        }
        if at_ms <= w.from_ms || tx != TxState::Transmitted || !Self::valid_request(ctx.leg, request) {
            return false;
        }
        w.from_ms = at_ms;
        true
    }
    fn inspect(
        &mut self,
        captured: Context,
        current: Context,
        sender: Member,
        registration: Member,
        received_ms: u64,
        now_ms: u64,
        reply: &BitBuffer,
    ) -> Trace {
        let Some(w) = self.active.as_mut() else {
            return Trace::Invalid;
        };
        if current != w.context || now_ms >= w.deadline_ms {
            self.close();
            return Trace::Invalid;
        }
        if captured != current
            || sender != registration
            || !sender.eligible
            || sender.generation == 0
            || sender.affiliated_ms > w.from_ms
            || sender.cell != current.leg.cell
            || sender.group != current.leg.group
            || sender.issi == current.leg.source
            || !(1..0xff_ffff).contains(&sender.issi)
            || received_ms < w.from_ms
            || received_ms > now_ms
        {
            return Trace::Invalid;
        }
        let mut bits = reply.clone();
        if bits.get_len_remaining() != 21 {
            return Trace::Invalid;
        }
        let Ok(p) = UInfo::from_bitbuf(&mut bits) else {
            return Trace::Invalid;
        };
        if bits.get_len_remaining() != 0
            || p.call_identifier != current.leg.rf_call
            || !p.poll_response
            || p.modify.is_some()
            || p.dtmf.is_some()
            || p.facility.is_some()
            || p.proprietary.is_some()
        {
            return Trace::Invalid;
        }
        if w.seen.contains(&sender.issi) {
            return Trace::Duplicate;
        }
        if w.seen.len() >= 2048 {
            return Trace::Invalid;
        }
        w.seen.insert(sender.issi);
        Trace::IndividualResponseOnly
    }
}

// All inputs below are synthetic. They use Bost's actual bit codecs.
fn context() -> Context {
    Context {
        leg: Leg {
            session: Uuid::new_v4(),
            call: Uuid::new_v4(),
            rf_call: 17,
            cell: 1,
            assignment: 8,
            source: 100,
            group: 424001,
        },
        request: Uuid::new_v4(),
    }
}
fn member() -> Member {
    Member {
        issi: 100001,
        generation: 1,
        affiliated_ms: 10,
        group: 424001,
        cell: 1,
        eligible: true,
    }
}
fn broadcast(c: Context) -> Vec<u8> {
    let mut packet = vec![0xf4, 0x32, 1, 1];
    packet.extend(c.leg.call.as_bytes());
    packet.extend(c.leg.source.to_le_bytes());
    packet.extend(c.leg.group.to_le_bytes());
    packet
}
fn poll(c: Context) -> Vec<u8> {
    let mut packet = vec![0xf4, 0x33, 1];
    let json = serde_json::json!({"op":"poll","key":{"group":c.leg.group,"call":c.leg.call.to_string(),"request":c.request.to_string()}});
    packet.extend(serde_json::to_vec(&json).unwrap());
    packet.push(0);
    packet
}
fn setup(c: Context, mode: Mode) -> DSetup {
    DSetup {
        call_identifier: c.leg.rf_call,
        call_time_out: CallTimeout::T30s,
        hook_method_selection: false,
        simplex_duplex_selection: false,
        basic_service_information: BasicServiceInformation {
            circuit_mode_type: CircuitModeType::TchS,
            encryption_flag: false,
            communication_type: mode,
            slots_per_frame: None,
            speech_service: Some(0),
        },
        transmission_grant: TransmissionGrant::GrantedToOtherUser,
        transmission_request_permission: false,
        call_priority: 0,
        notification_indicator: None,
        temporary_address: None,
        calling_party_address_ssi: Some(c.leg.source),
        calling_party_extension: None,
        external_subscriber_number: None,
        facility: None,
        dm_ms_address: None,
        proprietary: None,
    }
}
fn bits(p: DSetup) -> BitBuffer {
    let mut b = BitBuffer::new_autoexpand(120);
    p.to_bitbuf(&mut b).unwrap();
    b.seek(0);
    b
}
fn request(id: u16, ask: bool) -> BitBuffer {
    let mut b = BitBuffer::new_autoexpand(80);
    DInfo {
        call_identifier: id,
        reset_call_time_out_timer_t310_: false,
        poll_request: ask,
        new_call_identifier: None,
        call_time_out: None,
        call_time_out_set_up_phase_t301_t302_: None,
        call_ownership: None,
        modify: None,
        call_status: None,
        temporary_address: None,
        notification_indicator: None,
        poll_response_percentage: None,
        poll_response_number: None,
        dtmf: None,
        facility: None,
        poll_response_addresses: None,
        proprietary: None,
    }
    .to_bitbuf(&mut b)
    .unwrap();
    b.seek(0);
    b
}
fn response(id: u16, answer: bool, modify: Option<u64>) -> BitBuffer {
    let mut b = BitBuffer::new_autoexpand(80);
    UInfo {
        call_identifier: id,
        poll_response: answer,
        modify,
        dtmf: None,
        facility: None,
        proprietary: None,
    }
    .to_bitbuf(&mut b)
    .unwrap();
    b.seek(0);
    b
}
fn arm(r: &mut Replay, c: Context) -> bool {
    r.arm(
        c,
        &poll(c),
        &bits(setup(c, Mode::P2MpAcked)),
        &request(c.leg.rf_call, true),
        TxState::Transmitted,
        100,
        200,
        5100,
    )
}
#[test]
fn broadcast_is_a_single_explicit_group_and_downlink_only() {
    let c = context();
    let good = bits(setup(c, Mode::Broadcast));
    let packet = broadcast(c);
    let inspect = |p: &BitBuffer| broadcast_trace(&packet, c.leg, c.leg, p, UlDlAssignment::Dl, TxState::Transmitted, 2999);
    assert_eq!(inspect(&good), Trace::SetupOnly);
    for mode in [Mode::P2p, Mode::P2Mp, Mode::P2MpAcked] {
        assert_eq!(inspect(&bits(setup(c, mode))), Trace::Invalid);
    }
    for grant in [TransmissionGrant::Granted, TransmissionGrant::RequestQueued] {
        let mut p = setup(c, Mode::Broadcast);
        p.transmission_grant = grant;
        assert_eq!(inspect(&bits(p)), Trace::Invalid);
    }
    let mut p = setup(c, Mode::Broadcast);
    p.transmission_request_permission = true;
    assert_eq!(inspect(&bits(p)), Trace::Invalid);
    for mode in [UlDlAssignment::Both, UlDlAssignment::Ul, UlDlAssignment::Augmented] {
        assert_eq!(
            broadcast_trace(&packet, c.leg, c.leg, &good, mode, TxState::Transmitted, 1),
            Trace::Invalid
        );
    }
    for gssi in [0, 9990, 0xff_ffff, u32::MAX] {
        let mut other = c;
        other.leg.group = gssi;
        assert_eq!(
            broadcast_trace(
                &broadcast(other),
                other.leg,
                other.leg,
                &good,
                UlDlAssignment::Dl,
                TxState::Transmitted,
                1
            ),
            Trace::Invalid
        );
    }
}
#[test]
fn broadcast_never_infers_readiness_from_queue_or_llc() {
    let c = context();
    let good = bits(setup(c, Mode::Broadcast));
    let packet = broadcast(c);
    let check = |bytes: &[u8], leg: Leg, tx, t| broadcast_trace(bytes, c.leg, leg, &good, UlDlAssignment::Dl, tx, t);
    for tx in [TxState::Pending, TxState::Discarded, TxState::Lost, TxState::Acknowledged] {
        assert_eq!(check(&packet, c.leg, tx, 1), Trace::Invalid);
    }
    for leg in [
        Leg {
            session: Uuid::new_v4(),
            ..c.leg
        },
        Leg { assignment: 9, ..c.leg },
        Leg { cell: 2, ..c.leg },
    ] {
        assert_eq!(check(&packet, leg, TxState::Transmitted, 0), Trace::Invalid);
    }
    assert_eq!(check(&packet, c.leg, TxState::Transmitted, 3000), Trace::Invalid);
    for len in 0..packet.len() {
        assert_eq!(check(&packet[..len], c.leg, TxState::Transmitted, 1), Trace::Invalid);
    }
    for i in [0, 1, 2, 3, 4, 20, 24] {
        let mut bad = packet.clone();
        bad[i] ^= 1;
        assert_eq!(check(&bad, c.leg, TxState::Transmitted, 1), Trace::Invalid);
    }
}
#[test]
fn ordinary_group_setup_or_llc_ack_is_not_an_acknowledged_call() {
    let c = context();
    let mut r = Replay::new(1);
    for mode in [Mode::P2p, Mode::P2Mp, Mode::Broadcast] {
        assert!(!r.arm(
            c,
            &poll(c),
            &bits(setup(c, mode)),
            &request(17, true),
            TxState::Transmitted,
            100,
            200,
            5100
        ));
    }
    for tx in [TxState::Pending, TxState::Discarded, TxState::Lost, TxState::Acknowledged] {
        assert!(!r.arm(
            c,
            &poll(c),
            &bits(setup(c, Mode::P2MpAcked)),
            &request(17, true),
            tx,
            100,
            200,
            5100
        ));
    }
    for invalid in [request(17, false), request(18, true)] {
        assert!(!r.arm(
            c,
            &poll(c),
            &bits(setup(c, Mode::P2MpAcked)),
            &invalid,
            TxState::Transmitted,
            100,
            200,
            5100
        ));
    }
    assert!(r.active.is_none());
    assert!(arm(&mut r, c));
    assert!(r.active.as_ref().unwrap().seen.is_empty());
}
#[test]
fn poll_key_is_strict_and_bound_to_the_actual_context() {
    let c = context();
    let bytes = poll(c);
    let good = |p: &[u8]| valid_poll(p, c.leg, c.request);
    assert!(good(&bytes));
    for n in 0..bytes.len() {
        assert!(!good(&bytes[..n]));
    }
    let mut bad = bytes.clone();
    bad[2] = 2;
    assert!(!good(&bad));
    let mut bad = bytes.clone();
    bad.push(0);
    assert!(!good(&bad));
    let mut bad = bytes.clone();
    bad.splice(3..3, vec![b' '; 513]);
    assert!(!good(&bad));
    let mut bad = bytes.clone();
    bad.splice(4..4, b"\"extra\":1,".iter().copied());
    assert!(!good(&bad));
    for key in [Uuid::nil(), Uuid::new_v4(), c.leg.call] {
        assert!(!good(&poll(Context { request: key, ..c })));
    }
    assert!(!good(&poll(Context {
        leg: Leg { group: 91, ..c.leg },
        ..c
    })));
    assert!(!good(&poll(Context {
        leg: Leg {
            call: Uuid::new_v4(),
            ..c.leg
        },
        ..c
    })));
}
#[test]
fn observed_sender_must_match_current_radio_affiliation_and_response() {
    let c = context();
    let m = member();
    let mut r = Replay::new(1);
    assert!(arm(&mut r, c));
    let reply = response(17, true, None);
    for bad in [
        Member { issi: 100, ..m },
        Member { issi: 0xff_ffff, ..m },
        Member { eligible: false, ..m },
        Member { cell: 2, ..m },
        Member { group: 91, ..m },
        Member { generation: 0, ..m },
    ] {
        assert_eq!(r.inspect(c, c, bad, bad, 201, 202, &reply), Trace::Invalid);
    }
    assert_eq!(r.inspect(c, c, m, Member { generation: 2, ..m }, 201, 202, &reply), Trace::Invalid);
    for bad in [
        response(18, true, None),
        response(17, false, None),
        response(17, true, Some(1)),
        BitBuffer::new(20),
    ] {
        assert_eq!(r.inspect(c, c, m, m, 201, 202, &bad), Trace::Invalid);
    }
    assert!(r.active.as_ref().unwrap().seen.is_empty());
    assert_eq!(r.inspect(c, c, m, m, 201, 202, &reply), Trace::IndividualResponseOnly);
    assert_eq!(r.inspect(c, c, m, m, 201, 203, &reply), Trace::Duplicate);
    let late = Member { issi: m.issi + 1, ..m };
    assert_eq!(r.inspect(c, c, late, late, 5098, 5099, &reply), Trace::IndividualResponseOnly);
    assert_eq!(r.active.as_ref().unwrap().seen.len(), 2);
}
#[test]
fn replay_late_reply_and_renewal_never_extend_the_window() {
    let c = context();
    let m = member();
    let reply = response(17, true, None);
    let mut r = Replay::new(1);
    assert!(arm(&mut r, c));
    assert_eq!(r.inspect(c, c, m, m, 199, 210, &reply), Trace::Invalid);
    assert_eq!(r.inspect(c, c, m, m, 208, 207, &reply), Trace::Invalid);
    assert!(!r.arm(
        c,
        &poll(c),
        &bits(setup(c, Mode::P2MpAcked)),
        &request(17, true),
        TxState::Transmitted,
        4000,
        4001,
        9000
    ));
    assert_eq!(r.inspect(c, c, m, m, 5099, 5100, &reply), Trace::Invalid);
    assert!(r.active.is_none());
    assert!(!arm(&mut r, context()));
    let mut r = Replay::new(1);
    assert!(r.arm(
        c,
        &poll(c),
        &bits(setup(c, Mode::P2MpAcked)),
        &request(17, true),
        TxState::Transmitted,
        100,
        200,
        300
    ));
    assert_eq!(r.inspect(c, c, m, m, 300, 300, &reply), Trace::Invalid);
}
#[test]
fn reused_local_id_does_not_identify_a_network_transaction() {
    let c = context();
    let m = member();
    let reply = response(17, true, None);
    for changed in [
        Context {
            request: Uuid::new_v4(),
            ..c
        },
        Context {
            leg: Leg { assignment: 10, ..c.leg },
            ..c
        },
        Context {
            leg: Leg {
                session: Uuid::new_v4(),
                ..c.leg
            },
            ..c
        },
        Context {
            leg: Leg {
                call: Uuid::new_v4(),
                ..c.leg
            },
            ..c
        },
    ] {
        let mut r = Replay::new(1);
        assert!(arm(&mut r, c));
        assert_eq!(r.inspect(changed, c, m, m, 203, 204, &reply), Trace::Invalid);
        assert_eq!(r.inspect(c, changed, m, m, 203, 204, &reply), Trace::Invalid);
        assert!(r.active.is_none());
        assert!(!arm(&mut r, changed));
    }
    let mut r = Replay::new(1);
    assert!(arm(&mut r, c));
    r.close();
    assert_eq!(r.inspect(c, c, m, m, 210, 210, &reply), Trace::Invalid);
}

// A replay consumes a call's state on release, timeout or loss of the
// authenticated context. It records only counts, never plays or relays audio.
struct BroadcastTimeline {
    leg: Leg,
    opened_ms: Option<u64>,
    ended: bool,
    frames: usize,
}
impl BroadcastTimeline {
    fn new(leg: Leg) -> Self {
        Self {
            leg,
            opened_ms: None,
            ended: false,
            frames: 0,
        }
    }
    fn observe_setup(&mut self, control: &[u8], current: Leg, setup: &BitBuffer, allocation: UlDlAssignment, tx: TxState, elapsed_ms: u64) {
        if self.ended || self.opened_ms.is_some() {
            return;
        }
        if broadcast_trace(control, self.leg, current, setup, allocation, tx, elapsed_ms) == Trace::SetupOnly {
            self.opened_ms = Some(elapsed_ms);
        } else if current != self.leg || elapsed_ms >= 3000 || matches!(tx, TxState::Lost | TxState::Discarded) {
            self.ended = true;
        }
    }
    fn observe_media(&mut self, packet: &[u8], current: Leg, elapsed_ms: u64) {
        use tetra_entities::net_brew::protocol::{BrewMessage, CALL_STATE_GROUP_IDLE, FRAME_TYPE_TRAFFIC_CHANNEL, parse_brew_message};
        if self.ended {
            return;
        }
        if current != self.leg || self.opened_ms.is_some_and(|t| elapsed_ms < t || elapsed_ms - t >= 30000) {
            self.ended = true;
            return;
        }
        if !matches!(packet.len(), 19 | 56) {
            return;
        }
        match parse_brew_message(packet) {
            Ok(BrewMessage::CallControl(p))
                if packet.len() == 19 && p.call_state == CALL_STATE_GROUP_IDLE && p.identifier == self.leg.call =>
            {
                self.ended = true;
            }
            Ok(BrewMessage::Frame(f))
                if self.opened_ms.is_some()
                    && f.identifier == self.leg.call
                    && f.frame_type == FRAME_TYPE_TRAFFIC_CHANNEL
                    && f.length_bits == 288
                    && f.data.len() == 36
                    && f.data[0] == 0
                    && f.data[35] & 0x3f == 0 =>
            {
                self.frames += 1
            }
            _ => {}
        }
    }
}
#[test]
fn broadcast_trace_excludes_early_foreign_and_post_release_audio() {
    use tetra_entities::net_brew::protocol::{build_group_idle, build_voice_frame};
    let c = context();
    let packet = broadcast(c);
    let good = bits(setup(c, Mode::Broadcast));
    let frame = build_voice_frame(&c.leg.call, 288, &[0; 36]);
    let mut trace = BroadcastTimeline::new(c.leg);
    trace.observe_setup(&packet, c.leg, &good, UlDlAssignment::Dl, TxState::Pending, 10);
    trace.observe_media(&frame, c.leg, 15);
    assert_eq!(trace.frames, 0);
    trace.observe_setup(&packet, c.leg, &good, UlDlAssignment::Dl, TxState::Transmitted, 20);
    trace.observe_media(&build_voice_frame(&Uuid::new_v4(), 288, &[0; 36]), c.leg, 21);
    trace.observe_media(&build_voice_frame(&c.leg.call, 287, &[0; 36]), c.leg, 22);
    trace.observe_media(&build_voice_frame(&c.leg.call, 288, &[1; 36]), c.leg, 23);
    trace.observe_media(&frame[..55], c.leg, 24);
    trace.observe_media(&build_group_idle(&Uuid::new_v4(), 0), c.leg, 25);
    assert_eq!(trace.frames, 0);
    trace.observe_media(&frame, c.leg, 30);
    assert_eq!(trace.frames, 1);
    trace.observe_media(&build_group_idle(&c.leg.call, 0), c.leg, 90);
    trace.observe_setup(&packet, c.leg, &good, UlDlAssignment::Dl, TxState::Transmitted, 95);
    trace.observe_media(&frame, c.leg, 100);
    assert!(trace.ended);
    assert_eq!(trace.frames, 1);
}
#[test]
fn broadcast_repeated_setup_does_not_extend_deadline_or_restore_a_retired_context() {
    use tetra_entities::net_brew::protocol::build_voice_frame;
    let c = context();
    let packet = broadcast(c);
    let good = bits(setup(c, Mode::Broadcast));
    let frame = build_voice_frame(&c.leg.call, 288, &[0; 36]);
    for (current, at) in [
        (c.leg, 30100),
        (Leg { assignment: 9, ..c.leg }, 180),
        (
            Leg {
                session: Uuid::new_v4(),
                ..c.leg
            },
            180,
        ),
    ] {
        let mut trace = BroadcastTimeline::new(c.leg);
        trace.observe_setup(&packet, c.leg, &good, UlDlAssignment::Dl, TxState::Transmitted, 100);
        trace.observe_setup(&packet, c.leg, &good, UlDlAssignment::Dl, TxState::Transmitted, 150);
        trace.observe_media(&frame, current, at);
        trace.observe_media(&frame, c.leg, at + 10);
        assert!(trace.ended);
        assert_eq!(trace.frames, 0);
    }
}
#[test]
fn core_generated_poll_vector_and_distinct_response_limit() {
    let mut c = context();
    c.leg.call = Uuid::from_u128(1);
    c.request = Uuid::from_u128(2);
    // Exact bytes from the Core Signal::Poll encoder, including the final NUL.
    let mut bytes = vec![0xf4, 0x33, 1];
    bytes.extend(br#"{"op":"poll","key":{"call":"00000000-0000-0000-0000-000000000001","request":"00000000-0000-0000-0000-000000000002","group":424001}}"#);
    bytes.push(0);
    let mut r = Replay::new(1);
    assert!(r.arm(
        c,
        &bytes,
        &bits(setup(c, Mode::P2MpAcked)),
        &request(17, true),
        TxState::Transmitted,
        100,
        200,
        5100
    ));
    let reply = response(17, true, None);
    for issi in 10000..12048 {
        let m = Member { issi, ..member() };
        assert_eq!(r.inspect(c, c, m, m, 201, 202, &reply), Trace::IndividualResponseOnly);
    }
    let excess = member();
    assert_eq!(r.inspect(c, c, excess, excess, 201, 202, &reply), Trace::Invalid);
    assert_eq!(r.active.as_ref().unwrap().seen.len(), 2048);
}

#[test]
fn late_affiliation_needs_a_later_observed_poll_without_extending_the_deadline() {
    let c = context();
    let mut r = Replay::new(1);
    assert!(arm(&mut r, c));
    let m = member();
    let late = Member {
        issi: m.issi + 1,
        affiliated_ms: 1000,
        ..m
    };
    let answer = response(17, true, None);
    assert_eq!(r.inspect(c, c, m, m, 210, 210, &answer), Trace::IndividualResponseOnly);
    assert_eq!(r.inspect(c, c, late, late, 1010, 1010, &answer), Trace::Invalid);
    assert!(!r.repeat_observed(c, &request(18, true), TxState::Transmitted, 1050));
    assert!(!r.repeat_observed(c, &request(17, true), TxState::Pending, 1100));
    assert!(r.repeat_observed(c, &request(17, true), TxState::Transmitted, 1200));
    assert_eq!(r.inspect(c, c, late, late, 1110, 1220, &answer), Trace::Invalid);
    assert_eq!(r.inspect(c, c, late, late, 1230, 1230, &answer), Trace::IndividualResponseOnly);
    assert_eq!(r.inspect(c, c, m, m, 1240, 1240, &answer), Trace::Duplicate);
    assert!(!r.repeat_observed(c, &request(17, true), TxState::Transmitted, 5100));
    assert!(r.active.is_none());
}
