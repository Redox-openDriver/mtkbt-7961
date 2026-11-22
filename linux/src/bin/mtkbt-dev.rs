use std::path::{Path, PathBuf};
use std::process::ExitCode;

use drv_i18n::{Catalog, Fail, Msg, as_msg};
use mtkbt_core::firmware;
use mtkbt_core::setup::{self, Stage};
use mtkbt_core::simulate::{Chip, Exchange};
use mtkbt_core::usb::{self, ControlIn};
use mtkbt_core::wmt;
use mtkbt_linux::decode::{Decoder, Line};
use vinculum::btsnoop;

type BoxError = Box<dyn std::error::Error>;

const CHIP: u32 = 0x7961;
const ROM: u32 = 0x0000_0001;

fn default_firmware() -> Result<PathBuf, BoxError> {
    let name = firmware::name(CHIP, ROM, false).ok_or_else(|| Fail::new("dev-firmware-unknown").arg("chip", format!("{CHIP:#06x}")))?;
    mtkbt_linux::firmware_path(Path::new(mtkbt_linux::FIRMWARE), &name)
        .ok_or_else(|| Fail::new("dev-no-file").arg("file", format!("{}/{name}", mtkbt_linux::FIRMWARE)).into())
}

fn load(path: &Path) -> Result<Vec<u8>, BoxError> {
    mtkbt_linux::read_firmware(path).map_err(|e| Fail::new("dev-read-failed").arg("file", path.display()).arg("detail", e).into())
}

fn chosen(argument: Option<&String>) -> Result<PathBuf, BoxError> {
    match argument {
        Some(path) => Ok(PathBuf::from(path)),
        None => default_firmware(),
    }
}

fn show_firmware(catalog: &Catalog, path: &Path) -> Result<(), BoxError> {
    let file = load(path)?;
    let patch = firmware::parse(&file).map_err(|e| Fail::new("dev-firmware-broken").arg("detail", format!("{e:?}")))?;
    println!("{}", catalog.render(&Msg::new("dev-firmware-file").arg("file", path.display())));
    println!(
        "{}",
        catalog.render(
            &Msg::new("dev-firmware-built")
                .arg("built", &patch.built)
                .arg("platform", &patch.platform)
                .arg("hardware", format!("{:#06x}", patch.hardware))
                .arg("software", format!("{:#06x}", patch.software))
        )
    );
    let (mut bytes, mut commands) = (0u64, 0usize);
    for section in &patch.sections {
        let message = if section.loaded() {
            let blocks = (section.load as usize).div_ceil(wmt::BLOCK);
            bytes += u64::from(section.load);
            commands += 1 + blocks;
            Msg::new("dev-firmware-section").num("blocks", blocks).arg("address", format!("{:#010x}", section.address))
        } else {
            Msg::new("dev-firmware-skipped")
        };
        println!("{}", catalog.render(&message.num("index", section.index).arg("kind", format!("{:#010x}", section.kind)).num("bytes", section.size)));
    }
    println!("{}", catalog.render(&Msg::new("dev-firmware-total").num("bytes", bytes).num("commands", commands + 1)));
    Ok(())
}

fn stage_message(stage: &Stage) -> Msg {
    match stage {
        Stage::Chip { chip, rom, flavor } => {
            Msg::new("dev-plan-chip").arg("chip", format!("{chip:#06x}")).arg("rom", format!("{rom:#010x}")).arg("flavor", if *flavor { "1a" } else { "1" })
        }
        Stage::Firmware { name, built } => Msg::new("dev-plan-firmware").arg("name", name).arg("built", built),
        Stage::Present(section) => Msg::new("dev-plan-present").num("section", section),
        Stage::Loading { section, address, bytes } => {
            Msg::new("dev-plan-loading").num("section", section).arg("address", format!("{address:#010x}")).num("bytes", bytes)
        }
        Stage::Loaded(section) => Msg::new("dev-plan-loaded").num("section", section),
        Stage::EndpointReset(true) => Msg::new("dev-plan-reset-done"),
        Stage::EndpointReset(false) => Msg::new("dev-plan-reset-skipped"),
        Stage::On => Msg::new("dev-plan-on"),
    }
}

fn plan(catalog: &Catalog, path: &Path, redox: bool) -> Result<(), BoxError> {
    let file = load(path)?;
    let mut chip = Chip::mt7961();
    chip.uhw = !redox;
    let mut lines = Vec::new();
    let mut bytes = 0u64;
    let outcome = setup::bring_up(&mut chip, |_| Some(file), &mut |stage| {
        if let Stage::Loading { bytes: section, .. } = stage {
            bytes += u64::from(*section);
        }
        lines.push(stage_message(stage));
    });
    for line in &lines {
        println!("{}", catalog.render(line));
    }
    if let Err(fault) = outcome {
        return Err(Fail::new("dev-plan-failed").arg("detail", format!("{fault:?}")).into());
    }
    let reads =
        chip.log.iter().filter(|exchange| matches!(exchange, Exchange::In(request, _) if request.request == ControlIn::read_register(0).request)).count();
    let commands = chip.log.iter().filter(|exchange| matches!(exchange, Exchange::Out(out) if out.request_type == usb::CLASS_OUT)).count();
    println!("{}", catalog.render(&Msg::new("dev-plan-counts").num("reads", reads).num("commands", commands).num("bytes", bytes)));
    println!("{}", catalog.text("dev-plan-simulated"));
    Ok(())
}

