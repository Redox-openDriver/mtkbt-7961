use std::collections::{BTreeMap, VecDeque};
use std::convert::Infallible;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use drv_i18n::{Catalog, Fail, Msg, as_msg};
use event::{EventFlags, RawEventQueue};
use mtkbt_core::setup::{self, Stage};
use mtkbt_core::usb;
use mtkbt_redox::{Arrived, Bonds, BoxError, Control, Keys, Pipes, SCHEME};
use orbclient::{ButtonEvent, MouseRelativeEvent, ScrollEvent};
use redox_scheme::scheme::{SchemeSync, register_sync_scheme};
use redox_scheme::{CallerCtx, OpenResult, Socket};
use scheme_utils::{FpathWriter, HandleMap, ReadinessBased};
use syscall::data::TimeSpec;
use syscall::error::{EACCES, EBADF, EINVAL, ENOENT, ENOTDIR, EWOULDBLOCK, Error, Result};
use syscall::schemev2::NewFdFlags;
use vinculum::a2dp::Config;
use vinculum::addr::{Addr, Peer};
use vinculum::avrcp::Button;
use vinculum::hid::Pointer;
use vinculum::host::{Host, Notice, Out, Settings};
use vinculum::resample::Resampler;
use vinculum::stream::Kind;
use xhcid_interface::{PortId, XhciEndpHandle};

const ON_SCHEME: usize = 1;
const ON_WAKE: usize = 2;
const ON_TIMER: usize = 3;
const TICK: Duration = Duration::from_millis(10);
const HEARTBEAT: Duration = Duration::from_secs(1);
const BUFFERED_MILLIS: u64 = 300;
const ROOT: u32 = 0;
const NANOS_IN_SECOND: u128 = 1_000_000_000;
const SEARCH_SECONDS: f32 = 10.0;
const MIXER_RATE: u32 = 44100;
const MIXER_CHANNELS: usize = 2;
const HEARD_MILLIS: usize = 250;

fn say(catalog: &Catalog, message: &Msg) {
    eprintln!("{}", catalog.render(message));
}

enum Handle {
    Root,
    Status,
    Control,
    Audio,
}

struct Playing {
    addr: Addr,
    channels: usize,
    resampler: Resampler,
    started: Instant,
    sent: u64,
}

struct Listening {
    addr: Addr,
    channels: usize,
    resampler: Resampler,
    mixer: libredox::Fd,
    queue: VecDeque<u8>,
}

#[derive(Default)]
struct Known {
    audio: Option<(Config, bool)>,
    volume: Option<u8>,
    streaming: bool,
}

#[derive(Default)]
struct Mouse {
    buttons: u32,
    battery: Option<u8>,
}

fn kind_key(appearance: Option<u16>) -> &'static str {
    match appearance {
        Some(0x03c2) => "redox-le-kind-mouse",
        Some(0x03c1) => "redox-le-kind-keyboard",
        _ => "redox-le-kind-other",
    }
}

fn to_stereo(pcm: &[i16], channels: usize) -> Vec<i16> {
    if channels == 1 { pcm.iter().flat_map(|&sample| [sample, sample]).collect() } else { pcm.to_vec() }
}

fn to_mono(pcm: &[i16]) -> Vec<i16> {
    pcm.as_chunks::<2>().0.iter().map(|[left, right]| ((i32::from(*left) + i32::from(*right)) / 2) as i16).collect()
}

struct Bluetooth {
    host: Host,
    control: Control,
    acl_out: XhciEndpHandle,
    keys: Keys,
    bonds: Bonds,
    input: Option<inputd::ProducerHandle>,
    input_failed: bool,
    mice: BTreeMap<Peer, Mouse>,
    handles: HandleMap<Handle>,
    catalog: Catalog,
    pcm: VecDeque<i16>,
    playing: Option<Playing>,
    listening: Option<Listening>,
    devices: BTreeMap<Addr, Known>,
    firmware: String,
    broken: Option<String>,
    timer: libredox::Fd,
    armed: Option<Instant>,
    epoch: Instant,
}

