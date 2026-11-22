use std::collections::BTreeMap;

use vinculum::acl::{Reassembled, Reassembler};
use vinculum::att::{self, Pdu, Uuid};
use vinculum::avdtp;
use vinculum::avrcp;
use vinculum::btsnoop::{Direction, Record};
use vinculum::hci::{Command, Event, Le, Opcode, op};
use vinculum::l2cap::{self, Signal, psm};
use vinculum::stream::Kind;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Line {
    Command,
    Event,
    Sent,
    Received,
    Note,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Decoded {
    pub time: u64,
    pub line: Line,
    pub what: String,
    pub hidden: bool,
}

pub fn command_name(opcode: Opcode) -> String {
    let known = match opcode {
        op::INQUIRY => "Inquiry",
        op::INQUIRY_CANCEL => "Inquiry Cancel",
        op::CREATE_CONNECTION => "Create Connection",
        op::DISCONNECT => "Disconnect",
        op::ACCEPT_CONNECTION_REQUEST => "Accept Connection Request",
        op::REJECT_CONNECTION_REQUEST => "Reject Connection Request",
        op::LINK_KEY_REQUEST_REPLY => "Link Key Request Reply",
        op::LINK_KEY_REQUEST_NEGATIVE_REPLY => "Link Key Request Negative Reply",
        op::AUTHENTICATION_REQUESTED => "Authentication Requested",
        op::SET_CONNECTION_ENCRYPTION => "Set Connection Encryption",
        op::REMOTE_NAME_REQUEST => "Remote Name Request",
        op::READ_REMOTE_FEATURES => "Read Remote Supported Features",
        op::READ_REMOTE_VERSION => "Read Remote Version Information",
        op::IO_CAPABILITY_REQUEST_REPLY => "IO Capability Request Reply",
        op::USER_CONFIRMATION_REQUEST_REPLY => "User Confirmation Request Reply",
        op::USER_CONFIRMATION_REQUEST_NEGATIVE_REPLY => "User Confirmation Request Negative Reply",
        op::IO_CAPABILITY_REQUEST_NEGATIVE_REPLY => "IO Capability Request Negative Reply",
        op::SNIFF_MODE => "Sniff Mode",
        op::EXIT_SNIFF_MODE => "Exit Sniff Mode",
        op::WRITE_LINK_POLICY => "Write Link Policy Settings",
        op::WRITE_DEFAULT_LINK_POLICY => "Write Default Link Policy Settings",
        op::SET_EVENT_MASK => "Set Event Mask",
        op::RESET => "Reset",
        op::WRITE_LOCAL_NAME => "Write Local Name",
        op::WRITE_PAGE_TIMEOUT => "Write Page Timeout",
        op::WRITE_SCAN_ENABLE => "Write Scan Enable",
        op::WRITE_CLASS_OF_DEVICE => "Write Class of Device",
        op::WRITE_AUTOMATIC_FLUSH_TIMEOUT => "Write Automatic Flush Timeout",
        op::WRITE_INQUIRY_MODE => "Write Inquiry Mode",
        op::WRITE_EXTENDED_INQUIRY_RESPONSE => "Write Extended Inquiry Response",
        op::WRITE_SIMPLE_PAIRING_MODE => "Write Simple Pairing Mode",
        op::SET_EVENT_MASK_PAGE_2 => "Set Event Mask Page 2",
        op::WRITE_LE_HOST_SUPPORT => "Write LE Host Support",
        op::WRITE_SECURE_CONNECTIONS_HOST_SUPPORT => "Write Secure Connections Host Support",
        op::READ_LOCAL_VERSION => "Read Local Version Information",
        op::READ_LOCAL_COMMANDS => "Read Local Supported Commands",
        op::READ_LOCAL_FEATURES => "Read Local Supported Features",
        op::READ_BUFFER_SIZE => "Read Buffer Size",
        op::READ_BD_ADDR => "Read BD_ADDR",
        op::LE_SET_EVENT_MASK => "LE Set Event Mask",
        op::LE_READ_BUFFER_SIZE => "LE Read Buffer Size",
        op::LE_SET_SCAN_PARAMETERS => "LE Set Scan Parameters",
        op::LE_SET_SCAN_ENABLE => "LE Set Scan Enable",
        op::LE_CREATE_CONNECTION => "LE Create Connection",
        op::LE_START_ENCRYPTION => "LE Start Encryption",
        op::LE_LONG_TERM_KEY_REPLY => "LE Long Term Key Request Reply",
        op::LE_LONG_TERM_KEY_NEGATIVE_REPLY => "LE Long Term Key Request Negative Reply",
        Opcode(0xfc6f) => "MediaTek WMT",
        Opcode(0xfc1a) => "MediaTek Set BD_ADDR",
        Opcode(0xfc7a) => "MediaTek Low Power",
        Opcode(0xfd5b) => "MediaTek Coredump",
        Opcode(0xfd98) => "MediaTek ISO Setting",
        Opcode(0xfd30) => "Microsoft Extension",
        _ => "",
    };
    if known.is_empty() { format!("OGF {:#04x} OCF {:#05x}", opcode.group(), opcode.command()) } else { known.to_string() }
}

fn uuid_text(uuid: &Uuid) -> String {
    match uuid {
        Uuid::Short(short) => format!("{short:#06x}"),
        Uuid::Long(long) => long.iter().rev().map(|byte| format!("{byte:02x}")).collect(),
    }
}

fn att_text(payload: &[u8]) -> String {
    let joined = |parts: Vec<String>| parts.join(", ");
    match att::parse(payload) {
        Some(Pdu::MtuRequest(mtu)) => format!("ATT MTU request {mtu}"),
        Some(Pdu::Mtu(mtu)) => format!("ATT MTU {mtu}"),
        Some(Pdu::ByGroup(services)) => {
            format!("ATT services: {}", joined(services.iter().map(|(start, end, uuid)| format!("{start:#06x}-{end:#06x} {}", uuid_text(uuid))).collect()))
        }
        Some(Pdu::ByType(records)) => format!("ATT by type: {}", joined(records.iter().map(|(handle, value)| format!("{handle:#06x} {value:02x?}")).collect())),
        Some(Pdu::Information(found)) => {
            format!("ATT descriptors: {}", joined(found.iter().map(|(handle, uuid)| format!("{handle:#06x} {}", uuid_text(uuid))).collect()))
        }
        Some(Pdu::Read(value) | Pdu::Blob(value)) => format!("ATT read ({} bytes)", value.len()),
        Some(Pdu::Written) => String::from("ATT written"),
        Some(Pdu::Notification { handle, value }) => format!("ATT notification {handle:#06x} ({} bytes)", value.len()),
        Some(Pdu::Indication { handle, value }) => format!("ATT indication {handle:#06x} ({} bytes)", value.len()),
        Some(Pdu::Error { request, handle, code }) => format!("ATT error {code:#04x} for {request:#04x} at {handle:#06x}"),
        _ => format!("ATT opcode {:#04x} ({} bytes)", payload.first().copied().unwrap_or(0), payload.len()),
    }
}

fn secret(opcode: Opcode) -> bool {
    matches!(opcode.0, 0x040b | 0x040d | 0x042e | 0x0c11 | 0x201a | 0x2019)
}

fn event_text(event: &Event) -> (String, bool) {
    let text = match event {
        Event::CommandComplete { opcode, ret, .. } => {
            format!("Command Complete: {} status {:#04x}", command_name(*opcode), ret.first().copied().unwrap_or(0xff))
        }
        Event::CommandStatus { opcode, status, .. } => format!("Command Status: {} status {status:#04x}", command_name(*opcode)),
        Event::ConnectionComplete { status, handle, addr, link, encrypted } => {
            format!("Connection Complete status {status:#04x} handle {handle:#05x} {addr} link {link} encrypted {encrypted}")
        }
        Event::ConnectionRequest { addr, class, link } => format!("Connection Request {addr} class {class:#08x} link {link}"),
        Event::DisconnectionComplete { status, handle, reason } => {
            format!("Disconnection Complete status {status:#04x} handle {handle:#05x} reason {reason:#04x}")
        }
        Event::AuthenticationComplete { status, handle } => format!("Authentication Complete status {status:#04x} handle {handle:#05x}"),
        Event::RemoteNameComplete { status, addr, name } => format!("Remote Name Complete status {status:#04x} {addr} \"{}\"", String::from_utf8_lossy(name)),
        Event::EncryptionChange { status, handle, mode } => format!("Encryption Change status {status:#04x} handle {handle:#05x} mode {mode}"),
        Event::CompletedPackets(done) => format!("Number Of Completed Packets {done:?}"),
        Event::LinkKeyRequest { addr } => format!("Link Key Request {addr}"),
        Event::LinkKeyNotification { addr, kind, .. } => return (format!("Link Key Notification {addr} type {kind}"), true),
        Event::IoCapabilityRequest { addr } => format!("IO Capability Request {addr}"),
        Event::IoCapabilityResponse { addr, capability, authentication, .. } => {
            format!("IO Capability Response {addr} io {capability} auth {authentication:#04x}")
        }
        Event::UserConfirmationRequest { addr, .. } => format!("User Confirmation Request {addr}"),
        Event::SimplePairingComplete { status, addr } => format!("Simple Pairing Complete status {status:#04x} {addr}"),
        Event::RoleChange { status, addr, central } => format!("Role Change status {status:#04x} {addr} central {central}"),
        Event::ModeChange { status, handle, mode, interval } => {
            format!("Mode Change status {status:#04x} handle {handle:#05x} mode {mode} interval {interval}")
        }
        Event::InquiryResult(found) => format!("Inquiry Result ({} devices)", found.len()),
        Event::InquiryComplete { status } => format!("Inquiry Complete status {status:#04x}"),
        Event::HardwareError { code } => format!("Hardware Error {code:#04x}"),
        Event::Le(Le::ConnectionComplete { status, handle, peer, .. }) => format!("LE Connection Complete status {status:#04x} handle {handle:#05x} {peer}"),
        Event::Le(Le::AdvertisingReport(reports)) => format!("LE Advertising Report ({} reports)", reports.len()),
        Event::Le(Le::LongTermKeyRequest { handle, .. }) => format!("LE Long Term Key Request handle {handle:#05x}"),
        Event::Le(Le::ConnectionUpdateComplete { handle, interval, .. }) => format!("LE Connection Update Complete handle {handle:#05x} interval {interval}"),
        Event::Le(Le::Other { sub, data }) => format!("LE Meta {sub:#04x} ({} bytes)", data.len()),
        Event::Other { code, data } => format!("Event {code:#04x} ({} bytes)", data.len()),
        other => format!("{other:?}"),
    };
    (text, false)
}

fn signal_text(signal: &Signal) -> String {
    match signal {
        Signal::ConnectionRequest { psm, source, .. } => format!("L2CAP Connection Request psm {psm:#06x} scid {source:#06x}"),
        Signal::ConnectionResponse { destination, source, result, .. } => {
            format!("L2CAP Connection Response dcid {destination:#06x} scid {source:#06x} result {result}")
        }
        Signal::ConfigureRequest { destination, settings, .. } => format!("L2CAP Configure Request dcid {destination:#06x} {settings:?}"),
        Signal::ConfigureResponse { source, result, .. } => format!("L2CAP Configure Response scid {source:#06x} result {result}"),
        Signal::DisconnectionRequest { destination, source, .. } => format!("L2CAP Disconnection Request dcid {destination:#06x} scid {source:#06x}"),
        Signal::DisconnectionResponse { destination, source, .. } => format!("L2CAP Disconnection Response dcid {destination:#06x} scid {source:#06x}"),
        Signal::InformationRequest { kind, .. } => format!("L2CAP Information Request type {kind}"),
        Signal::InformationResponse { kind, result, .. } => format!("L2CAP Information Response type {kind} result {result}"),
        other => format!("L2CAP {other:?}"),
    }
}

fn avdtp_name(signal: u8) -> &'static str {
    match signal {
        avdtp::signal::DISCOVER => "DISCOVER",
        avdtp::signal::GET_CAPABILITIES => "GET_CAPABILITIES",
        avdtp::signal::SET_CONFIGURATION => "SET_CONFIGURATION",
        avdtp::signal::GET_CONFIGURATION => "GET_CONFIGURATION",
        avdtp::signal::RECONFIGURE => "RECONFIGURE",
        avdtp::signal::OPEN => "OPEN",
        avdtp::signal::START => "START",
        avdtp::signal::CLOSE => "CLOSE",
        avdtp::signal::SUSPEND => "SUSPEND",
        avdtp::signal::ABORT => "ABORT",
        avdtp::signal::SECURITY_CONTROL => "SECURITY_CONTROL",
        avdtp::signal::GET_ALL_CAPABILITIES => "GET_ALL_CAPABILITIES",
        avdtp::signal::DELAY_REPORT => "DELAY_REPORT",
        _ => "?",
    }
}

