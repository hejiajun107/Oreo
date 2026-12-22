//! External LAN fault tool, compiled only for test-support. It forwards the
//! real two-client byte stream and uses the production codecs to damage one
//! ordinary FRAMEINFO checksum after the coordinator validates both prefixes.
//! It never changes a participant, simulation state, reliability or relay auth.

use std::io;
use std::net::{SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use serde::Serialize;

use super::event_packet::{
    EVENT_PACKET_HEADER_LEN, LIVE_EVENT_PREFIX_LEN, decode_frame_info, live_command_frontier,
};
use super::lan_messages::SessionScope;
use super::reliable::{CONNECTION_HEADER_LEN, Delivery, LAN_PRODUCT_ID, sequence, udp_checksum};
use super::udp::{CHECKSUM_LEN, LAN_SCOPE_HEADER_LEN, LAN_SCOPE_MAGIC, UDP_DATAGRAM_CAPACITY};
use crate::sim::command::{COMMAND_RECORD_LEN, CommandRecord, event_body_len};
use crate::sim::command_queue::FrameInfo;

const CONNECTION_START: usize = LAN_SCOPE_HEADER_LEN + CHECKSUM_LEN;
const EVENT_START: usize = CONNECTION_START + CONNECTION_HEADER_LEN;
const HEADER_START: usize = EVENT_START + LIVE_EVENT_PREFIX_LEN;
const HEADER_ONLY_LEN: usize = HEADER_START + EVENT_PACKET_HEADER_LEN;

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    HostToGuest,
    GuestToHost,
}
impl Direction {
    fn index(self) -> usize {
        match self {
            Self::HostToGuest => 0,
            Self::GuestToHost => 1,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Corruption {
    pub direction: Direction,
    pub scope: String,
    pub house: i8,
    pub event_frame: i32,
    pub reported_frame: i32,
    pub delay: u8,
    pub command_frontier: u64,
    pub old_checksum: u32,
    pub new_checksum: u32,
    pub private_sequence: u32,
    pub datagram_bytes: usize,
}
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Notice {
    Ready {
        host_proxy: SocketAddrV4,
        guest_proxy: SocketAddrV4,
        host: SocketAddrV4,
        guest: SocketAddrV4,
    },
    Armed {
        scope: String,
        after_frame: i32,
    },
    Corrupted {
        #[serde(flatten)]
        packet: Corruption,
        source: SocketAddrV4,
        received_at: SocketAddrV4,
        forwarded_from: SocketAddrV4,
        destination: SocketAddrV4,
    },
    /// One test-only D21 wire injection sent to the guest from an admitted
    /// proxy socket (or from a fresh, unadmitted third socket for
    /// `forged_source_third_socket`). Emitted only after the send succeeded.
    Injected {
        case: String,
        target: &'static str,
        from_third_socket: bool,
        unreliable_sequence: Option<u32>,
        authentic_frame: i32,
        authentic_house: i8,
        payload_offset: usize,
        payload_bytes: usize,
        datagram_bytes: usize,
    },
    Stopped {
        corrupted_directions: usize,
        forwarded: u64,
        rejected_sources: u64,
    },
}
#[derive(Debug)]
pub enum Control {
    Arm,
    Stop,
}

struct View {
    scope: SessionScope,
    info: FrameInfo,
    frontier: u64,
}
fn inspect(packet: &[u8]) -> Option<View> {
    if packet.len() != HEADER_ONLY_LEN || !packet.starts_with(LAN_SCOPE_MAGIC) {
        return None;
    }
    let frame = &packet[CONNECTION_START..];
    if frame[..2] != LAN_PRODUCT_ID.to_le_bytes()
        || frame[2] != Delivery::Unreliable.wire_kind()
        || udp_checksum(frame)
            != u32::from_le_bytes(
                packet[LAN_SCOPE_HEADER_LEN..CONNECTION_START]
                    .try_into()
                    .ok()?,
            )
    {
        return None;
    }
    let payload = &packet[EVENT_START..];
    let info = decode_frame_info(payload)?;
    let scope = SessionScope::decode(&packet[LAN_SCOPE_MAGIC.len()..LAN_SCOPE_HEADER_LEN])?;
    if info.house_id < 0 || scope.epoch == [0; 16] || scope.revision == 0 {
        return None;
    }
    Some(View {
        scope,
        info,
        frontier: live_command_frontier(payload)?,
    })
}
fn scope_text(scope: SessionScope) -> String {
    scope
        .encode()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

pub struct PacketFault {
    after_frame: i32,
    observed: [Option<(SessionScope, i32)>; 2],
    armed_scope: Option<SessionScope>,
    corrupted: [bool; 2],
}
impl PacketFault {
    pub fn new(after_frame: i32) -> io::Result<Self> {
        if after_frame < 300 {
            return Err(invalid("fault requires a real shared 300-frame prefix"));
        }
        Ok(Self {
            after_frame,
            observed: [None, None],
            armed_scope: None,
            corrupted: [false; 2],
        })
    }
    pub fn arm(&mut self) -> io::Result<Notice> {
        if self.armed_scope.is_some() {
            return Err(invalid("fault is already armed"));
        }
        let [Some((left, left_frame)), Some((right, right_frame))] = self.observed else {
            return Err(invalid(
                "both scoped participant streams must be observed before arming",
            ));
        };
        if left != right || left_frame < self.after_frame || right_frame < self.after_frame {
            return Err(invalid("participant scope or prefix progress differs"));
        }
        self.armed_scope = Some(left);
        Ok(Notice::Armed {
            scope: scope_text(left),
            after_frame: self.after_frame,
        })
    }
    pub fn packet(&mut self, direction: Direction, packet: &mut [u8]) -> Option<Corruption> {
        let view = inspect(packet)?;
        let index = direction.index();
        let reported = view
            .info
            .event_frame
            .wrapping_sub(i32::from(view.info.delay));
        let Some(scope) = self.armed_scope else {
            self.observed[index] = Some((view.scope, reported));
            return None;
        };
        if view.scope != scope || self.corrupted[index] || reported <= self.after_frame {
            return None;
        }
        let mut raw = [0; COMMAND_RECORD_LEN];
        raw[..EVENT_PACKET_HEADER_LEN].copy_from_slice(&packet[HEADER_START..HEADER_ONLY_LEN]);
        let mut record = CommandRecord::decode_exact(&raw).ok()?;
        let mut changed = view.info;
        changed.checksum ^= 1;
        changed.write_to(&mut record);
        packet[HEADER_START..HEADER_ONLY_LEN]
            .copy_from_slice(&record.as_bytes()[..EVENT_PACKET_HEADER_LEN]);
        let checksum = udp_checksum(&packet[CONNECTION_START..]);
        packet[LAN_SCOPE_HEADER_LEN..CONNECTION_START].copy_from_slice(&checksum.to_le_bytes());
        self.corrupted[index] = true;
        Some(Corruption {
            direction,
            scope: scope_text(scope),
            house: changed.house_id,
            event_frame: changed.event_frame,
            reported_frame: reported,
            delay: changed.delay,
            command_frontier: view.frontier,
            old_checksum: view.info.checksum,
            new_checksum: changed.checksum,
            private_sequence: sequence(&packet[CONNECTION_START..]),
            datagram_bytes: packet.len(),
        })
    }
}

/// D21 wire-fault cases. Every case is triggered once, immediately after the
/// proxy has forwarded the first authentic reliable host-to-guest event packet
/// that carries a `0x37` record. The authentic packet itself is never changed
/// in this mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireInjection {
    /// Re-send the authentic 0x37 record (same header, frame, source, sequence)
    /// to the guest in one standalone unreliable private frame.
    Duplicate,
    /// Send seven standalone unreliable frames whose 0x37 record has one
    /// non-canonical body: wrong namespace/schema/action/amount=0/amount=501/
    /// flags=1, and a 23-byte truncated body.
    Invalid,
    /// Send one standalone unreliable frame whose FRAMEINFO header claims the
    /// other registered House (0 when the authentic source is not 0, else 1).
    ForgedHouse,
    /// Send the authentic reliable datagram from a fresh unadmitted loopback
    /// UDP socket, so endpoint authentication must reject it as UnknownPeer.
    ForgedSource,
}

/// Parse the `--inject` list (`dup`, `invalid`, `house`, `junk`; comma
/// separated). Unknown or empty lists are refused.
pub fn parse_injections(spec: &str) -> io::Result<Vec<WireInjection>> {
    let mut injections = Vec::new();
    for raw in spec.split(',') {
        let token = raw.trim().to_ascii_lowercase();
        if token.is_empty() {
            continue;
        }
        let injection = match token.as_str() {
            "dup" | "duplicate" => WireInjection::Duplicate,
            "invalid" | "malformed" => WireInjection::Invalid,
            "house" | "forged-house" => WireInjection::ForgedHouse,
            "junk" | "forged-source" => WireInjection::ForgedSource,
            _ => return Err(invalid("unknown wire injection")),
        };
        if !injections.contains(&injection) {
            injections.push(injection);
        }
    }
    if injections.is_empty() {
        return Err(invalid("wire injection list is empty"));
    }
    Ok(injections)
}

const VERA_UI_COMMAND_OPCODE: u8 = 0x37;
const VERA_UI_COMMAND_WIRE_LEN: usize = 1 + 24;
const D21_FIRST_RECORD: usize = LIVE_EVENT_PREFIX_LEN + EVENT_PACKET_HEADER_LEN;
const D21_HOUSE_OFFSET: usize = LIVE_EVENT_PREFIX_LEN + 2;
const D21_NEXT_UNRELIABLE: u32 = 0x4000_0000;

/// Offset of the first complete 0x37 record inside a VERA event payload, or
/// None for anything that is not a simple live VERA packet. Variable-length
/// MEGAMISSION runs and nested headers are deliberately not walked.
fn d21_ui_record(payload: &[u8]) -> Option<usize> {
    live_command_frontier(payload)?;
    let mut at = D21_FIRST_RECORD;
    while at < payload.len() {
        let opcode = payload[at];
        if opcode == VERA_UI_COMMAND_OPCODE {
            return (payload.len() - at >= VERA_UI_COMMAND_WIRE_LEN).then_some(at);
        }
        if matches!(opcode, 0x04 | 0x19 | 0x1c) {
            return None;
        }
        at = at.checked_add(1 + usize::from(event_body_len(opcode)?))?;
    }
    None
}

/// One standalone unreliable private frame inside a LAN-scoped UDP datagram.
/// The 14-byte connection header is `[product u16 LE][kind=1][0][seq u32 LE]
/// [0;6]`; the scope bytes and event payload are ordinary production bytes.
fn d21_unreliable_datagram(scope: &[u8], payload: &[u8], sequence: u32) -> Vec<u8> {
    let mut frame = vec![0u8; CONNECTION_HEADER_LEN + payload.len()];
    frame[..2].copy_from_slice(&LAN_PRODUCT_ID.to_le_bytes());
    frame[2] = 1;
    frame[4..8].copy_from_slice(&sequence.to_le_bytes());
    frame[CONNECTION_HEADER_LEN..].copy_from_slice(payload);
    let checksum = udp_checksum(&frame);
    let mut datagram = Vec::with_capacity(scope.len() + CHECKSUM_LEN + frame.len());
    datagram.extend_from_slice(scope);
    datagram.extend_from_slice(&checksum.to_le_bytes());
    datagram.extend_from_slice(&frame);
    datagram
}

struct WireInjector {
    remaining: Vec<WireInjection>,
    next_unreliable: u32,
    third: Option<UdpSocket>,
}

impl WireInjector {
    fn new(injections: &[WireInjection]) -> Self {
        Self {
            remaining: injections.to_vec(),
            next_unreliable: D21_NEXT_UNRELIABLE,
            third: None,
        }
    }

    fn active(&self) -> bool {
        !self.remaining.is_empty()
    }

    /// Called after the authentic host-to-guest datagram was forwarded
    /// unchanged. Builds the configured cases from that authentic packet and
    /// sends each from `guest_side` (the socket the guest already admits as its
    /// host peer), or from a fresh unadmitted socket for ForgedSource.
    fn after_forward(
        &mut self,
        guest_side: &UdpSocket,
        guest: SocketAddrV4,
        packet: &[u8],
        notify: &mut impl FnMut(Notice) -> io::Result<()>,
    ) -> io::Result<()> {
        if self.remaining.is_empty()
            || packet.len() <= EVENT_START
            || !packet.starts_with(LAN_SCOPE_MAGIC)
            || packet[EVENT_START..].len() < LIVE_EVENT_PREFIX_LEN + EVENT_PACKET_HEADER_LEN
        {
            return Ok(());
        }
        let payload = &packet[EVENT_START..];
        let Some(record_start) = d21_ui_record(payload) else {
            return Ok(());
        };
        let Some(info) = decode_frame_info(payload) else {
            return Ok(());
        };
        let authentic_frame = info.event_frame;
        let authentic_house = info.house_id;
        let scope = &packet[..LAN_SCOPE_HEADER_LEN];
        // The authentic prefix (VCM marker/frontier + FRAMEINFO header) and
        // the one complete 0x37 wire record: opcode + 24-byte body.
        let base = &payload[..record_start + VERA_UI_COMMAND_WIRE_LEN];
        let body = record_start + 1;
        let mut pending: Vec<(String, Vec<u8>, bool)> = Vec::new();
        for injection in std::mem::take(&mut self.remaining) {
            match injection {
                WireInjection::Duplicate => {
                    pending.push(("duplicate_authentic_0x37".to_owned(), base.to_vec(), false));
                }
                WireInjection::Invalid => {
                    // Wrong namespace: flip the low bit of the authentic id.
                    let mut forged = base.to_vec();
                    forged[body + 16] ^= 1;
                    pending.push(("forged_namespace".to_owned(), forged, false));
                    // Wrong schema version (u16 LE at body+0).
                    let mut forged = base.to_vec();
                    forged[body..body + 2].copy_from_slice(&2u16.to_le_bytes());
                    pending.push(("forged_schema_2".to_owned(), forged, false));
                    // Wrong action id (u16 LE at body+2).
                    let mut forged = base.to_vec();
                    forged[body + 2..body + 4].copy_from_slice(&2u16.to_le_bytes());
                    pending.push(("forged_action_2".to_owned(), forged, false));
                    // Amount zero (u16 LE at body+4).
                    let mut forged = base.to_vec();
                    forged[body + 4..body + 6].copy_from_slice(&0u16.to_le_bytes());
                    pending.push(("forged_amount_0".to_owned(), forged, false));
                    // Amount above the 500 maximum.
                    let mut forged = base.to_vec();
                    forged[body + 4..body + 6].copy_from_slice(&501u16.to_le_bytes());
                    pending.push(("forged_amount_501".to_owned(), forged, false));
                    // Nonzero flags (u16 LE at body+6).
                    let mut forged = base.to_vec();
                    forged[body + 6..body + 8].copy_from_slice(&1u16.to_le_bytes());
                    pending.push(("forged_flags_1".to_owned(), forged, false));
                    // 0x37 plus only 23 of its 24 body bytes: the codec must
                    // admit only the leading header and stop at the short tail.
                    let mut forged = base.to_vec();
                    forged.truncate(body + 23);
                    pending.push(("truncated_body_23".to_owned(), forged, false));
                }
                WireInjection::ForgedHouse => {
                    let mut forged = base.to_vec();
                    forged[D21_HOUSE_OFFSET] = if authentic_house == 0 { 1 } else { 0 };
                    pending.push(("forged_house_header".to_owned(), forged, false));
                }
                WireInjection::ForgedSource => {
                    pending.push(("forged_source_third_socket".to_owned(), packet.to_vec(), true));
                }
            }
        }
        for (case, bytes, third_party) in pending {
            let (datagram, sequence) = if third_party {
                (bytes, None)
            } else {
                let sequence = self.next_unreliable;
                self.next_unreliable = self.next_unreliable.wrapping_add(1);
                (
                    d21_unreliable_datagram(scope, &bytes, sequence),
                    Some(sequence),
                )
            };
            let sent = if third_party {
                if self.third.is_none() {
                    self.third =
                        Some(UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, 0))?);
                }
                self.third
                    .as_ref()
                    .expect("third socket was bound")
                    .send_to(&datagram, guest)?
            } else {
                guest_side.send_to(&datagram, guest)?
            };
            if sent != datagram.len() {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "injected datagram was truncated",
                ));
            }
            notify(Notice::Injected {
                case,
                target: "guest",
                from_third_socket: third_party,
                unreliable_sequence: sequence,
                authentic_frame,
                authentic_house,
                payload_offset: record_start,
                payload_bytes: datagram.len() - LAN_SCOPE_HEADER_LEN - CHECKSUM_LEN - CONNECTION_HEADER_LEN,
                datagram_bytes: datagram.len(),
            })?;
        }
        Ok(())
    }
}