fn arm_in(timer: &libredox::Fd, lasting: Duration) -> std::result::Result<(), BoxError> {
    let mut at = TimeSpec::default();
    timer.read(&mut at)?;
    let nanos = u128::try_from(at.tv_nsec).unwrap_or(0) + lasting.as_nanos();
    at.tv_sec += i64::try_from(nanos / NANOS_IN_SECOND).unwrap_or(i64::MAX);
    at.tv_nsec = i32::try_from(nanos % NANOS_IN_SECOND).unwrap_or(0);
    timer.write(&at)?;
    Ok(())
}

fn button_key(button: Button) -> &'static str {
    match button {
        Button::Play => "redox-button-play",
        Button::Pause => "redox-button-pause",
        Button::Stop => "redox-button-stop",
        Button::Next => "redox-button-next",
        Button::Previous => "redox-button-previous",
        Button::VolumeUp => "redox-button-louder",
        Button::VolumeDown => "redox-button-quieter",
        Button::Mute => "redox-button-mute",
        Button::Other(_) => "redox-button-other",
    }
}

impl Bluetooth {
    fn say(&self, message: Msg) {
        say(&self.catalog, &message);
    }

    fn flush(&mut self) -> std::result::Result<(), BoxError> {
        loop {
            let (outs, notices) = self.host.take();
            if outs.is_empty() && notices.is_empty() {
                return Ok(());
            }
            for out in outs {
                match out {
                    Out::Command(packet) => self.control.command(&packet).map_err(|e| Fail::new("redox-usb-failed").arg("step", "command").arg("detail", e))?,
                    Out::Acl(packet) => mtkbt_redox::send_acl(&mut self.acl_out, &packet)?,
                }
            }
            for notice in notices {
                self.notice(notice)?;
            }
        }
    }