#[derive(Default)]
pub struct Decoder {
    reassemblers: BTreeMap<bool, Reassembler>,
    channels: BTreeMap<(u16, u16), u16>,
    asked: BTreeMap<(u16, u8), u16>,
    media: BTreeMap<(u16, u16), bool>,
    avdtp_seen: BTreeMap<u16, usize>,
    assemblers: BTreeMap<(u16, u16), avdtp::Assembler>,
}

impl Decoder {
    pub fn record(&mut self, record: &Record) -> Option<Decoded> {
        match record {
            Record::Command { time, data, .. } => {
                let command = Command::decode(data)?;
                let hidden = secret(command.opcode);
                let what = if hidden { command_name(command.opcode) } else { format!("{} {:02x?}", command_name(command.opcode), command.params) };
                Some(Decoded { time: *time, line: Line::Command, what, hidden })
            }
            Record::Packet { time, kind: Kind::Event, data, .. } => {
                let (what, hidden) = match Event::decode(data) {
                    Ok(event) => event_text(&event),
                    Err(_) => (format!("Event (malformed, {} bytes)", data.len()), false),
                };
                Some(Decoded { time: *time, line: Line::Event, what, hidden })
            }
            Record::Packet { time, kind: Kind::Acl, direction, data, .. } => {
                let sent = *direction == Direction::Sent;
                let reassembler = self.reassemblers.entry(sent).or_insert_with(|| Reassembler::new(64 * 1024));
                let Ok(Reassembled::Done(handle, pdu)) = reassembler.push(data) else { return None };
                let (what, hidden) = self.l2cap(handle, &pdu);
                Some(Decoded { time: *time, line: if sent { Line::Sent } else { Line::Received }, what: format!("handle {handle:#05x} {what}"), hidden })
            }
            Record::Packet { time, kind, data, direction, .. } => Some(Decoded {
                time: *time,
                line: if *direction == Direction::Sent { Line::Sent } else { Line::Received },
                what: format!("{kind:?} ({} bytes)", data.len()),
                hidden: false,
            }),
            Record::Note { time, opcode, data, .. } => {
                let text = if *opcode == 12 || *opcode == 13 {
                    String::from_utf8_lossy(data).trim_matches(char::from(0)).trim().to_string()
                } else {
                    format!("monitor {opcode}")
                };
                Some(Decoded { time: *time, line: Line::Note, what: text, hidden: false })
            }
        }
    }

