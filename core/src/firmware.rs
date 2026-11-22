use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

pub const HEADER: usize = 32;
pub const GLOBAL: usize = 64;
pub const SECTION: usize = 64;
pub const SPEC: usize = 52;
const SPEC_AT: usize = 12;
const MOST_SECTIONS: u32 = 64;

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Section {
    pub index: usize,
    pub kind: u32,
    pub offset: u32,
    pub size: u32,
    pub address: u32,
    pub load: u32,
    pub spec: [u8; SPEC],
}

impl Section {
    pub fn loaded(&self) -> bool {
        self.load > 0
    }

    pub fn bytes<'a>(&self, file: &'a [u8]) -> &'a [u8] {
        let start = self.offset as usize;
        &file[start..start + self.load as usize]
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Patch {
    pub built: String,
    pub platform: String,
    pub hardware: u16,
    pub software: u16,
    pub sections: Vec<Section>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Broken {
    Short(usize),
    Sections(u32),
    Outside(usize),
}

fn word(file: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(*file.get(at..at + 4)?.first_chunk::<4>()?))
}

fn text(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&byte| byte == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).chars().filter(|c| c.is_ascii_graphic()).collect()
}

pub fn parse(file: &[u8]) -> Result<Patch, Broken> {
    if file.len() < HEADER + GLOBAL {
        return Err(Broken::Short(file.len()));
    }
    let count = word(file, HEADER + 12).ok_or(Broken::Short(file.len()))?;
    if count == 0 || count > MOST_SECTIONS {
        return Err(Broken::Sections(count));
    }
    let map_end = HEADER + GLOBAL + SECTION * count as usize;
    if file.len() < map_end {
        return Err(Broken::Short(file.len()));
    }
    let mut sections = Vec::with_capacity(count as usize);
    for index in 0..count as usize {
        let at = HEADER + GLOBAL + SECTION * index;
        let field = |offset: usize| word(file, at + offset).expect("inside the map");
        let section = Section {
            index,
            kind: field(0),
            offset: field(4),
            size: field(8),
            address: field(12),
            load: field(16),
            spec: *file[at + SPEC_AT..at + SPEC_AT + SPEC].first_chunk::<SPEC>().expect("inside the map"),
        };
        let end = u64::from(section.offset) + u64::from(section.load.max(section.size));
        if (section.offset as usize) < map_end || end > file.len() as u64 || section.load > section.size {
            return Err(Broken::Outside(index));
        }
        sections.push(section);
    }
    Ok(Patch {
        built: text(&file[..16]),
        platform: text(&file[16..20]),
        hardware: u16::from_le_bytes([file[20], file[21]]),
        software: u16::from_le_bytes([file[22], file[23]]),
        sections,
    })
}

pub fn name(chip: u32, rom: u32, flavor: bool) -> Option<String> {
    let number = (rom & 0xff) + 1;
    match chip {
        0x7961 if flavor => Some(format!("mediatek/BT_RAM_CODE_MT7961_1a_{number:x}_hdr.bin")),
        0x7961 | 0x7922 | 0x7902 => Some(format!("mediatek/BT_RAM_CODE_MT{chip:04x}_1_{number:x}_hdr.bin")),
        0x7925 => Some(format!("mediatek/mt7925/BT_RAM_CODE_MT7925_1_{number:x}_hdr.bin")),
        _ => None,
    }
}

#[cfg(test)]
pub fn sample(sections: &[(u32, usize)]) -> Vec<u8> {
    let mut file = Vec::new();
    file.extend_from_slice(b"20260224111243\0\0ALPS");
    file.extend_from_slice(&0x008au16.to_le_bytes());
    file.extend_from_slice(&0x008au16.to_le_bytes());
    file.extend_from_slice(&u32::MAX.to_le_bytes());
    file.extend_from_slice(&[0; HEADER - 28]);
    file.extend_from_slice(&[0; 12]);
    file.extend_from_slice(&(sections.len() as u32).to_le_bytes());
    file.extend_from_slice(&[0; GLOBAL - 16]);
    let mut offset = HEADER + GLOBAL + SECTION * sections.len();
    for &(address, length) in sections {
        let mut map = [0u8; SECTION];
        map[0..4].copy_from_slice(&0x0001_0002u32.to_le_bytes());
        map[4..8].copy_from_slice(&(offset as u32).to_le_bytes());
        map[8..12].copy_from_slice(&(length as u32).to_le_bytes());
        map[12..16].copy_from_slice(&address.to_le_bytes());
        map[16..20].copy_from_slice(&(if address == 0 { 0 } else { length as u32 }).to_le_bytes());
        file.extend_from_slice(&map);
        offset += length;
    }
    for (index, &(_, length)) in sections.iter().enumerate() {
        file.extend((0..length).map(|at| (at + index) as u8));
    }
    file
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_layout_of_the_patch_file_reads_back() {
        let file = sample(&[(0x0090_0000, 1000), (0x0091_8c00, 600), (0, 127)]);
        let patch = parse(&file).unwrap();
        assert_eq!((patch.built.as_str(), patch.platform.as_str(), patch.hardware, patch.software), ("20260224111243", "ALPS", 0x8a, 0x8a));
        assert_eq!(patch.sections.len(), 3);
        assert_eq!((patch.sections[0].address, patch.sections[0].load, patch.sections[0].offset), (0x0090_0000, 1000, 0x120));
        assert_eq!(&patch.sections[1].spec[..8], &[0x00, 0x8c, 0x91, 0x00, 0x58, 0x02, 0x00, 0x00]);
        assert!(!patch.sections[2].loaded());
        assert_eq!(patch.sections[1].bytes(&file)[..3], [1, 2, 3]);
    }

    #[test]
    fn damaged_files_are_refused() {
        let good = sample(&[(0x0090_0000, 100)]);
        assert_eq!(parse(&good[..50]), Err(Broken::Short(50)));
        assert_eq!(parse(&good[..good.len() - 1]), Err(Broken::Outside(0)));
        let mut many = good.clone();
        many[44..48].copy_from_slice(&1000u32.to_le_bytes());
        assert_eq!(parse(&many), Err(Broken::Sections(1000)));
        let mut inside = good.clone();
        inside[100..104].copy_from_slice(&8u32.to_le_bytes());
        assert_eq!(parse(&inside), Err(Broken::Outside(0)));
    }

    #[test]
    fn firmware_names_follow_the_rom_version() {
        assert_eq!(name(0x7961, 0x0000_0001, false).unwrap(), "mediatek/BT_RAM_CODE_MT7961_1_2_hdr.bin");
        assert_eq!(name(0x7961, 0x0000_0001, true).unwrap(), "mediatek/BT_RAM_CODE_MT7961_1a_2_hdr.bin");
        assert_eq!(name(0x7925, 0x0000_0000, false).unwrap(), "mediatek/mt7925/BT_RAM_CODE_MT7925_1_1_hdr.bin");
        assert_eq!(name(0x7663, 0, false), None);
    }
}