    fn notice(&mut self, notice: Notice) -> std::result::Result<(), BoxError> {
        match notice {
            Notice::Ready { addr, version } => self.say(Msg::new("redox-ready").arg("addr", addr).arg("version", version.core())),
            Notice::InitFailed { opcode, status } => {
                let detail = format!("{:#06x}/{status:#04x}", opcode.0);
                self.say(Msg::new("redox-init-failed").arg("detail", &detail));
                self.broken = Some(detail);
            }
            Notice::HardwareError(code) => {
                self.say(Msg::new("redox-hardware-error").arg("code", format!("{code:#04x}")));
                self.broken = Some(format!("{code:#04x}"));
            }
            Notice::Found { addr, name, .. } => self.say(Msg::new("redox-found").arg("addr", addr).arg("name", name.unwrap_or_default())),
            Notice::SearchDone => self.say(Msg::new("redox-search-done")),
            Notice::Connected(addr) => {
                self.devices.entry(addr).or_default();
                self.say(Msg::new("redox-connected").arg("addr", addr));
            }
            Notice::ConnectFailed { addr, status } => self.say(Msg::new("redox-connect-failed").arg("addr", addr).arg("status", format!("{status:#04x}"))),
            Notice::Disconnected { addr, reason } => {
                self.devices.remove(&addr);
                if self.playing.as_ref().is_some_and(|playing| playing.addr == addr) {
                    self.playing = None;
                    self.pcm.clear();
                }
                self.say(Msg::new("redox-disconnected").arg("addr", addr).arg("reason", format!("{reason:#04x}")));
            }
            Notice::Secured(addr) => self.say(Msg::new("redox-secured").arg("addr", addr)),
            Notice::ConfirmPairing { addr, number, just_works } => {
                let message = if just_works {
                    Msg::new("redox-confirm-plain").arg("addr", addr)
                } else {
                    Msg::new("redox-confirm-number").arg("addr", addr).arg("number", format!("{number:06}"))
                };
                self.say(message);
            }
            Notice::Paired { addr, key, .. } => {
                if let Err(e) = self.keys.put(addr, key) {
                    self.say(Msg::new("redox-keys-failed").arg("detail", e));
                }
                self.say(Msg::new("redox-paired").arg("addr", addr));
            }
            Notice::PairingFailed { addr, status } => self.say(Msg::new("redox-pairing-failed").arg("addr", addr).arg("status", format!("{status:#04x}"))),
            Notice::Forgotten(addr) => {
                if let Err(e) = self.keys.remove(addr) {
                    self.say(Msg::new("redox-keys-failed").arg("detail", e));
                }
                self.say(Msg::new("redox-forgotten").arg("addr", addr));
            }
            Notice::AudioReady { addr, config, sink } => {
                let message = Msg::new(if sink { "redox-audio-ready-in" } else { "redox-audio-ready" })
                    .arg("addr", addr)
                    .arg("codec", config.codec().name())
                    .num("rate", config.rate())
                    .num("kbps", config.kbps());
                self.devices.entry(addr).or_default().audio = Some((config, sink));
                self.say(message);
            }
            Notice::Streaming { addr, config } => {
                self.devices.entry(addr).or_default().streaming = true;
                self.playing = Some(Playing {
                    addr,
                    channels: config.channels(),
                    resampler: Resampler::new(MIXER_RATE, config.rate(), config.channels()),
                    started: Instant::now(),
                    sent: 0,
                });
                self.pcm.clear();
                self.arm()?;
                self.say(Msg::new("redox-streaming").arg("addr", addr).arg("codec", config.codec().name()).num("kbps", config.kbps()));
            }
            Notice::Receiving { addr, config } => {
                self.devices.entry(addr).or_default().streaming = true;
                match libredox::Fd::open("/scheme/audio", libredox::flag::O_WRONLY | libredox::flag::O_NONBLOCK | libredox::flag::O_CLOEXEC, 0) {
                    Ok(mixer) => {
                        self.listening = Some(Listening {
                            addr,
                            channels: config.channels(),
                            resampler: Resampler::new(config.rate(), MIXER_RATE, MIXER_CHANNELS),
                            mixer,
                            queue: VecDeque::new(),
                        });
                        self.say(Msg::new("redox-receiving").arg("addr", addr).arg("codec", config.codec().name()).num("rate", config.rate()));
                    }
                    Err(e) => self.say(Msg::new("redox-mixer-failed").arg("detail", e)),
                }
            }
            Notice::Received { addr, pcm } => self.heard(addr, &pcm),
            Notice::AudioBroken { addr, error } => self.say(Msg::new("redox-audio-broken").arg("addr", addr).arg("detail", format!("{error:?}"))),
            Notice::AudioStopped(addr) => {
                self.devices.entry(addr).or_default().streaming = false;
                if self.playing.as_ref().is_some_and(|playing| playing.addr == addr) {
                    self.playing = None;
                    self.pcm.clear();
                }
                if self.listening.as_ref().is_some_and(|listening| listening.addr == addr) {
                    self.listening = None;
                }
                self.say(Msg::new("redox-audio-stopped").arg("addr", addr));
            }
            Notice::AudioFailed { addr, error } => self.say(Msg::new("redox-audio-failed").arg("addr", addr).arg("error", format!("{error:#04x}"))),
            Notice::Volume { addr, percent } => {
                let known = self.devices.entry(addr).or_default();
                if known.volume != Some(percent) {
                    known.volume = Some(percent);
                    self.say(Msg::new("redox-volume").arg("addr", addr).num("percent", percent));
                }
            }
            Notice::Button { addr, button, pressed: true } => {
                self.say(Msg::new("redox-button").arg("addr", addr).arg("button", self.catalog.text(button_key(button))))
            }
            Notice::AbsoluteVolume { .. } | Notice::Button { .. } | Notice::Delay { .. } => {}
            Notice::Advertised { peer, name, appearance, rssi, .. } => {
                let kind = self.catalog.text(kind_key(appearance));
                self.say(Msg::new("redox-le-found").arg("addr", peer).arg("name", name.unwrap_or_default()).arg("kind", kind).num("rssi", i32::from(rssi)));
            }
            Notice::LeConnected(peer) => self.say(Msg::new("redox-le-connected").arg("addr", peer)),
            Notice::LeConnectFailed { peer, status } => self.say(Msg::new("redox-le-connect-failed").arg("addr", peer).arg("status", format!("{status:#04x}"))),
            Notice::LeDisconnected { peer, reason } => {
                if self.mice.remove(&peer).is_some_and(|mouse| mouse.buttons != 0) {
                    self.emit(vec![ButtonEvent { left: false, middle: false, right: false }.to_event()]);
                }
                self.say(Msg::new("redox-disconnected").arg("addr", peer).arg("reason", format!("{reason:#04x}")));
            }
            Notice::LeSecured(peer) => self.say(Msg::new("redox-secured").arg("addr", peer)),
            Notice::Bonded(bond) => {
                let identity = bond.identity;
                if let Err(e) = self.bonds.put(bond) {
                    self.say(Msg::new("redox-bonds-failed").arg("detail", e));
                }
                self.say(Msg::new("redox-le-bonded").arg("addr", identity));
            }
            Notice::LePairingFailed { peer, reason } => self.say(Msg::new("redox-pairing-failed").arg("addr", peer).arg("status", format!("{reason:#04x}"))),
            Notice::LeKeyMissing(peer) => self.say(Msg::new("redox-le-key-missing").arg("addr", peer)),
            Notice::HidReady(peer) => {
                self.mice.entry(peer).or_default();
                self.say(Msg::new("redox-mouse-ready").arg("addr", peer));
            }
            Notice::HidCache { identity, cache } => {
                if let Err(e) = self.bonds.remember_layout(identity, cache) {
                    self.say(Msg::new("redox-bonds-failed").arg("detail", e));
                }
            }
            Notice::Pointer { peer, pointer } => self.pointer(peer, pointer),
            Notice::Battery { peer, percent } => {
                let mouse = self.mice.entry(peer).or_default();
                if mouse.battery.replace(percent) != Some(percent) {
                    self.say(Msg::new("redox-battery").arg("addr", peer).num("percent", percent));
                }
            }
            Notice::NotAMouse(peer) => self.say(Msg::new("redox-not-a-mouse").arg("addr", peer)),
        }
        Ok(())
    }

