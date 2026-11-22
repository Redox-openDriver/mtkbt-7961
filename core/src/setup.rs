use alloc::string::String;
use alloc::vec::Vec;

use crate::firmware::{self, SPEC};
use crate::usb::{self, ControlIn, ControlOut};
use crate::wmt::{self, Patch, Reply, flag, op};

pub const POLL_PAUSE: u32 = 500;
pub const POLLS: u32 = 20_000;
pub const LOADING_PAUSE: u32 = 100_000;
pub const LOADING_TRIES: u32 = 20;
pub const SETTLE: u32 = 100_000;
const OLD_CHIP: u32 = 0x7663;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sent {
    Done,
    Unsupported,
}

pub trait Device {
    type Error: core::fmt::Debug;

    fn control_in(&mut self, request: ControlIn) -> Result<Vec<u8>, Self::Error>;
    fn control_out(&mut self, request: ControlOut) -> Result<Sent, Self::Error>;
    fn wait(&mut self, micros: u32);
}

#[derive(Debug, PartialEq, Eq)]
pub enum Fault<E> {
    Usb(E),
    Chip(u32),
    Firmware(String),
    Broken(firmware::Broken),
    Garbled(wmt::Garbled),
    Silent(u8),
    Mismatch { asked: u8, got: u8 },
    StillLoading(usize),
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Stage {
    Chip { chip: u32, rom: u32, flavor: bool },
    Firmware { name: String, built: String },
    Present(usize),
    Loading { section: usize, address: u32, bytes: u32 },
    Loaded(usize),
    EndpointReset(bool),
    On,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Summary {
    pub chip: u32,
    pub rom: u32,
    pub flavor: bool,
    pub firmware: String,
    pub built: String,
    pub loaded: Vec<usize>,
    pub present: Vec<usize>,
    pub endpoint_reset: bool,
}

fn register<D: Device>(device: &mut D, address: u32) -> Result<u32, Fault<D::Error>> {
    let bytes = device.control_in(ControlIn::read_register(address)).map_err(Fault::Usb)?;
    Ok(bytes.first_chunk::<4>().map_or(0, |word| u32::from_le_bytes(*word)))
}

pub fn exchange<D: Device>(device: &mut D, op: u8, flag: u8, data: &[u8]) -> Result<Reply, Fault<D::Error>> {
    device.control_out(ControlOut::command(&wmt::command(op, flag, data))).map_err(Fault::Usb)?;
    for _ in 0..POLLS {
        let buffer = device.control_in(ControlIn::wmt_event()).map_err(Fault::Usb)?;
        match wmt::reply(&buffer).map_err(Fault::Garbled)? {
            Some(reply) if reply.op == op => return Ok(reply),
            Some(reply) => return Err(Fault::Mismatch { asked: op, got: reply.op }),
            None => device.wait(POLL_PAUSE),
        }
    }
    Err(Fault::Silent(op))
}

pub fn identify<D: Device>(device: &mut D) -> Result<(u32, u32, bool), Fault<D::Error>> {
    let old = register(device, usb::CHIP_OLD)?;
    if old == OLD_CHIP {
        return Err(Fault::Chip(old));
    }
    let chip = register(device, usb::CHIP)?;
    let rom = register(device, usb::ROM_VERSION)?;
    let flavor = register(device, usb::FLAVOR)? & 0x80 != 0;
    Ok((chip, rom, flavor))
}

pub fn bring_up<D: Device>(device: &mut D, load: impl FnOnce(&str) -> Option<Vec<u8>>, report: &mut impl FnMut(&Stage)) -> Result<Summary, Fault<D::Error>> {
    let (chip, rom, flavor) = identify(device)?;
    report(&Stage::Chip { chip, rom, flavor });
    let name = firmware::name(chip, rom, flavor).ok_or(Fault::Chip(chip))?;
    let file = load(&name).ok_or_else(|| Fault::Firmware(name.clone()))?;
    let patch = firmware::parse(&file).map_err(Fault::Broken)?;
    report(&Stage::Firmware { name: name.clone(), built: patch.built.clone() });
    let mut summary = Summary { chip, rom, flavor, firmware: name, built: patch.built.clone(), loaded: Vec::new(), present: Vec::new(), endpoint_reset: false };
    for section in patch.sections.iter().filter(|section| section.loaded()) {
        let mut query = [0u8; 1 + SPEC];
        query[1..].copy_from_slice(&section.spec);
        let mut tries = 0;
        let state = loop {
            match exchange(device, op::PATCH, flag::QUERY, &query)?.patch() {
                Patch::Loading if tries < LOADING_TRIES => {
                    tries += 1;
                    device.wait(LOADING_PAUSE);
                }
                Patch::Loading => return Err(Fault::StillLoading(section.index)),
                state => break state,
            }
        };
        if state == Patch::Present {
            report(&Stage::Present(section.index));
            summary.present.push(section.index);
            continue;
        }
        report(&Stage::Loading { section: section.index, address: section.address, bytes: section.load });
        let bytes = section.bytes(&file);
        let count = bytes.len().div_ceil(wmt::BLOCK);
        for (at, block) in bytes.chunks(wmt::BLOCK).enumerate() {
            let position = match at {
                0 => flag::FIRST,
                _ if at + 1 == count => flag::LAST,
                _ => flag::MIDDLE,
            };
            if exchange(device, op::PATCH, position, block)?.patch() == Patch::Loading {
                return Err(Fault::StillLoading(section.index));
            }
        }
        report(&Stage::Loaded(section.index));
        summary.loaded.push(section.index);
    }
    device.wait(SETTLE);
    summary.endpoint_reset = device.control_out(ControlOut::write_uhw(usb::ENDPOINT_RESET, usb::ENDPOINT_RESET_BOTH)).map_err(Fault::Usb)? == Sent::Done;
    report(&Stage::EndpointReset(summary.endpoint_reset));
    exchange(device, op::FUNCTION, flag::SWITCH, &[1])?;
    report(&Stage::On);
    Ok(summary)
}

pub fn shut_down<D: Device>(device: &mut D) -> Result<(), Fault<D::Error>> {
    exchange(device, op::FUNCTION, flag::SWITCH, &[0]).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firmware::sample;
    use crate::simulate::{Chip, Exchange};
    use alloc::vec;

    fn firmware() -> Vec<u8> {
        sample(&[(0x0090_0000, 1000), (0x0091_8c00, 600), (0, 127), (0, 15)])
    }

    fn commands(chip: &Chip) -> Vec<(u8, u8, usize)> {
        chip.log
            .iter()
            .filter_map(|exchange| match exchange {
                Exchange::Out(out) if out.data.starts_with(&[0x6f, 0xfc]) => Some((out.data[4], out.data[7], out.data.len() - 8)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_cold_chip_gets_both_sections_in_blocks_and_switches_on() {
        let mut chip = Chip::mt7961();
        let mut stages = Vec::new();
        let summary =
            bring_up(&mut chip, |name| (name == "mediatek/BT_RAM_CODE_MT7961_1_2_hdr.bin").then(firmware), &mut |stage| stages.push(stage.clone())).unwrap();
        assert_eq!((summary.loaded, summary.present, summary.endpoint_reset), (vec![0, 1], vec![], true));
        let sent = commands(&chip);
        assert_eq!(sent.len(), 1 + 4 + 1 + 3 + 1);
        assert_eq!(sent[0], (op::PATCH, flag::QUERY, 53));
        assert_eq!(&sent[1..5], &[(op::PATCH, flag::FIRST, 250), (op::PATCH, flag::MIDDLE, 250), (op::PATCH, flag::MIDDLE, 250), (op::PATCH, flag::LAST, 250)]);
        assert_eq!(sent[9], (op::FUNCTION, flag::SWITCH, 1));
        assert_eq!(chip.received(0x0090_0000), Some(firmware()[0x160..0x160 + 1000].to_vec()));
        assert!(chip.on);
        assert_eq!(stages.last(), Some(&Stage::On));
        assert!(stages.contains(&Stage::Loading { section: 1, address: 0x0091_8c00, bytes: 600 }));
        assert!(chip.log.iter().any(|exchange| matches!(exchange, Exchange::Out(out) if out.request_type == usb::UHW_OUT)));
    }

    #[test]
    fn a_warm_chip_keeps_its_firmware_and_redox_skips_the_endpoint_reset() {
        let mut chip = Chip::mt7961();
        chip.preload(0x0090_0000);
        chip.preload(0x0091_8c00);
        chip.uhw = false;
        let summary = bring_up(&mut chip, |_| Some(firmware()), &mut |_| {}).unwrap();
        assert_eq!((summary.loaded, summary.present, summary.endpoint_reset), (vec![], vec![0, 1], false));
        assert_eq!(commands(&chip).len(), 3);
        shut_down(&mut chip).unwrap();
        assert!(!chip.on);
    }

    #[test]
    fn failures_name_what_went_wrong() {
        let mut chip = Chip::mt7961();
        assert_eq!(bring_up(&mut chip, |_| None, &mut |_| {}), Err(Fault::Firmware("mediatek/BT_RAM_CODE_MT7961_1_2_hdr.bin".into())));
        let mut other = Chip::mt7961();
        other.registers.insert(usb::CHIP, 0x7615);
        assert_eq!(bring_up(&mut other, |_| Some(firmware()), &mut |_| {}), Err(Fault::Chip(0x7615)));
        let mut old = Chip::mt7961();
        old.registers.insert(usb::CHIP_OLD, 0x7663);
        assert_eq!(identify(&mut old), Err(Fault::Chip(0x7663)));
        let mut broken = firmware();
        broken.truncate(500);
        assert!(matches!(bring_up(&mut Chip::mt7961(), |_| Some(broken), &mut |_| {}), Err(Fault::Broken(_))));
        let mut silent = Chip::mt7961();
        silent.silent = true;
        assert_eq!(bring_up(&mut silent, |_| Some(firmware()), &mut |_| {}), Err(Fault::Silent(op::PATCH)));
        assert!(silent.waited >= u64::from(POLLS - 1) * u64::from(POLL_PAUSE));
        let mut busy = Chip::mt7961();
        busy.busy = u32::MAX;
        assert_eq!(bring_up(&mut busy, |_| Some(firmware()), &mut |_| {}), Err(Fault::StillLoading(0)));
        let mut slow = Chip::mt7961();
        slow.busy = 3;
        assert!(bring_up(&mut slow, |_| Some(firmware()), &mut |_| {}).is_ok());
    }
}