/// Two distinct admitted peer identities. Guest sends to HostP1, host sends
/// to GuestP2. Forwarding must leave the opposite socket so snapshot/ACK source
/// checks see the same distinct identities throughout setup and gameplay.
pub struct Config {
    pub host_proxy: SocketAddrV4,
    pub guest_proxy: SocketAddrV4,
    pub host: SocketAddrV4,
    pub guest: SocketAddrV4,
    pub timeout: Duration,
}
impl Config {
    fn validate(&self) -> io::Result<()> {
        let endpoints = [self.host_proxy, self.guest_proxy, self.host, self.guest];
        for (index, endpoint) in endpoints.iter().enumerate() {
            if endpoint.port() == 0
                || endpoint.ip().is_unspecified()
                || endpoint.ip().is_multicast()
                || endpoint.ip().is_broadcast()
                || endpoints[..index].contains(endpoint)
            {
                return Err(invalid(
                    "proxy needs four distinct explicit unicast endpoints",
                ));
            }
        }
        if self.timeout.is_zero() || self.timeout > Duration::from_secs(3600) {
            return Err(invalid("proxy lifetime is invalid"));
        }
        Ok(())
    }
}

pub fn run(
    config: Config,
    controls: Receiver<Control>,
    notify: impl FnMut(Notice) -> io::Result<()>,
) -> io::Result<()> {
    run_with_injections(config, controls, &[], notify)
}