    fn pointer(&mut self, peer: Peer, pointer: Pointer) {
        let mouse = self.mice.entry(peer).or_default();
        let pressed = mouse.buttons != pointer.buttons;
        mouse.buttons = pointer.buttons;
        let mut events = Vec::new();
        if pointer.dx != 0 || pointer.dy != 0 {
            events.push(MouseRelativeEvent { dx: pointer.dx, dy: pointer.dy }.to_event());
        }
        if pointer.wheel != 0 || pointer.pan != 0 {
            events.push(ScrollEvent { x: pointer.pan, y: pointer.wheel }.to_event());
        }
        if pressed {
            let held = |bit: u32| pointer.buttons & 1 << bit != 0;
            events.push(ButtonEvent { left: held(0), middle: held(2), right: held(1) }.to_event());
        }
        self.emit(events);
    }

    fn emit(&mut self, events: Vec<orbclient::Event>) {
        if events.is_empty() {
            return;
        }
        if self.input.is_none() {
            match inputd::ProducerHandle::new() {
                Ok(producer) => {
                    self.input = Some(producer);
                    self.input_failed = false;
                }
                Err(e) => {
                    if !self.input_failed {
                        self.say(Msg::new("redox-input-failed").arg("detail", e));
                    }
                    self.input_failed = true;
                    return;
                }
            }
        }
        let Some(producer) = self.input.as_mut() else { return };
        for event in events {
            if let Err(e) = producer.write_event(event) {
                self.say(Msg::new("redox-input-failed").arg("detail", e));
                self.input = None;
                return;
            }
        }
    }

    fn heard(&mut self, addr: Addr, pcm: &[i16]) {
        let Some(listening) = self.listening.as_mut().filter(|listening| listening.addr == addr) else { return };
        let mut stereo = Vec::new();
        listening.resampler.push(&to_stereo(pcm, listening.channels), &mut stereo);
        listening.queue.extend(stereo.iter().flat_map(|sample| sample.to_le_bytes()));
        let most = MIXER_RATE as usize * MIXER_CHANNELS * 2 * HEARD_MILLIS / 1000;
        if listening.queue.len() > most {
            let excess = (listening.queue.len() - most) / 4 * 4;
            listening.queue.drain(..excess);
        }
        self.feed_mixer();
    }

