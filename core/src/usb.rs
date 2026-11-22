use alloc::vec::Vec;

pub const VENDOR: u16 = 0x0489;
pub const PRODUCT: u16 = 0xe0cd;
pub const HCI_INTERFACE: u8 = 0;
pub const VOICE_INTERFACE: u8 = 1;
pub const ISO_INTERFACE: u8 = 2;
pub const EVENTS_IN: u8 = 0x81;
pub const ACL_IN: u8 = 0x82;
pub const ACL_OUT: u8 = 0x02;
pub const EVENTS_PACKET: usize = 16;
pub const ACL_PACKET: usize = 512;

pub const CHIP_OLD: u32 = 0x8000_0008;
pub const CHIP: u32 = 0x7001_0200;
pub const ROM_VERSION: u32 = 0x8002_1004;
pub const FLAVOR: u32 = 0x7001_0020;
pub const ENDPOINT_RESET: u32 = 0x7401_1890;
pub const ENDPOINT_RESET_BOTH: u32 = 0x0001_0001;

pub const VENDOR_IN: u8 = 0xc0;
pub const CLASS_OUT: u8 = 0x20;
pub const UHW_OUT: u8 = 0x5e;
pub const UHW_IN: u8 = 0xde;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ControlIn {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ControlOut {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub data: Vec<u8>,
}

impl ControlIn {
    pub fn read_register(address: u32) -> ControlIn {
        ControlIn { request_type: VENDOR_IN, request: 0x63, value: (address >> 16) as u16, index: address as u16, length: 4 }
    }

    pub fn read_uhw(address: u32) -> ControlIn {
        ControlIn { request_type: UHW_IN, request: 0x01, value: (address >> 16) as u16, index: address as u16, length: 4 }
    }

    pub fn wmt_event() -> ControlIn {
        ControlIn { request_type: VENDOR_IN, request: 0x01, value: 0x30, index: 0, length: 64 }
    }

    pub fn recipient(&self) -> u8 {
        self.request_type & 0x1f
    }
}

impl ControlOut {
    pub fn command(packet: &[u8]) -> ControlOut {
        ControlOut { request_type: CLASS_OUT, request: 0x00, value: 0, index: 0, data: packet.to_vec() }
    }

    pub fn write_uhw(address: u32, value: u32) -> ControlOut {
        ControlOut { request_type: UHW_OUT, request: 0x02, value: (address >> 16) as u16, index: address as u16, data: value.to_le_bytes().to_vec() }
    }

    pub fn recipient(&self) -> u8 {
        self.request_type & 0x1f
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Endpoint {
    pub address: u8,
    pub kind: u8,
    pub packet: u16,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Interface {
    pub number: u8,
    pub alternate: u8,
    pub class: [u8; 3],
    pub endpoints: Vec<Endpoint>,
}

pub const BULK: u8 = 2;
pub const INTERRUPT: u8 = 3;
pub const ISOCHRONOUS: u8 = 1;

pub fn wired_as_verified(interfaces: &[Interface]) -> bool {
    let wireless = [0xe0, 0x01, 0x01];
    let find = |number: u8, alternate: u8| interfaces.iter().find(|interface| interface.number == number && interface.alternate == alternate);
    let has = |interface: &Interface, address: u8, kind: u8, packet: u16| {
        interface.endpoints.iter().any(|endpoint| endpoint.address == address && endpoint.kind == kind && endpoint.packet == packet)
    };
    let Some(hci) = find(HCI_INTERFACE, 0) else { return false };
    let Some(iso) = find(ISO_INTERFACE, 1) else { return false };
    hci.class == wireless
        && hci.endpoints.len() == 3
        && has(hci, EVENTS_IN, INTERRUPT, EVENTS_PACKET as u16)
        && has(hci, ACL_IN, BULK, ACL_PACKET as u16)
        && has(hci, ACL_OUT, BULK, ACL_PACKET as u16)
        && has(iso, 0x8a, INTERRUPT, 64)
        && has(iso, 0x0a, INTERRUPT, 64)
        && interfaces.iter().filter(|interface| interface.number == VOICE_INTERFACE).count() == 7
}
