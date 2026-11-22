use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;
use core::convert::Infallible;

use crate::setup::{Device, Sent};
use crate::usb::{self, ControlIn, ControlOut};
use crate::wmt::{self, flag, op};

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Exchange {
    In(ControlIn, Vec<u8>),
    Out(ControlOut),
    Wait(u32),
}

pub struct Chip {
    pub registers: BTreeMap<u32, u32>,
    pub uhw: bool,
    pub silent: bool,
    pub busy: u32,
    pub delay: u32,
    pub on: bool,
    pub waited: u64,
    pub log: Vec<Exchange>,
    present: BTreeMap<u32, Vec<u8>>,
    receiving: Option<(u32, Vec<u8>)>,
    ready: Option<(u32, Vec<u8>)>,
}

impl Chip {
    pub fn mt7961() -> Chip {
        let registers = [(usb::CHIP_OLD, 0), (usb::CHIP, 0x7961), (usb::ROM_VERSION, 0x0000_0001), (usb::FLAVOR, 0)].into_iter().collect();
        Chip {
            registers,
            uhw: true,
            silent: false,
            busy: 0,
            delay: 2,
            on: false,
            waited: 0,
            log: Vec::new(),
            present: BTreeMap::new(),
            receiving: None,
            ready: None,
        }
    }

    pub fn preload(&mut self, address: u32) {
        self.present.insert(address, Vec::new());
    }

    pub fn received(&self, address: u32) -> Option<Vec<u8>> {
        self.present.get(&address).cloned()
    }

    fn answer(&mut self, op: u8, flag: u8, data: &[u8]) {
        let mut body = vec![0x02, op];
        body.extend_from_slice(&(data.len() as u16 + 1).to_le_bytes());
        body.push(flag);
        body.extend_from_slice(data);
        let mut event = vec![wmt::EVENT, body.len() as u8];
        event.extend(body);
        if !self.silent {
            self.ready = Some((self.delay, event));
        }
    }

    fn wmt(&mut self, data: &[u8]) {
        let (op, position, payload) = (data[4], data[7], &data[8..]);
        match (op, position) {
            (op::PATCH, flag::QUERY) => {
                let address = u32::from_le_bytes([payload[1], payload[2], payload[3], payload[4]]);
                let state = if self.busy > 0 {
                    self.busy = self.busy.saturating_sub(1);
                    1
                } else if self.present.contains_key(&address) {
                    2
                } else {
                    let length = u32::from_le_bytes([payload[5], payload[6], payload[7], payload[8]]);
                    self.receiving = Some((address, Vec::with_capacity(length as usize)));
                    0
                };
                self.answer(op, state, &[]);
            }
            (op::PATCH, _) => {
                if let Some((address, bytes)) = self.receiving.as_mut() {
                    bytes.extend_from_slice(payload);
                    if position == flag::LAST {
                        let (address, bytes) = (*address, core::mem::take(bytes));
                        self.present.insert(address, bytes);
                        self.receiving = None;
                    }
                }
                self.answer(op, 0, &[]);
            }
            (op::FUNCTION, flag::SWITCH) => {
                self.on = payload.first() == Some(&1);
                self.answer(op, 0, &[]);
            }
            _ => self.answer(op, 0, &[]),
        }
    }
}

impl Device for Chip {
    type Error = Infallible;

    fn control_in(&mut self, request: ControlIn) -> Result<Vec<u8>, Infallible> {
        let mut answer = vec![0u8; usize::from(request.length)];
        if request == ControlIn::wmt_event() {
            match self.ready.take() {
                Some((0, event)) => answer[..event.len()].copy_from_slice(&event),
                Some((left, event)) => self.ready = Some((left - 1, event)),
                None => {}
            }
        } else if request.request == 0x63 {
            let address = u32::from(request.value) << 16 | u32::from(request.index);
            answer[..4].copy_from_slice(&self.registers.get(&address).copied().unwrap_or(0).to_le_bytes());
        }
        self.log.push(Exchange::In(request, answer.clone()));
        Ok(answer)
    }

    fn control_out(&mut self, request: ControlOut) -> Result<Sent, Infallible> {
        let sent = if request.request_type == usb::UHW_OUT && !self.uhw {
            Sent::Unsupported
        } else {
            if request.request_type == usb::CLASS_OUT && request.data.starts_with(&wmt::OPCODE.to_le_bytes()) {
                self.wmt(&request.data);
            }
            Sent::Done
        };
        self.log.push(Exchange::Out(request));
        Ok(sent)
    }

    fn wait(&mut self, micros: u32) {
        self.waited += u64::from(micros);
        self.log.push(Exchange::Wait(micros));
    }
}