    fn feed_mixer(&mut self) {
        let Some(listening) = self.listening.as_mut() else { return };
        while !listening.queue.is_empty() {
            let (front, _) = listening.queue.as_slices();
            let piece = &front[..front.len() / 4 * 4];
            if piece.is_empty() {
                listening.queue.make_contiguous();
                continue;
            }
            match listening.mixer.write(piece) {
                Ok(0) | Err(_) => break,
                Ok(written) => {
                    listening.queue.drain(..written / 4 * 4);
                }
            }
        }
    }

    fn arm_within(&mut self, lasting: Duration) -> std::result::Result<(), BoxError> {
        let due = Instant::now() + lasting;
        if self.armed.is_none_or(|armed| due < armed) {
            arm_in(&self.timer, lasting)?;
            self.armed = Some(due);
        }
        Ok(())
    }

    fn arm(&mut self) -> std::result::Result<(), BoxError> {
        self.arm_within(TICK)
    }

    fn tick(&mut self) -> std::result::Result<(), BoxError> {
        self.armed = None;
        self.host.tick(u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX));
        self.feed_mixer();
        let Some(playing) = self.playing.as_mut() else {
            if self.listening.is_some() {
                self.arm()?;
            } else {
                self.arm_within(HEARTBEAT)?;
            }
            return self.flush();
        };
        let elapsed = playing.started.elapsed().as_micros();
        let due = (elapsed * u128::from(MIXER_RATE) / 1_000_000) as u64;
        let wanted = due.saturating_sub(playing.sent) as usize;
        let have = self.pcm.len() / MIXER_CHANNELS;
        let frames = wanted.min(have);
        let input: Vec<i16> = self.pcm.drain(..frames * MIXER_CHANNELS).collect();
        playing.sent = if have < wanted { due } else { playing.sent + frames as u64 };
        let shaped = if playing.channels == 1 { to_mono(&input) } else { input };
        let mut samples = Vec::new();
        playing.resampler.push(&shaped, &mut samples);
        let addr = playing.addr;
        if !samples.is_empty() {
            let dropped = self.host.audio(addr, &samples);
            if dropped > 0 {
                self.say(Msg::new("redox-late").num("packets", dropped));
            }
        }
        self.flush()?;
        if self.playing.is_some() || self.listening.is_some() { self.arm() } else { self.arm_within(HEARTBEAT) }
    }

    fn status(&self) -> Vec<u8> {
        let mut lines = Vec::new();
        let state = match (&self.broken, self.host.ready()) {
            (Some(detail), _) => Msg::new("redox-status-broken").arg("detail", detail),
            (None, true) => Msg::new("redox-status-ready").arg("addr", self.host.addr()).arg("version", self.host.version().core()),
            (None, false) => Msg::new("redox-status-starting"),
        };
        lines.push(self.catalog.render(&state));
        lines.push(self.catalog.render(&Msg::new("redox-status-firmware").arg("firmware", &self.firmware)));
        for (addr, known) in &self.devices {
            let audio = known.audio.as_ref().map_or_else(
                || self.catalog.text("redox-status-no-audio"),
                |(config, sink)| {
                    let key = if *sink { "redox-status-audio-in" } else { "redox-status-audio" };
                    self.catalog.render(&Msg::new(key).arg("codec", config.codec().name()).num("rate", config.rate()).num("kbps", config.kbps()))
                },
            );
            let volume = known.volume.map_or_else(String::new, |percent| self.catalog.render(&Msg::new("redox-status-volume").num("percent", percent)));
            let key = if known.streaming { "redox-status-device-playing" } else { "redox-status-device" };
            lines.push(self.catalog.render(&Msg::new(key).arg("addr", addr).arg("audio", audio).arg("volume", volume)));
        }
        for (peer, mouse) in &self.mice {
            let battery = mouse.battery.map_or_else(String::new, |percent| self.catalog.render(&Msg::new("redox-status-battery").num("percent", percent)));
            lines.push(self.catalog.render(&Msg::new("redox-status-mouse").arg("addr", peer).arg("battery", battery)));
        }
        let mut text = lines.join("\n");
        text.push('\n');
        text.into_bytes()
    }

    fn control(&mut self, text: &str) -> Result<()> {
        let mut words = text.split_whitespace();
        let verb = words.next().ok_or(Error::new(EINVAL))?;
        let peer = || text.split_whitespace().nth(1).and_then(|word| word.parse::<Peer>().ok()).ok_or(Error::new(EINVAL));
        let mut addr = || words.next().and_then(|word| word.parse::<Addr>().ok()).ok_or(Error::new(EINVAL));
        match verb {
            "le-search" => {
                let on = match text.split_whitespace().nth(1) {
                    Some("on") => true,
                    Some("off") => false,
                    _ => return Err(Error::new(EINVAL)),
                };
                self.host.le_search(on);
            }
            "le-connect" => self.host.connect_le(peer()?),
            "le-cancel" => self.host.cancel_le(),
            "le-disconnect" => self.host.disconnect_le(peer()?),
            "le-forget" => {
                let target = peer()?;
                self.host.forget_le(target);
                if let Err(e) = self.bonds.remove(target) {
                    self.say(Msg::new("redox-bonds-failed").arg("detail", e));
                }
            }
            "pair" => {
                let on = match text.split_whitespace().nth(1) {
                    Some("on") => true,
                    Some("off") => false,
                    _ => return Err(Error::new(EINVAL)),
                };
                self.host.pairable(on);
            }
            "search" => {
                let seconds = text
                    .split_whitespace()
                    .nth(1)
                    .map_or(Some(SEARCH_SECONDS), |word| word.parse().ok())
                    .filter(|seconds: &f32| (1.0..=60.0).contains(seconds))
                    .ok_or(Error::new(EINVAL))?;
                self.host.search(seconds);
            }
            "connect" => self.host.connect(addr()?),
            "disconnect" => self.host.disconnect(addr()?),
            "play" => self.host.play(addr()?),
            "pause" => self.host.pause(addr()?),
            "button" => {
                let target = addr()?;
                let button = match text.split_whitespace().nth(2) {
                    Some("play") => Button::Play,
                    Some("pause") => Button::Pause,
                    Some("stop") => Button::Stop,
                    Some("next") => Button::Next,
                    Some("previous") => Button::Previous,
                    _ => return Err(Error::new(EINVAL)),
                };
                self.host.press(target, button);
            }
            "volume" => {
                let target = addr()?;
                let percent =
                    text.split_whitespace().nth(2).and_then(|word| word.parse::<u8>().ok()).filter(|percent| *percent <= 100).ok_or(Error::new(EINVAL))?;
                self.host.set_volume(target, percent);
            }
            "confirm" => {
                let target = addr()?;
                let yes = match text.split_whitespace().nth(2) {
                    Some("yes") => true,
                    Some("no") => false,
                    _ => return Err(Error::new(EINVAL)),
                };
                self.host.confirm(target, yes);
            }
            "forget" => {
                let target = addr()?;
                self.host.forget(target);
                if let Err(e) = self.keys.remove(target) {
                    self.say(Msg::new("redox-keys-failed").arg("detail", e));
                }
            }
            _ => return Err(Error::new(EINVAL)),
        }
        Ok(())
    }

    fn after(&mut self) {
        if let Err(e) = self.flush() {
            self.say(as_msg(e.as_ref(), "redox-error"));
            self.broken = Some(String::from("usb"));
        }
    }
}