/// Same proxy and checksum-corruption path as [`run`], plus optional one-shot
/// D21 wire injections triggered by the first authentic host-to-guest 0x37.
pub fn run_with_injections(
    config: Config,
    controls: Receiver<Control>,
    injections: &[WireInjection],
    notify: impl FnMut(Notice) -> io::Result<()>,
) -> io::Result<()> {
    config.validate()?;
    let sockets = [
        UdpSocket::bind(config.host_proxy)?,
        UdpSocket::bind(config.guest_proxy)?,
    ];
    run_loop(config, sockets, controls, injections, notify)
}

fn run_sockets(
    config: Config,
    sockets: [UdpSocket; 2],
    controls: Receiver<Control>,
    notify: impl FnMut(Notice) -> io::Result<()>,
) -> io::Result<()> {
    run_loop(config, sockets, controls, &[], notify)
}

fn run_loop(
    config: Config,
    sockets: [UdpSocket; 2],
    controls: Receiver<Control>,
    injections: &[WireInjection],
    mut notify: impl FnMut(Notice) -> io::Result<()>,
) -> io::Result<()> {
    for socket in &sockets {
        socket.set_nonblocking(true)?;
    }
    let deadline = Instant::now() + config.timeout;
    let mut fault = PacketFault::new(300)?;
    let mut injector = WireInjector::new(injections);
    let mut buffer = [0; UDP_DATAGRAM_CAPACITY + 1];
    let (mut forwarded, mut rejected_sources) = (0, 0);
    notify(Notice::Ready {
        host_proxy: config.host_proxy,
        guest_proxy: config.guest_proxy,
        host: config.host,
        guest: config.guest,
    })?;
    loop {
        match controls.try_recv() {
            Ok(Control::Arm) => notify(fault.arm()?)?,
            Ok(Control::Stop) | Err(TryRecvError::Disconnected) => break,
            Err(TryRecvError::Empty) => {}
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "owned fault proxy expired",
            ));
        }
        let mut received_any = false;
        for incoming in 0..2 {
            let (expected, target, outgoing, direction, received_at, forwarded_from) =
                if incoming == 0 {
                    (
                        config.guest,
                        config.host,
                        1,
                        Direction::GuestToHost,
                        config.host_proxy,
                        config.guest_proxy,
                    )
                } else {
                    (
                        config.host,
                        config.guest,
                        0,
                        Direction::HostToGuest,
                        config.guest_proxy,
                        config.host_proxy,
                    )
                };
            // Bounded draining keeps controls/deadlines and the opposite
            // direction live without throttling map windows behind an idle peer.
            for _ in 0..64 {
                let (length, source) = match sockets[incoming].recv_from(&mut buffer) {
                    Ok(value) => value,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    // Windows reports ICMP port-unreachable from an earlier send to a
                    // peer that had not bound yet as WSAECONNRESET on a later UDP recv.
                    // Startup packets can race the two clients; drop that datagram and
                    // keep forwarding instead of failing the whole proxy.
                    Err(error) if error.kind() == io::ErrorKind::ConnectionReset => break,
                    Err(error) => return Err(error),
                };
                received_any = true;
                if source != SocketAddr::V4(expected) {
                    rejected_sources += 1;
                    continue;
                }
                if length > UDP_DATAGRAM_CAPACITY {
                    continue;
                }
                let witness = fault.packet(direction, &mut buffer[..length]);
                if sockets[outgoing].send_to(&buffer[..length], target)? != length {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "proxy datagram was truncated",
                    ));
                }
                forwarded += 1;
                if let Some(packet) = witness {
                    // Emit the public route witness only after actual send.
                    notify(Notice::Corrupted {
                        packet,
                        source: expected,
                        received_at,
                        forwarded_from,
                        destination: target,
                    })?;
                }
                // D21 injection observes the authentic host-to-guest packet
                // only after that packet was forwarded unchanged.
                if incoming == 1 && injector.active() {
                    injector.after_forward(&sockets[outgoing], target, &buffer[..length], &mut notify)?;
                }
            }
        }
        if !received_any {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    notify(Notice::Stopped {
        corrupted_directions: fault.corrupted.iter().filter(|done| **done).count(),
        forwarded,
        rejected_sources,
    })
}

