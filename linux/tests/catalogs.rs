use std::collections::BTreeSet;

const SOURCES: [&str; 3] = [include_str!("../src/bin/mtkbt-dev.rs"), include_str!("../src/lib.rs"), include_str!("../../redox/src/bin/mtkbtd.rs")];
const PREFIXES: [&str; 2] = ["dev-", "redox-"];

fn used() -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    for source in SOURCES.iter().chain([include_str!("../../redox/src/lib.rs")].iter()) {
        for piece in source.split('"').skip(1).step_by(2) {
            if PREFIXES.iter().any(|prefix| piece.starts_with(prefix))
                && !piece.ends_with('-')
                && piece.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            {
                keys.insert(piece.to_string());
            }
        }
    }
    keys
}

#[test]
fn every_language_has_every_message_the_tools_name_with_the_same_variables() {
    let reference: BTreeSet<String> = drv_i18n::keys(mtkbt_linux::LOCALES[0].1).into_iter().collect();
    for (language, source) in mtkbt_linux::LOCALES {
        assert_eq!(drv_i18n::keys(source).into_iter().collect::<BTreeSet<_>>(), reference, "{language}");
        for key in &reference {
            assert_eq!(drv_i18n::variables(source, key), drv_i18n::variables(mtkbt_linux::LOCALES[0].1, key), "{language}: {key}");
        }
    }
    let missing: Vec<String> = used().into_iter().filter(|key| !reference.contains(key)).collect();
    assert!(missing.is_empty(), "{missing:?}");
    let unused: Vec<&String> = reference.iter().filter(|key| !used().contains(*key)).collect();
    assert!(unused.is_empty(), "{unused:?}");
}

#[test]
#[ignore = "reads the firmware file installed on this machine"]
fn the_installed_firmware_parses_and_plans() {
    let name = mtkbt_core::firmware::name(0x7961, 1, false).unwrap();
    let Some(path) = mtkbt_linux::firmware_path(std::path::Path::new(mtkbt_linux::FIRMWARE), &name) else {
        eprintln!("{name} is not installed: skipped");
        return;
    };
    let file = mtkbt_linux::read_firmware(&path).unwrap();
    let patch = mtkbt_core::firmware::parse(&file).unwrap();
    assert_eq!(patch.platform, "ALPS");
    assert!(patch.sections.iter().filter(|section| section.loaded()).count() >= 1);
    let mut chip = mtkbt_core::simulate::Chip::mt7961();
    let summary = mtkbt_core::bring_up(&mut chip, |_| Some(file.clone()), &mut |_| {}).unwrap();
    assert!(chip.on && !summary.loaded.is_empty());
    for section in patch.sections.iter().filter(|section| section.loaded()) {
        assert_eq!(chip.received(section.address).unwrap(), section.bytes(&file));
    }
}
