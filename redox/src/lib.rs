use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::time::Duration;

use drv_i18n::Fail;
use mtkbt_core::setup::{Device, Sent};
use mtkbt_core::usb::{self, ControlIn, ControlOut, Endpoint, Interface};
use vinculum::addr::{Addr, Peer};
use vinculum::hogp::Cache;
use vinculum::smp::Bond;
use vinculum::stream::{Kind, Splitter};
use xhcid_interface::{
    ConfigureEndpointsReq, DevDesc, DeviceReqData, PortId, PortReqRecipient, PortReqTy, PortTransferStatusKind, XhciClientHandle, XhciClientHandleError,
    XhciEndpHandle,
};

pub type BoxError = Box<dyn std::error::Error>;

pub const LOCALES: [(&str, &str); 2] = [("ru", include_str!("../../locales/ru.ftl")), ("en", include_str!("../../locales/en.ftl"))];
pub const SCHEME: &str = "bluetooth";
pub const FIRMWARE: &str = "/usr/lib/firmware";
pub const KEYS: &str = "/etc/mtkbt/keys";
pub const BONDS: &str = "/etc/mtkbt/le";
pub const RANDOM: &str = "/scheme/rand";

pub fn catalog() -> drv_i18n::Catalog {
    drv_i18n::Catalog::new(&LOCALES)
}

#[derive(Debug)]
pub enum UsbError {
    Client(XhciClientHandleError),
    Unsupported(u8),
}

impl std::fmt::Display for UsbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UsbError::Client(e) => write!(f, "{e}"),
            UsbError::Unsupported(kind) => write!(f, "request type {kind:#04x}"),
        }
    }
}

fn kind_of(request_type: u8) -> Option<(PortReqTy, PortReqRecipient)> {
    let kind = match request_type >> 5 & 3 {
        0 => PortReqTy::Standard,
        1 => PortReqTy::Class,
        2 => PortReqTy::Vendor,
        _ => return None,
    };
    let recipient = match request_type & 0x1f {
        0 => PortReqRecipient::Device,
        1 => PortReqRecipient::Interface,
        2 => PortReqRecipient::Endpoint,
        3 => PortReqRecipient::Other,
        31 => PortReqRecipient::VendorSpecific,
        _ => return None,
    };
    Some((kind, recipient))
}

pub struct Control {
    handle: XhciClientHandle,
}

impl Control {
    pub fn command(&mut self, packet: &[u8]) -> Result<(), UsbError> {
        self.control_out(ControlOut::command(packet)).map(|_| ())
    }
}

impl Device for Control {
    type Error = UsbError;

    fn control_in(&mut self, request: ControlIn) -> Result<Vec<u8>, UsbError> {
        let (kind, recipient) = kind_of(request.request_type).ok_or(UsbError::Unsupported(request.request_type))?;
        let mut buffer = vec![0u8; usize::from(request.length)];
        self.handle.device_request(kind, recipient, request.request, request.value, request.index, DeviceReqData::In(&mut buffer)).map_err(UsbError::Client)?;
        Ok(buffer)
    }

    fn control_out(&mut self, request: ControlOut) -> Result<Sent, UsbError> {
        let Some((kind, recipient)) = kind_of(request.request_type) else { return Ok(Sent::Unsupported) };
        let data = if request.data.is_empty() { DeviceReqData::NoData } else { DeviceReqData::Out(&request.data) };
        self.handle.device_request(kind, recipient, request.request, request.value, request.index, data).map_err(UsbError::Client)?;
        Ok(Sent::Done)
    }

    fn wait(&mut self, micros: u32) {
        std::thread::sleep(Duration::from_micros(u64::from(micros)));
    }
}

pub struct Pipes {
    pub control: Control,
    pub events: XhciEndpHandle,
    pub acl_in: XhciEndpHandle,
    pub acl_out: XhciEndpHandle,
}