#[cfg(all(test, tests_net))]
mod tests {
    use super::*;
    use crate::net::event_packet::{EventPacketCodec, EventPacketHeader};
    use crate::net::reliable::{LanConnectionConfig, LanConnections, RetryTiming};
    use crate::net::udp::{LanUdpTransport, UdpBindConfig};
    use crate::sim::command_queue::MultiplayerChecksumHistory;
    use std::net::Ipv4Addr;

    fn transport(peer: SocketAddrV4, scope: SessionScope) -> LanUdpTransport {
        let mut connections = LanConnections::new(
            LanConnectionConfig::default(),
            RetryTiming {
                retry_delta: 0,
                max_retries: 10,
                timeout: 100,
            },
        );
        connections.add_peer(2, peer).unwrap();
        let endpoint = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0);
        let mut transport = LanUdpTransport::bind(
            UdpBindConfig {
                primary: endpoint,
                alternate: endpoint,
            },
            connections,
        )
        .unwrap();
        transport.set_lan_scope(scope).unwrap();
        transport
    }
    fn real_packet(proxy: &UdpSocket, scope: SessionScope) -> (LanUdpTransport, Vec<u8>) {
        let proxy_address = match proxy.local_addr().unwrap() {
            SocketAddr::V4(value) => value,
            _ => unreachable!(),
        };
        let mut sender = transport(proxy_address, scope);
        let header = FrameInfo {
            house_id: 2,
            event_frame: 345,
            checksum: 0x1357_2468,
            timing_word: 0,
            delay: 15,
        };
        let packet = EventPacketCodec::default()
            .encode_packet(
                &[],
                EventPacketHeader::Vera {
                    frame_info: header,
                    command_frontier: 0,
                },
                330,
                558,
            )
            .unwrap()
            .bytes;
        assert!(
            sender
                .connections_mut()
                .send_to(2, &packet, Delivery::Unreliable)
        );
        sender.service(1);
        let mut raw = [0; UDP_DATAGRAM_CAPACITY + 1];
        let (length, _) = proxy.recv_from(&mut raw).unwrap();
        (sender, raw[..length].to_vec())
    }
    #[test]
    fn external_checksum_fault_passes_real_udp_ingress_then_fails_the_shared_comparator() {
        let proxy = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        proxy
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let scope = SessionScope {
            epoch: [7; 16],
            revision: 9,
        };
        let (_sender, mut packet) = real_packet(&proxy, scope);
        let original = packet.clone();
        let mut fault = PacketFault::new(300).unwrap();
        assert!(fault.packet(Direction::HostToGuest, &mut packet).is_none());
        assert!(fault.packet(Direction::GuestToHost, &mut packet).is_none());
        fault.arm().unwrap();
        let witness = fault.packet(Direction::HostToGuest, &mut packet).unwrap();
        assert_eq!(witness.new_checksum, witness.old_checksum ^ 1);
        assert_eq!(
            &packet[..LAN_SCOPE_HEADER_LEN],
            &original[..LAN_SCOPE_HEADER_LEN]
        );
        assert_eq!(
            &packet[CONNECTION_START..HEADER_START],
            &original[CONNECTION_START..HEADER_START]
        );
        // Native Event payload starts at7; the CRC's four bytes are the only
        // changed Event bytes, including flags and every other FRAMEINFO field.
        assert_eq!(
            &packet[HEADER_START..HEADER_START + 7],
            &original[HEADER_START..HEADER_START + 7]
        );
        assert_eq!(&packet[HEADER_START + 11..], &original[HEADER_START + 11..]);
        let proxy_address = match proxy.local_addr().unwrap() {
            SocketAddr::V4(value) => value,
            _ => unreachable!(),
        };
        let mut receiver = transport(proxy_address, scope);
        proxy
            .send_to(&packet, receiver.primary_addr().unwrap())
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let received = loop {
            let report = receiver.service(2);
            assert_eq!(report.malformed_datagrams, 0);
            if let Some(packet) = receiver.pop_received() {
                break packet;
            }
            assert!(Instant::now() < deadline);
        };
        let info = decode_frame_info(&received.payload).unwrap();
        let mut history = MultiplayerChecksumHistory::new();
        history.record(witness.reported_frame as u32, witness.old_checksum);
        let mismatch = history.compare(info).unwrap_err();
        assert_eq!(mismatch.remote_checksum, witness.new_checksum);
        assert_eq!(mismatch.local_checksum, witness.old_checksum);
        assert!(fault.packet(Direction::HostToGuest, &mut packet).is_none());
    }
    #[test]
    fn fault_requires_both_scopes_and_ignores_probe_or_changed_scope_bytes() {
        let proxy = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        proxy
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let (_sender, mut packet) = real_packet(
            &proxy,
            SessionScope {
                epoch: [3; 16],
                revision: 2,
            },
        );
        let mut fault = PacketFault::new(300).unwrap();
        fault.packet(Direction::HostToGuest, &mut packet);
        assert!(fault.arm().is_err());
        fault.packet(Direction::GuestToHost, &mut packet);
        fault.arm().unwrap();
        let mut wrong = packet.clone();
        wrong[LAN_SCOPE_MAGIC.len()] ^= 1;
        assert!(fault.packet(Direction::HostToGuest, &mut wrong).is_none());
        let mut probe = packet.clone();
        probe[HEADER_START] = 0x19;
        let checksum = udp_checksum(&probe[CONNECTION_START..]);
        probe[LAN_SCOPE_HEADER_LEN..CONNECTION_START].copy_from_slice(&checksum.to_le_bytes());
        assert!(fault.packet(Direction::HostToGuest, &mut probe).is_none());
        assert!(fault.packet(Direction::HostToGuest, &mut packet).is_some());
    }
    #[test]
    fn external_router_uses_opposite_identity_sockets_and_rejects_the_wrong_tuple() {
        use std::sync::mpsc;
        let bind = || {
            let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            socket
        };
        let address = |socket: &UdpSocket| match socket.local_addr().unwrap() {
            SocketAddr::V4(value) => value,
            _ => unreachable!(),
        };
        let host = bind();
        let guest = bind();
        let host_identity = bind();
        let guest_identity = bind();
        let host_proxy = address(&host_identity);
        let guest_proxy = address(&guest_identity);
        let config = Config {
            host_proxy,
            guest_proxy,
            host: address(&host),
            guest: address(&guest),
            timeout: Duration::from_secs(5),
        };
        config.validate().unwrap();
        let (send, controls) = mpsc::sync_channel(2);
        let (notices, receive) = mpsc::channel();
        let process = std::thread::spawn(move || {
            run_sockets(
                config,
                [host_identity, guest_identity],
                controls,
                |notice| notices.send(notice).map_err(io::Error::other),
            )
        });
        assert!(
            matches!(receive.recv_timeout(Duration::from_secs(2)).unwrap(), Notice::Ready { host_proxy: p1, guest_proxy: p2, .. } if p1 == host_proxy && p2 == guest_proxy)
        );
        let mut bytes = [0; 64];
        host.send_to(b"global setup", guest_proxy).unwrap();
        let (length, source) = guest.recv_from(&mut bytes).unwrap();
        assert_eq!(
            (&bytes[..length], source),
            (b"global setup".as_slice(), SocketAddr::V4(host_proxy))
        );
        guest.send_to(b"loading/private ACK", host_proxy).unwrap();
        let (length, source) = host.recv_from(&mut bytes).unwrap();
        assert_eq!(
            (&bytes[..length], source),
            (
                b"loading/private ACK".as_slice(),
                SocketAddr::V4(guest_proxy)
            )
        );
        // Each admitted actual tuple is still invalid on the other identity.
        host.send_to(b"wrong host tuple", host_proxy).unwrap();
        guest.send_to(b"guest barrier", host_proxy).unwrap();
        let (length, source) = host.recv_from(&mut bytes).unwrap();
        assert_eq!(
            (&bytes[..length], source),
            (b"guest barrier".as_slice(), SocketAddr::V4(guest_proxy))
        );
        guest.send_to(b"wrong guest tuple", guest_proxy).unwrap();
        host.send_to(b"host barrier", guest_proxy).unwrap();
        let (length, source) = guest.recv_from(&mut bytes).unwrap();
        assert_eq!(
            (&bytes[..length], source),
            (b"host barrier".as_slice(), SocketAddr::V4(host_proxy))
        );
        send.send(Control::Stop).unwrap();
        process.join().unwrap().unwrap();
        assert!(matches!(
            receive.recv_timeout(Duration::from_secs(2)).unwrap(),
            Notice::Stopped {
                forwarded: 4,
                rejected_sources: 2,
                corrupted_directions: 0
            }
        ));
    }
}