    fn l2cap(&mut self, handle: u16, pdu: &[u8]) -> (String, bool) {
        let Some((cid, payload)) = l2cap::split(pdu) else { return (format!("L2CAP (malformed, {} bytes)", pdu.len()), false) };
        match cid {
            l2cap::cid::SIGNALING => {
                let Ok(signals) = Signal::decode_all(payload) else { return (String::from("L2CAP signalling (malformed)"), false) };
                for signal in &signals {
                    self.track(handle, signal);
                }
                (signals.iter().map(signal_text).collect::<Vec<_>>().join("; "), false)
            }
            l2cap::cid::ATT => (att_text(payload), false),
            l2cap::cid::SMP => (format!("SMP code {:#04x}", payload.first().copied().unwrap_or(0)), true),
            0xfc6f | 0x05ff | 0x05fe => (format!("MediaTek diagnostics ({} bytes)", payload.len()), false),
            _ => match self.channels.get(&(handle, cid)).copied() {
                Some(psm::SDP) => (format!("SDP pdu {:#04x} ({} bytes)", payload.first().copied().unwrap_or(0), payload.len()), false),
                Some(psm::AVDTP) if self.media.get(&(handle, cid)) == Some(&true) => {
                    let sequence = payload.get(2..4).map_or(0, |bytes| u16::from_be_bytes([bytes[0], bytes[1]]));
                    let frames = payload.get(12).map_or(0, |byte| byte & 0x0f);
                    (format!("AVDTP media seq {sequence} frames {frames} ({} bytes)", payload.len()), false)
                }
                Some(psm::AVDTP) => {
                    let assembler = self.assemblers.entry((handle, cid)).or_default();
                    match assembler.push(payload) {
                        Ok(Some(message)) => {
                            (format!("AVDTP {} {:?} label {} {:02x?}", avdtp_name(message.signal), message.kind, message.label, message.payload), false)
                        }
                        Ok(None) => (String::from("AVDTP fragment"), false),
                        Err(_) => (String::from("AVDTP (malformed)"), false),
                    }
                }
                Some(psm::AVCTP) => match avrcp::Frame::decode(payload) {
                    Ok(frame) => {
                        let pdu = if frame.avc.get(2) == Some(&avrcp::opcode::VENDOR) { frame.avc.get(6).copied() } else { None };
                        (
                            format!(
                                "AVRCP label {} {} ctype {:#04x} opcode {:#04x} pdu {pdu:02x?}",
                                frame.label,
                                if frame.response { "response" } else { "command" },
                                frame.avc.first().copied().unwrap_or(0),
                                frame.avc.get(2).copied().unwrap_or(0)
                            ),
                            false,
                        )
                    }
                    Err(_) => (String::from("AVCTP (malformed)"), false),
                },
                Some(other) => (format!("psm {other:#06x} cid {cid:#06x} ({} bytes)", payload.len()), false),
                None => (format!("cid {cid:#06x} ({} bytes)", payload.len()), false),
            },
        }
    }