fn show_usb(catalog: &Catalog) -> Result<(), BoxError> {
    let root = Path::new(mtkbt_linux::DEVICES);
    let adapter = mtkbt_linux::find(root).map_err(|e| Fail::new("dev-read-failed").arg("file", root.display()).arg("detail", e))?;
    let Some(adapter) = adapter else {
        println!("{}", catalog.render(&Msg::new("dev-usb-none").arg("root", root.display())));
        return Ok(());
    };
    let driver = adapter.driver.clone().unwrap_or_else(|| catalog.text("dev-usb-unbound"));
    println!(
        "{}",
        catalog.render(
            &Msg::new("dev-usb-found").arg("path", adapter.path.display()).arg("driver", driver).arg("speed", adapter.speed.clone().unwrap_or_default())
        )
    );
    for interface in &adapter.interfaces {
        let class = format!("{:02x}/{:02x}/{:02x}", interface.class[0], interface.class[1], interface.class[2]);
        println!(
            "{}",
            catalog.render(&Msg::new("dev-usb-interface").num("number", interface.number).num("alternate", interface.alternate).arg("class", class))
        );
        for endpoint in &interface.endpoints {
            let kind = match endpoint.kind {
                usb::BULK => "dev-usb-kind-bulk",
                usb::INTERRUPT => "dev-usb-kind-interrupt",
                usb::ISOCHRONOUS => "dev-usb-kind-isochronous",
                _ => "dev-usb-kind-control",
            };
            println!(
                "{}",
                catalog.render(
                    &Msg::new("dev-usb-endpoint")
                        .arg("address", format!("{:#04x}", endpoint.address))
                        .arg("kind", catalog.text(kind))
                        .num("packet", endpoint.packet)
                )
            );
        }
    }
    println!("{}", catalog.text(if usb::wired_as_verified(&adapter.interfaces) { "dev-usb-verified" } else { "dev-usb-different" }));
    Ok(())
}

fn decode(catalog: &Catalog, path: &Path) -> Result<(), BoxError> {
    let file = std::fs::read(path).map_err(|e| Fail::new("dev-read-failed").arg("file", path.display()).arg("detail", e))?;
    let records = btsnoop::records(&file).map_err(|e| Fail::new("dev-decode-bad").arg("detail", format!("{e:?}")))?;
    let start = records.iter().map(|record| match record {
        btsnoop::Record::Packet { time, .. } | btsnoop::Record::Command { time, .. } | btsnoop::Record::Note { time, .. } => *time,
    });
    let first = start.min().unwrap_or(0);
    let mut decoder = Decoder::default();
    let (mut commands, mut events, mut data, mut hidden) = (0usize, 0usize, 0usize, 0usize);
    for record in &records {
        let Some(line) = decoder.record(record) else { continue };
        let key = match line.line {
            Line::Command => {
                commands += 1;
                "dev-decode-command"
            }
            Line::Event => {
                events += 1;
                "dev-decode-event"
            }
            Line::Sent => {
                data += 1;
                "dev-decode-sent"
            }
            Line::Received => {
                data += 1;
                "dev-decode-received"
            }
            Line::Note => "dev-decode-note",
        };
        let elapsed = line.time.saturating_sub(first);
        let mut what = line.what;
        if line.hidden {
            hidden += 1;
            what = format!("{what} {}", catalog.text("dev-decode-hidden"));
        }
        println!("{}", catalog.render(&Msg::new(key).arg("time", format!("+{}.{:06}", elapsed / 1_000_000, elapsed % 1_000_000)).arg("what", what)));
    }
    println!(
        "{}",
        catalog.render(
            &Msg::new("dev-decode-summary")
                .num("records", records.len())
                .num("commands", commands)
                .num("events", events)
                .num("data", data)
                .num("hidden", hidden)
        )
    );
    Ok(())
}

fn run(catalog: &Catalog) -> Result<(), BoxError> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("firmware") => show_firmware(catalog, &chosen(args.get(1))?),
        Some("plan") => {
            let redox = args.iter().any(|arg| arg == "--redox");
            let file = args.iter().skip(1).find(|arg| !arg.starts_with("--"));
            plan(catalog, &chosen(file)?, redox)
        }
        Some("usb") => show_usb(catalog),
        Some("decode") => match args.get(1) {
            Some(path) => decode(catalog, Path::new(path)),
            None => Err(Fail::new("dev-bad-option").arg("value", "decode").into()),
        },
        None | Some("help" | "--help" | "-h") => {
            println!("{}", catalog.text("dev-usage"));
            Ok(())
        }
        Some(other) => Err(Fail::new("dev-bad-option").arg("value", other).into()),
    }
}

fn main() -> ExitCode {
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    let catalog = mtkbt_linux::catalog();
    match run(&catalog) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{}", catalog.render(&as_msg(e.as_ref(), "dev-error")));
            ExitCode::FAILURE
        }
    }
}
