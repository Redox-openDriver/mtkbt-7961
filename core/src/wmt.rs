use alloc::vec::Vec;

pub const OPCODE: u16 = 0xfc6f;
pub const EVENT: u8 = 0xe4;
pub const BLOCK: usize = 250;

pub mod op {
    pub const PATCH: u8 = 0x01;
    pub const FUNCTION: u8 = 0x06;
    pub const RESET: u8 = 0x07;
    pub const REGISTER: u8 = 0x08;
    pub const SEMAPHORE: u8 = 0x17;
}

pub mod flag {
    pub const QUERY: u8 = 0;
    pub const FIRST: u8 = 1;
    pub const MIDDLE: u8 = 2;
    pub const LAST: u8 = 3;
    pub const SWITCH: u8 = 0;
    pub const ASK: u8 = 4;
}

pub fn command(op: u8, flag: u8, data: &[u8]) -> Vec<u8> {
    let length = 5 + data.len();
    let mut packet = Vec::with_capacity(3 + length);
    packet.extend_from_slice(&OPCODE.to_le_bytes());
    packet.push(length as u8);
    packet.extend_from_slice(&[0x01, op]);
    packet.extend_from_slice(&(data.len() as u16 + 1).to_le_bytes());
    packet.push(flag);
    packet.extend_from_slice(data);
    packet
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Reply {
    pub op: u8,
    pub flag: u8,
    pub data: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Garbled {
    NotWmt(u8),
    Short,
    Direction(u8),
}

pub fn reply(buffer: &[u8]) -> Result<Option<Reply>, Garbled> {
    let Some((&code, rest)) = buffer.split_first() else { return Ok(None) };
    if code == 0 {
        return Ok(None);
    }
    if code != EVENT {
        return Err(Garbled::NotWmt(code));
    }
    let length = usize::from(*rest.first().ok_or(Garbled::Short)?);
    let body = rest.get(1..1 + length).ok_or(Garbled::Short)?;
    let [direction, op, _, _, flag] = *body.first_chunk::<5>().ok_or(Garbled::Short)?;
    if direction != 0x02 {
        return Err(Garbled::Direction(direction));
    }
    Ok(Some(Reply { op, flag, data: body[5..].to_vec() }))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Patch {
    Missing,
    Loading,
    Present,
}

impl Reply {
    pub fn patch(&self) -> Patch {
        match self.flag {
            2 => Patch::Present,
            1 => Patch::Loading,
            _ => Patch::Missing,
        }
    }

    pub fn function_on(&self) -> Option<bool> {
        match self.data.first_chunk::<2>() {
            Some(word) => match u16::from_be_bytes(*word) {
                0x0404 => Some(true),
                0x0420 => None,
                _ => Some(false),
            },
            None => Some(self.flag == 0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_ride_in_the_vendor_hci_command() {
        assert_eq!(command(op::FUNCTION, flag::SWITCH, &[1]), [0x6f, 0xfc, 0x06, 0x01, 0x06, 0x02, 0x00, 0x00, 0x01]);
        let block = command(op::PATCH, flag::FIRST, &[0xaa; 250]);
        assert_eq!(block.len(), 3 + 5 + 250);
        assert_eq!(&block[..8], &[0x6f, 0xfc, 255, 0x01, 0x01, 251, 0x00, 0x01]);
    }

    #[test]
    fn replies_are_read_from_a_zero_filled_control_buffer() {
        let mut buffer = [0u8; 64];
        assert_eq!(reply(&buffer), Ok(None));
        assert_eq!(reply(&[]), Ok(None));
        buffer[..7].copy_from_slice(&[0xe4, 0x05, 0x02, 0x01, 0x01, 0x00, 0x02]);
        let patch = reply(&buffer).unwrap().unwrap();
        assert_eq!((patch.op, patch.patch()), (op::PATCH, Patch::Present));
        let on = reply(&[0xe4, 0x07, 0x02, 0x06, 0x03, 0x00, 0x00, 0x04, 0x04]).unwrap().unwrap();
        assert_eq!(on.function_on(), Some(true));
        let starting = reply(&[0xe4, 0x07, 0x02, 0x06, 0x03, 0x00, 0x00, 0x04, 0x20]).unwrap().unwrap();
        assert_eq!(starting.function_on(), None);
        assert_eq!(reply(&[0xe4, 0x05, 0x02, 0x06, 0x01, 0x00, 0x00]).unwrap().unwrap().function_on(), Some(true));
        assert_eq!(reply(&[0x0e, 0x04, 1, 2, 3, 4]), Err(Garbled::NotWmt(0x0e)));
        assert_eq!(reply(&[0xe4, 0x09, 0x02]), Err(Garbled::Short));
        assert_eq!(reply(&[0xe4, 0x05, 0x01, 0x01, 0x01, 0x00, 0x00]), Err(Garbled::Direction(1)));
    }
}