impl SchemeSync for Bluetooth {
    fn scheme_root(&mut self) -> Result<usize> {
        Ok(self.handles.insert(Handle::Root))
    }

    fn openat(&mut self, dirfd: usize, path: &str, _flags: usize, _fcntl_flags: u32, ctx: &CallerCtx) -> Result<OpenResult> {
        if ctx.uid != ROOT {
            return Err(Error::new(EACCES));
        }
        let handle = match (self.handles.get(dirfd)?, path.trim_matches('/')) {
            (Handle::Root, "status") => Handle::Status,
            (Handle::Root, "control") => Handle::Control,
            (Handle::Root, "audio") => Handle::Audio,
            (Handle::Root, _) => return Err(Error::new(ENOENT)),
            _ => return Err(Error::new(ENOTDIR)),
        };
        Ok(OpenResult::ThisScheme { number: self.handles.insert(handle), flags: NewFdFlags::POSITIONED })
    }

    fn read(&mut self, id: usize, buf: &mut [u8], offset: u64, _flags: u32, _ctx: &CallerCtx) -> Result<usize> {
        let text = match self.handles.get(id)? {
            Handle::Status => self.status(),
            _ => return Err(Error::new(EBADF)),
        };
        let from = usize::try_from(offset).ok().and_then(|offset| text.get(offset..)).unwrap_or(&[]);
        let count = from.len().min(buf.len());
        buf[..count].copy_from_slice(&from[..count]);
        Ok(count)
    }