    fn track(&mut self, handle: u16, signal: &Signal) {
        match signal {
            Signal::ConnectionRequest { id, psm, source } => {
                self.asked.insert((handle, *id), *psm);
                self.channels.insert((handle, *source), *psm);
            }
            Signal::ConnectionResponse { id, destination, source, result: 0, .. } => {
                if let Some(psm) = self.asked.remove(&(handle, *id)) {
                    self.channels.insert((handle, *destination), psm);
                    self.channels.insert((handle, *source), psm);
                    if psm == psm::AVDTP {
                        let seen = self.avdtp_seen.entry(handle).or_insert(0);
                        *seen += 1;
                        let media = *seen > 1;
                        self.media.insert((handle, *destination), media);
                        self.media.insert((handle, *source), media);
                    }
                }
            }
            Signal::DisconnectionResponse { destination, source, .. } => {
                for cid in [destination, source] {
                    if self.channels.remove(&(handle, *cid)) == Some(psm::AVDTP) && self.media.remove(&(handle, *cid)) == Some(false) {
                        self.avdtp_seen.insert(handle, 0);
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vinculum::acl::{Boundary, fragments};
    use vinculum::hci::Command;

    fn acl(direction: Direction, cid: u16, payload: &[u8]) -> Record {
        let pdu = l2cap::frame(cid, payload);
        Record::Packet { time: 0, index: 0, kind: Kind::Acl, direction, data: fragments(0x0b, Boundary::First, &pdu, 1021).remove(0) }
    }

    #[test]
    fn keys_never_reach_the_screen() {
        let mut decoder = Decoder::default();
        let reply = Command::link_key_request_reply(vinculum::Addr([1, 2, 3, 4, 5, 6]), &[0x5a; 16]);
        let decoded = decoder.record(&Record::Command { time: 1, index: 0, data: reply.encode() }).unwrap();
        assert!(decoded.hidden && !decoded.what.contains("5a"));
        let mut notification = vec![0x18, 23, 1, 2, 3, 4, 5, 6];
        notification.extend([0x5a; 16]);
        notification.push(4);
        let decoded = decoder.record(&Record::Packet { time: 2, index: 0, kind: Kind::Event, direction: Direction::Received, data: notification }).unwrap();
        assert!(decoded.hidden && !decoded.what.contains("5a"));
        let smp = decoder.record(&acl(Direction::Received, l2cap::cid::SMP, &[0x06, 0x5a, 0x5a])).unwrap();
        assert!(smp.hidden && !smp.what.contains("5a"));
    }

    #[test]
    fn channels_are_followed_to_their_protocols() {
        let mut decoder = Decoder::default();
        let request = Signal::ConnectionRequest { id: 1, psm: psm::AVDTP, source: 0x0040 }.encode();
        let response = Signal::ConnectionResponse { id: 1, destination: 0x0041, source: 0x0040, result: 0, status: 0 }.encode();
        decoder.record(&acl(Direction::Sent, l2cap::cid::SIGNALING, &request));
        decoder.record(&acl(Direction::Received, l2cap::cid::SIGNALING, &response));
        let discover = decoder.record(&acl(Direction::Sent, 0x0041, &[0x00, 0x01])).unwrap();
        assert!(discover.what.contains("AVDTP DISCOVER Command"), "{}", discover.what);
        let request = Signal::ConnectionRequest { id: 2, psm: psm::AVDTP, source: 0x0042 }.encode();
        let response = Signal::ConnectionResponse { id: 2, destination: 0x0043, source: 0x0042, result: 0, status: 0 }.encode();
        decoder.record(&acl(Direction::Sent, l2cap::cid::SIGNALING, &request));
        decoder.record(&acl(Direction::Received, l2cap::cid::SIGNALING, &response));
        let mut packet = vec![0x80, 0x60, 0x00, 0x07, 0, 0, 0, 0, 0, 0, 0, 1, 9];
        packet.extend([0x9c; 10]);
        let media = decoder.record(&acl(Direction::Sent, 0x0043, &packet)).unwrap();
        assert!(media.what.contains("AVDTP media seq 7 frames 9"), "{}", media.what);
        let unknown = decoder.record(&acl(Direction::Received, 0x0099, &[1, 2])).unwrap();
        assert!(unknown.what.contains("cid 0x0099"));
    }

    #[test]
    fn gatt_shows_its_layout_but_never_the_reports() {
        let mut decoder = Decoder::default();
        let services = decoder.record(&acl(Direction::Received, l2cap::cid::ATT, &[0x11, 6, 1, 0, 4, 0, 0x0f, 0x18, 5, 0, 0xff, 0xff, 0x12, 0x18])).unwrap();
        assert!(services.what.contains("0x0005-0xffff 0x1812"), "{}", services.what);
        let report = decoder.record(&acl(Direction::Received, l2cap::cid::ATT, &[0x1b, 9, 0, 0x00, 0x00, 0x0b, 0x00, 0x00, 0x00, 0x00])).unwrap();
        assert!(report.what.ends_with("ATT notification 0x0009 (7 bytes)"), "{}", report.what);
    }
}
