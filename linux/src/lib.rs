use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;

use mtkbt_core::usb::{self, Endpoint, Interface};

pub mod decode;

pub const LOCALES: [(&str, &str); 2] = [("ru", include_str!("../../locales/ru.ftl")), ("en", include_str!("../../locales/en.ftl"))];
pub const DEVICES: &str = "/sys/bus/usb/devices";
pub const FIRMWARE: &str = "/lib/firmware";
const LIMIT: u64 = 16 * 1024 * 1024;

pub fn catalog() -> drv_i18n::Catalog {
    drv_i18n::Catalog::new(&LOCALES)
}

pub struct Adapter {
    pub path: PathBuf,
    pub interfaces: Vec<Interface>,
    pub driver: Option<String>,
    pub speed: Option<String>,
}

fn small(path: &Path) -> Option<String> {
    let mut text = String::new();
    std::fs::File::open(path).ok()?.take(4096).read_to_string(&mut text).ok()?;
    Some(text.trim().to_string())
}

pub fn interfaces(descriptors: &[u8]) -> Vec<Interface> {
    let mut found: Vec<Interface> = Vec::new();
    let mut at = 0;
    while at + 2 <= descriptors.len() {
        let length = usize::from(descriptors[at]);
        if length < 2 || at + length > descriptors.len() {
            break;
        }
        let item = &descriptors[at..at + length];
        match item[1] {
            4 if length >= 9 => found.push(Interface { number: item[2], alternate: item[3], class: [item[5], item[6], item[7]], endpoints: Vec::new() }),
            5 if length >= 7 => {
                if let Some(interface) = found.last_mut() {
                    interface.endpoints.push(Endpoint { address: item[2], kind: item[3] & 3, packet: u16::from_le_bytes([item[4], item[5]]) & 0x7ff });
                }
            }
            _ => {}
        }
        at += length;
    }
    found
}

pub fn find(root: &Path) -> io::Result<Option<Adapter>> {
    for entry in std::fs::read_dir(root)? {
        let path = entry?.path();
        let id = |name: &str| small(&path.join(name)).and_then(|text| u16::from_str_radix(&text, 16).ok());
        if (id("idVendor"), id("idProduct")) != (Some(usb::VENDOR), Some(usb::PRODUCT)) {
            continue;
        }
        let mut descriptors = Vec::new();
        std::fs::File::open(path.join("descriptors"))?.take(64 * 1024).read_to_end(&mut descriptors)?;
        let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default().to_string();
        let driver = std::fs::read_link(path.join(format!("{name}:1.0")).join("driver"))
            .ok()
            .and_then(|link| link.file_name().map(|name| name.to_string_lossy().into_owned()));
        return Ok(Some(Adapter { interfaces: interfaces(&descriptors), driver, speed: small(&path.join("speed")), path }));
    }
    Ok(None)
}

pub fn firmware_path(root: &Path, name: &str) -> Option<PathBuf> {
    let plain = root.join(name);
    if plain.is_file() {
        return Some(plain);
    }
    let packed = root.join(format!("{name}.zst"));
    packed.is_file().then_some(packed)
}

pub fn read_firmware(path: &Path) -> io::Result<Vec<u8>> {
    if path.extension().is_some_and(|extension| extension == "zst") {
        let output = Command::new("zstd").args(["-dc", "--"]).arg(path).output()?;
        if !output.status.success() {
            return Err(io::Error::other(String::from_utf8_lossy(&output.stderr).trim().to_string()));
        }
        if output.stdout.len() as u64 > LIMIT {
            return Err(io::Error::from(io::ErrorKind::FileTooLarge));
        }
        return Ok(output.stdout);
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)?.take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err(io::Error::from(io::ErrorKind::FileTooLarge));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn this_adapter() -> Vec<u8> {
        let mut bytes = vec![0x12, 0x01, 0x10, 0x02, 0xef, 0x02, 0x01, 0x40, 0x89, 0x04, 0xcd, 0xe0, 0x00, 0x01, 0x05, 0x06, 0x07, 0x01];
        bytes.extend([0x09, 0x02, 0xfe, 0x00, 0x03, 0x01, 0x00, 0xe0, 0x32, 0x08, 0x0b, 0x00, 0x03, 0xe0, 0x01, 0x01, 0x00]);
        bytes.extend([0x09, 0x04, 0x00, 0x00, 0x03, 0xe0, 0x01, 0x01, 0x00]);
        bytes.extend([0x07, 0x05, 0x81, 0x03, 0x10, 0x00, 0x01, 0x07, 0x05, 0x82, 0x02, 0x00, 0x02, 0x00, 0x07, 0x05, 0x02, 0x02, 0x00, 0x02, 0x00]);
        for (alternate, packet) in [0u8, 9, 17, 25, 33, 49, 63].into_iter().enumerate() {
            bytes.extend([0x09, 0x04, 0x01, alternate as u8, 0x02, 0xe0, 0x01, 0x01, 0x00]);
            bytes.extend([0x07, 0x05, 0x83, 0x01, packet, 0x00, 0x04, 0x07, 0x05, 0x03, 0x01, packet, 0x00, 0x04]);
        }
        for alternate in 0..2u8 {
            bytes.extend([0x09, 0x04, 0x02, alternate, 0x02, 0xe0, 0x01, 0x01, 0x00]);
            bytes.extend([0x07, 0x05, 0x8a, 0x03, 0x40, 0x00, 0x01, 0x07, 0x05, 0x0a, 0x03, 0x40, 0x00, 0x01]);
        }
        bytes
    }

    #[test]
    fn the_descriptors_of_this_laptop_match_the_verified_layout() {
        let found = interfaces(&this_adapter());
        assert_eq!(found.len(), 1 + 7 + 2);
        assert!(usb::wired_as_verified(&found));
        let mut odd = found.clone();
        odd[0].endpoints.pop();
        assert!(!usb::wired_as_verified(&odd));
        assert!(interfaces(&[0x00, 0x04, 0x09]).is_empty());
        assert!(interfaces(&[0x09, 0x04]).is_empty());
    }
}