    fn write(&mut self, id: usize, buf: &[u8], _offset: u64, _flags: u32, _ctx: &CallerCtx) -> Result<usize> {
        match self.handles.get(id)? {
            Handle::Control => {
                let text = std::str::from_utf8(buf).map_err(|_| Error::new(EINVAL))?;
                self.control(text)?;
                self.after();
                Ok(buf.len())
            }
            Handle::Audio => {
                if self.playing.is_none() {
                    return Err(Error::new(EINVAL));
                }
                let limit = MIXER_RATE as usize * MIXER_CHANNELS * BUFFERED_MILLIS as usize / 1000;
                if self.pcm.len() >= limit {
                    return Err(Error::new(EWOULDBLOCK));
                }
                let frame = 2 * MIXER_CHANNELS;
                let room = (limit - self.pcm.len()) * 2 / frame * frame;
                let count = (buf.len() / frame * frame).min(room);
                self.pcm.extend(buf[..count].as_chunks::<2>().0.iter().map(|pair| i16::from_le_bytes(*pair)));
                Ok(count)
            }
            _ => Err(Error::new(EBADF)),
        }
    }

    fn fpath(&mut self, _id: usize, buf: &mut [u8], _ctx: &CallerCtx) -> Result<usize> {
        FpathWriter::with(buf, SCHEME, |_| Ok(()))
    }

    fn on_close(&mut self, id: usize) {
        self.handles.remove(id);
    }
}

fn stage(stage: &Stage) -> Msg {
    match stage {
        Stage::Chip { chip, rom, .. } => Msg::new("redox-chip").arg("chip", format!("{chip:#06x}")).arg("rom", format!("{rom:#x}")),
        Stage::Firmware { name, built } => Msg::new("redox-firmware").arg("name", name).arg("built", built),
        Stage::Present(section) => Msg::new("redox-section-present").num("section", section),
        Stage::Loading { section, bytes, .. } => Msg::new("redox-section-loading").num("section", section).num("bytes", bytes),
        Stage::Loaded(section) => Msg::new("redox-section-loaded").num("section", section),
        Stage::EndpointReset(true) => Msg::new("redox-endpoint-reset"),
        Stage::EndpointReset(false) => Msg::new("redox-endpoint-reset-skipped"),
        Stage::On => Msg::new("redox-on"),
    }
}