fn interfaces(device: &DevDesc) -> Vec<Interface> {
    device
        .config_descs
        .first()
        .map(|configuration| {
            configuration
                .interface_descs
                .iter()
                .map(|interface| Interface {
                    number: interface.number,
                    alternate: interface.alternate_setting,
                    class: [interface.class, interface.sub_class, interface.protocol],
                    endpoints: interface
                        .endpoints
                        .iter()
                        .map(|endpoint| Endpoint { address: endpoint.address, kind: endpoint.attributes & 3, packet: endpoint.max_packet_size & 0x7ff })
                        .collect(),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn usb_fail(step: &'static str) -> impl Fn(XhciClientHandleError) -> Fail {
    move |e| Fail::new("redox-usb-failed").arg("step", step).arg("detail", e)
}

pub fn attach(controller: &str, port: PortId) -> Result<Pipes, BoxError> {
    let open = || XhciClientHandle::new(controller.to_string(), port).map_err(usb_fail("open"));
    let handle = open()?;
    let device = handle.get_standard_descs().map_err(usb_fail("descriptors"))?;
    if (device.vendor, device.product) != (usb::VENDOR, usb::PRODUCT) {
        return Err(Fail::new("redox-not-ours").arg("vendor", format!("{:04x}", device.vendor)).arg("product", format!("{:04x}", device.product)).into());
    }
    let layout = interfaces(&device);
    if !usb::wired_as_verified(&layout) {
        return Err(Fail::new("redox-layout-unverified").into());
    }
    let configuration = device.config_descs.first().map(|configuration| configuration.configuration_value).unwrap_or(1);
    handle
        .configure_endpoints(&ConfigureEndpointsReq {
            config_desc: configuration,
            interface_desc: Some(usb::HCI_INTERFACE),
            alternate_setting: Some(0),
            hub_ports: None,
        })
        .map_err(usb_fail("configure"))?;
    let hci = layout
        .iter()
        .find(|interface| interface.number == usb::HCI_INTERFACE && interface.alternate == 0)
        .ok_or_else(|| Fail::new("redox-layout-unverified"))?;
    let number = |address: u8| -> Result<u8, BoxError> {
        let position = hci.endpoints.iter().position(|endpoint| endpoint.address == address).ok_or_else(|| Fail::new("redox-layout-unverified"))?;
        Ok(u8::try_from(position + 1)?)
    };
    let events = handle.open_endpoint(number(usb::EVENTS_IN)?).map_err(usb_fail("events"))?;
    let acl_in = handle.open_endpoint(number(usb::ACL_IN)?).map_err(usb_fail("acl-in"))?;
    let acl_out = handle.open_endpoint(number(usb::ACL_OUT)?).map_err(usb_fail("acl-out"))?;
    Ok(Pipes { control: Control { handle }, events, acl_in, acl_out })
}

pub enum Arrived {
    Event(Vec<u8>),
    Acl(Vec<u8>),
    Gone(String),
}

pub fn read_forever(mut endpoint: XhciEndpHandle, kind: Kind, chunk: usize, sender: Sender<Arrived>, mut wake: std::io::PipeWriter) {
    let mut splitter = Splitter::new(kind);
    let mut buffer = vec![0u8; chunk];
    loop {
        let got = match endpoint.transfer_read(&mut buffer) {
            Ok(status) if matches!(status.kind, PortTransferStatusKind::Success | PortTransferStatusKind::ShortPacket) => {
                (status.bytes_transferred as usize).min(buffer.len())
            }
            Ok(status) => {
                let _ = sender.send(Arrived::Gone(format!("{:?}", status.kind)));
                let _ = wake.write_all(&[1]);
                return;
            }
            Err(e) => {
                let _ = sender.send(Arrived::Gone(e.to_string()));
                let _ = wake.write_all(&[1]);
                return;
            }
        };
        let mut delivered = false;
        for packet in splitter.push(&buffer[..got]) {
            let arrived = if kind == Kind::Event { Arrived::Event(packet) } else { Arrived::Acl(packet) };
            if sender.send(arrived).is_err() {
                return;
            }
            delivered = true;
        }
        if delivered && wake.write_all(&[1]).is_err() {
            return;
        }
    }
}

pub fn send_acl(endpoint: &mut XhciEndpHandle, packet: &[u8]) -> Result<(), BoxError> {
    let status = endpoint.transfer_write(packet).map_err(usb_fail("acl-write"))?;
    if !matches!(status.kind, PortTransferStatusKind::Success | PortTransferStatusKind::ShortPacket) {
        return Err(Fail::new("redox-usb-failed").arg("step", "acl-write").arg("detail", format!("{:?}", status.kind)).into());
    }
    Ok(())
}

pub fn load_firmware(root: &Path, name: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    std::fs::File::open(root.join(name)).ok()?.take(16 * 1024 * 1024).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

pub struct Keys {
    path: PathBuf,
    known: BTreeMap<Addr, [u8; 16]>,
}

fn hex_key(text: &str) -> Option<[u8; 16]> {
    let mut key = [0u8; 16];
    if text.len() != 32 {
        return None;
    }
    for (at, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(2 * at..2 * at + 2)?, 16).ok()?;
    }
    Some(key)
}

impl Keys {
    pub fn load(path: &Path) -> Keys {
        let mut known = BTreeMap::new();
        let mut text = String::new();
        if let Ok(file) = std::fs::File::open(path) {
            let _ = file.take(64 * 1024).read_to_string(&mut text);
        }
        for line in text.lines() {
            let mut words = line.split_whitespace();
            if let (Some(Ok(addr)), Some(Some(key))) = (words.next().map(str::parse::<Addr>), words.next().map(hex_key)) {
                known.insert(addr, key);
            }
        }
        Keys { path: path.to_path_buf(), known }
    }

    pub fn known(&self) -> impl Iterator<Item = (&Addr, &[u8; 16])> {
        self.known.iter()
    }

    pub fn put(&mut self, addr: Addr, key: [u8; 16]) -> std::io::Result<()> {
        self.known.insert(addr, key);
        self.save()
    }

    pub fn remove(&mut self, addr: Addr) -> std::io::Result<()> {
        self.known.remove(&addr);
        self.save()
    }

    fn save(&self) -> std::io::Result<()> {
        write_private(&self.path, self.known.iter().map(|(addr, key)| format!("{addr} {}", hex(key))))
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len()).step_by(2).map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok()).collect()
}

fn write_private(path: &Path, lines: impl Iterator<Item = String>) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let fresh = path.with_extension("new");
    let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&fresh)?;
    for line in lines {
        writeln!(file, "{line}")?;
    }
    file.sync_all()?;
    std::fs::rename(fresh, path)
}

pub struct Bonds {
    path: PathBuf,
    known: BTreeMap<Peer, (Bond, Option<Cache>)>,
}

impl Bonds {
    pub fn load(path: &Path) -> Bonds {
        let mut known = BTreeMap::new();
        let mut text = String::new();
        if let Ok(file) = std::fs::File::open(path) {
            let _ = file.take(256 * 1024).read_to_string(&mut text);
        }
        for line in text.lines() {
            let mut words = line.split_whitespace();
            let Some(bond) = words.next().and_then(unhex).and_then(|bytes| Bond::decode(&bytes)) else { continue };
            let cache = words.next().and_then(unhex).and_then(|bytes| Cache::decode(&bytes));
            known.insert(bond.identity, (bond, cache));
        }
        Bonds { path: path.to_path_buf(), known }
    }

    pub fn known(&self) -> impl Iterator<Item = &(Bond, Option<Cache>)> {
        self.known.values()
    }

    pub fn put(&mut self, bond: Bond) -> std::io::Result<()> {
        let cache = self.known.remove(&bond.identity).and_then(|(_, cache)| cache);
        self.known.insert(bond.identity, (bond, cache));
        self.save()
    }

    pub fn remember_layout(&mut self, identity: Peer, cache: Cache) -> std::io::Result<()> {
        match self.known.get_mut(&identity) {
            Some(entry) if entry.1.as_ref() != Some(&cache) => {
                entry.1 = Some(cache);
                self.save()
            }
            _ => Ok(()),
        }
    }

    pub fn remove(&mut self, identity: Peer) -> std::io::Result<()> {
        if self.known.remove(&identity).is_some() { self.save() } else { Ok(()) }
    }

    fn save(&self) -> std::io::Result<()> {
        write_private(
            &self.path,
            self.known
                .values()
                .map(|(bond, cache)| format!("{} {}", hex(&bond.encode()), cache.as_ref().map_or_else(|| String::from("-"), |cache| hex(&cache.encode())))),
        )
    }
}

pub fn entropy() -> std::io::Result<[u8; 32]> {
    let mut seed = [0u8; 32];
    std::fs::File::open(RANDOM)?.read_exact(&mut seed)?;
    if seed == [0; 32] {
        return Err(std::io::Error::other("all zero"));
    }
    Ok(seed)
}