fn run(catalog: &Catalog) -> std::result::Result<Infallible, BoxError> {
    let mut args = std::env::args().skip(1);
    let usage = || Fail::new("redox-usage");
    let controller = args.next().ok_or_else(usage)?;
    let port: PortId = args.next().and_then(|text| text.parse().ok()).ok_or_else(usage)?;
    let interface: u8 = match args.next() {
        Some(text) => text.parse().map_err(|_| usage())?,
        None => usb::HCI_INTERFACE,
    };
    if interface != usb::HCI_INTERFACE {
        std::process::exit(0);
    }
    let firmware_root = PathBuf::from(std::env::var("MTKBT_FIRMWARE").unwrap_or_else(|_| mtkbt_redox::FIRMWARE.into()));
    let keys = Keys::load(&PathBuf::from(std::env::var("MTKBT_KEYS").unwrap_or_else(|_| mtkbt_redox::KEYS.into())));
    let bonds = Bonds::load(&PathBuf::from(std::env::var("MTKBT_BONDS").unwrap_or_else(|_| mtkbt_redox::BONDS.into())));
    let Pipes { mut control, events, acl_in, acl_out } = mtkbt_redox::attach(&controller, port)?;
    let summary = setup::bring_up(&mut control, |name| mtkbt_redox::load_firmware(&firmware_root, name), &mut |step| say(catalog, &stage(step)))
        .map_err(|fault| Fail::new("redox-bring-up-failed").arg("detail", format!("{fault:?}")))?;
    let (sender, receiver) = mpsc::channel();
    let (mut wake, wake_writer) = std::io::pipe()?;
    {
        let (sender, wake_writer) = (sender.clone(), wake_writer.try_clone()?);
        std::thread::spawn(move || mtkbt_redox::read_forever(events, Kind::Event, usb::EVENTS_PACKET, sender, wake_writer));
    }
    std::thread::spawn(move || mtkbt_redox::read_forever(acl_in, Kind::Acl, 2 * usb::ACL_PACKET, sender, wake_writer));
    let mut host = Host::new(Settings::default());
    for (addr, key) in keys.known() {
        host.remember(*addr, *key);
    }
    for (bond, cache) in bonds.known() {
        host.remember_le(bond.clone(), cache.clone());
    }
    match mtkbt_redox::entropy() {
        Ok(seed) => host.seed(&seed),
        Err(e) => say(catalog, &Msg::new("redox-no-entropy").arg("path", mtkbt_redox::RANDOM).arg("detail", e)),
    }
    host.start();
    let clock = format!("/scheme/time/{}", libredox::flag::CLOCK_MONOTONIC);
    let timer = libredox::Fd::open(&clock, libredox::flag::O_NONBLOCK | libredox::flag::O_CLOEXEC, 0)?;
    let mut bluetooth = Bluetooth {
        host,
        control,
        acl_out,
        keys,
        bonds,
        input: None,
        input_failed: false,
        mice: BTreeMap::new(),
        handles: HandleMap::new(),
        catalog: mtkbt_redox::catalog(),
        pcm: VecDeque::new(),
        playing: None,
        listening: None,
        devices: BTreeMap::new(),
        firmware: format!("{} ({})", summary.firmware, summary.built),
        broken: None,
        timer,
        armed: None,
        epoch: Instant::now(),
    };
    bluetooth.flush()?;
    bluetooth.arm_within(HEARTBEAT)?;
    let mut ready = ReadinessBased::new(Box::new(Socket::nonblock()?), 16);
    register_sync_scheme(ready.socket(), SCHEME, &mut bluetooth)?;
    let queue = RawEventQueue::new()?;
    queue.subscribe(ready.socket().inner().raw(), ON_SCHEME, EventFlags::READ)?;
    queue.subscribe(wake.as_raw_fd() as usize, ON_WAKE, EventFlags::READ)?;
    queue.subscribe(bluetooth.timer.raw(), ON_TIMER, EventFlags::READ)?;
    say(catalog, &Msg::new("redox-started").arg("path", format!("/scheme/{SCHEME}")));
    for event in queue {
        match event?.user_data {
            ON_WAKE => {
                let mut bytes = [0u8; 256];
                let _ = wake.read(&mut bytes)?;
                while let Ok(arrived) = receiver.try_recv() {
                    match arrived {
                        Arrived::Event(packet) => bluetooth.host.event(&packet),
                        Arrived::Acl(packet) => bluetooth.host.acl(&packet),
                        Arrived::Gone(detail) => return Err(Fail::new("redox-reader-gone").arg("detail", detail).into()),
                    }
                }
                bluetooth.flush()?;
            }
            ON_TIMER => {
                let mut now = TimeSpec::default();
                bluetooth.timer.read(&mut now)?;
                bluetooth.tick()?;
                ready.poll_all_requests(&mut bluetooth)?;
                ready.write_responses()?;
            }
            ON_SCHEME => {
                ready.read_and_process_requests(&mut bluetooth)?;
                ready.write_responses()?;
            }
            _ => {}
        }
    }
    Err(Fail::new("redox-events-ended").into())
}

fn main() {
    let catalog = mtkbt_redox::catalog();
    let Err(e) = run(&catalog);
    say(&catalog, &as_msg(e.as_ref(), "redox-error"));
    std::process::exit(1)
}
