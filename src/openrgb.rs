//! OpenRGB: lighting for other makers' devices (Logitech G keyboards and mice such as the
//! G915 TKL, and many more).
//!
//! ArcheryCrate doesn't drive those devices itself. It talks to OpenRGB's "SDK server", a small
//! network protocol on 127.0.0.1:6742 that `openrgb --server` offers. Every packet starts with
//! a 16-byte header ("ORGB", device index, packet id, data size; little-endian). Strings are a
//! u16 length (including the closing NUL) followed by the bytes; colours are u32 0x00BBGGRR.
//! The device description layout depends on the protocol version both sides agreed on; this
//! client speaks up to version 4 (OpenRGB 0.9; newer servers answer older clients the old way).
//!
//! All of it runs on the "openrgb" thread ([`Worker`]); the window only reads [`State`].

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::ctl::{Msg, Outcome};

pub const PORT: u16 = 6742;
/// The newest protocol version this client understands.
const PROTOCOL: u32 = 4;
pub const FLATPAK_ID: &str = "org.openrgb.OpenRGB";
pub const UDEV_URL: &str = "https://openrgb.org/udev";
pub const HOME_URL: &str = "https://openrgb.org";
/// The install action's label (the window refreshes when an outcome with it arrives).
pub const INSTALL_LABEL: &str = "Install OpenRGB";

const PKT_CONTROLLER_COUNT: u32 = 0;
const PKT_CONTROLLER_DATA: u32 = 1;
const PKT_PROTOCOL_VERSION: u32 = 40;
const PKT_CLIENT_NAME: u32 = 50;
const PKT_DEVICE_LIST_UPDATED: u32 = 100;
const PKT_UPDATE_LEDS: u32 = 1050;
const PKT_UPDATE_MODE: u32 = 1101;

pub const FLAG_SPEED: u32 = 1 << 0;
pub const FLAG_DIR_LR: u32 = 1 << 1;
pub const FLAG_BRIGHTNESS: u32 = 1 << 4;
pub const FLAG_PER_LED_COLOR: u32 = 1 << 5;
pub const FLAG_MODE_COLOR: u32 = 1 << 6;
pub const COLORS_PER_LED: u32 = 1;
pub const COLORS_MODE_SPECIFIC: u32 = 2;

/// One lighting effect a device offers ("Static", "Breathing", "Direct", ...).
#[derive(Clone, Debug, Default)]
pub struct Mode {
    pub name: String,
    pub value: i32,
    pub flags: u32,
    pub speed_min: u32,
    pub speed_max: u32,
    pub brightness_min: u32,
    pub brightness_max: u32,
    pub colors_min: u32,
    pub colors_max: u32,
    pub speed: u32,
    pub brightness: u32,
    pub direction: u32,
    pub color_mode: u32,
    pub colors: Vec<[u8; 3]>,
}

impl Mode {
    pub fn has_speed(&self) -> bool {
        self.flags & FLAG_SPEED != 0 && self.speed_min != self.speed_max
    }
    pub fn has_brightness(&self) -> bool {
        self.flags & FLAG_BRIGHTNESS != 0 && self.brightness_min != self.brightness_max
    }
    pub fn has_direction(&self) -> bool {
        self.flags & FLAG_DIR_LR != 0
    }
    /// Takes one colour for the whole device (set directly, or as the effect's colour).
    pub fn uses_color(&self) -> bool {
        self.flags & (FLAG_PER_LED_COLOR | FLAG_MODE_COLOR) != 0
    }
    /// "Off" and similar: nothing to set.
    pub fn is_off(&self) -> bool {
        self.name.eq_ignore_ascii_case("off")
    }
    /// The name people see. OpenRGB's "Direct" is the colour sent from the computer.
    pub fn title(&self) -> String {
        if self.name.eq_ignore_ascii_case("direct") { "Direct (from PC)".into() } else { self.name.clone() }
    }
    fn pct_of(&self, v: u32, min: u32, max: u32) -> u8 {
        if min == max {
            return 100;
        }
        let (lo, hi) = (min.min(max) as f32, min.max(max) as f32);
        let mut p = (v as f32 - lo) / (hi - lo);
        if min > max {
            p = 1.0 - p;
        }
        (p.clamp(0.0, 1.0) * 100.0).round() as u8
    }
    fn from_pct(pct: u8, min: u32, max: u32) -> u32 {
        let p = pct.min(100) as f32 / 100.0;
        (min as f32 + (max as f32 - min as f32) * p).round() as u32
    }
    pub fn speed_pct(&self) -> u8 {
        self.pct_of(self.speed, self.speed_min, self.speed_max)
    }
    pub fn brightness_pct(&self) -> u8 {
        self.pct_of(self.brightness, self.brightness_min, self.brightness_max)
    }
}

/// A device OpenRGB found.
#[derive(Clone, Debug, Default)]
pub struct Device {
    /// Its position in OpenRGB's list (changes when devices come and go).
    pub index: u32,
    pub kind: i32,
    pub name: String,
    pub vendor: String,
    pub description: String,
    pub serial: String,
    pub location: String,
    pub modes: Vec<Mode>,
    pub active: usize,
    pub leds: usize,
    pub colors: Vec<[u8; 3]>,
    /// Each light's position left (0) to right (1).
    pub led_x: Vec<f32>,
    /// Each light's row, top (0) to bottom (1).
    pub led_y: Vec<f32>,
    /// Each light's name as OpenRGB calls it ("Key: A").
    pub led_names: Vec<String>,
}

impl Device {
    /// What remembered choices are filed under: stays the same across restarts.
    pub fn key(&self) -> String {
        let id = if !self.serial.trim().is_empty() { self.serial.trim() } else { self.location.trim() };
        format!("{} | {}", self.name, id)
    }

    pub fn kind_name(&self) -> &'static str {
        match self.kind {
            0 => "Motherboard",
            1 => "Memory",
            2 => "Graphics card",
            3 => "Cooler",
            4 => "LED strip",
            5 => "Keyboard",
            6 => "Mouse",
            7 => "Mouse mat",
            8 => "Headset",
            9 => "Headset stand",
            10 => "Gamepad",
            11 => "Light",
            12 => "Speaker",
            13 => "Virtual device",
            14 => "Storage",
            15 => "Case",
            16 => "Microphone",
            17 => "Accessory",
            18 => "Keypad",
            _ => "Device",
        }
    }

    /// The laptop's own keyboard or light bar (ASUS ROG/TUF Aura): ArcheryCrate already controls
    /// those through asusctl, so OpenRGB's view of them is left out.
    pub fn is_laptop_builtin(&self) -> bool {
        let vendor = self.vendor.to_lowercase();
        let desc = self.description.to_lowercase();
        // On the G14 OpenRGB 1.1 reports it as vendor "Asus", "ASUSTeK Computer Inc. N-KEY
        // Device" (under a made-up model name), on /dev/hidraw.
        (vendor.contains("asus") || desc.contains("asus"))
            && (desc.contains("n-key") || desc.contains("laptop") || desc.contains("aura core") || desc.contains("tuf"))
    }

    /// The G915 TKL ignores its own effects when OpenRGB sends them (OpenRGB 1.1 reports the
    /// new effect, but the keys stay as they were), so ArcheryCrate draws them itself through
    /// "Direct": one colour after another, which the keyboard does follow.
    pub fn draws_effects_itself(&self) -> bool {
        self.name.to_uppercase().contains("G915") && self.mode("direct").is_some()
    }

    /// This choice is one ArcheryCrate draws on this device itself.
    pub fn draws(&self, c: &Choice) -> bool {
        self.draws_effects_itself() && effect_of(&c.mode).is_some()
    }

    pub fn is_keyboard(&self) -> bool {
        self.kind == 5 || self.name.to_lowercase().contains("keyboard")
    }

    pub fn mode(&self, name: &str) -> Option<(usize, &Mode)> {
        self.modes.iter().enumerate().find(|(_, m)| m.name.eq_ignore_ascii_case(name))
    }

    /// The device's current state as a choice (for a device without remembered choices).
    pub fn current_choice(&self) -> Choice {
        let m = self.modes.get(self.active);
        let color = m
            .and_then(|m| m.colors.first().copied())
            .or_else(|| self.colors.iter().copied().find(|c| *c != [0, 0, 0]))
            .unwrap_or([0, 200, 255]);
        Choice {
            mode: m.map(|m| m.name.clone()).unwrap_or_default(),
            color,
            brightness: m.filter(|m| m.has_brightness()).map(|m| m.brightness_pct()).unwrap_or(100),
            speed: m.filter(|m| m.has_speed()).map(|m| m.speed_pct()).unwrap_or(50),
            direction: m.map(|m| m.direction).unwrap_or(0),
        }
    }

    /// The best effect for "one colour that stays": Static, else Direct.
    pub fn steady_mode(&self) -> Option<&Mode> {
        ["static", "direct", "custom"]
            .iter()
            .find_map(|n| self.mode(n).map(|(_, m)| m))
            .or_else(|| self.modes.iter().find(|m| m.uses_color()))
    }
}

/// What the person picked for one device (remembered in settings.json).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Choice {
    /// The effect's name as OpenRGB calls it.
    pub mode: String,
    pub color: [u8; 3],
    /// 0–100 %.
    pub brightness: u8,
    /// 0–100 %.
    pub speed: u8,
    /// OpenRGB's direction number (0 left, 1 right).
    pub direction: u32,
}

impl Default for Choice {
    fn default() -> Self {
        Self { mode: "Static".into(), color: [0, 200, 255], brightness: 100, speed: 50, direction: 0 }
    }
}

// ---------------------------------------------------------------------------------------------
// Reading and writing the SDK's data.

struct Rd<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> Rd<'a> {
    fn new(b: &'a [u8]) -> Self {
        Self { b, p: 0 }
    }
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.b.get(self.p..self.p.checked_add(n)?)?;
        self.p += n;
        Some(s)
    }
    fn u16(&mut self) -> Option<u16> {
        self.take(2).map(|s| u16::from_le_bytes([s[0], s[1]]))
    }
    fn u32(&mut self) -> Option<u32> {
        self.take(4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn i32(&mut self) -> Option<i32> {
        self.u32().map(|v| v as i32)
    }
    fn string(&mut self) -> Option<String> {
        let n = self.u16()? as usize;
        let s = self.take(n)?;
        let s = s.split(|c| *c == 0).next().unwrap_or(s);
        Some(String::from_utf8_lossy(s).trim().to_string())
    }
    fn color(&mut self) -> Option<[u8; 3]> {
        let v = self.u32()?;
        Some([v as u8, (v >> 8) as u8, (v >> 16) as u8])
    }
    fn colors(&mut self) -> Option<Vec<[u8; 3]>> {
        let n = self.u16()? as usize;
        (0..n).map(|_| self.color()).collect()
    }
}

fn put_u16(b: &mut Vec<u8>, v: u16) {
    b.extend_from_slice(&v.to_le_bytes());
}
fn put_u32(b: &mut Vec<u8>, v: u32) {
    b.extend_from_slice(&v.to_le_bytes());
}
fn put_string(b: &mut Vec<u8>, s: &str) {
    put_u16(b, s.len() as u16 + 1);
    b.extend_from_slice(s.as_bytes());
    b.push(0);
}
fn put_color(b: &mut Vec<u8>, c: [u8; 3]) {
    put_u32(b, c[0] as u32 | (c[1] as u32) << 8 | (c[2] as u32) << 16);
}

fn read_mode(r: &mut Rd, proto: u32) -> Option<Mode> {
    let mut m = Mode { name: r.string()?, value: r.i32()?, flags: r.u32()?, ..Default::default() };
    m.speed_min = r.u32()?;
    m.speed_max = r.u32()?;
    if proto >= 3 {
        m.brightness_min = r.u32()?;
        m.brightness_max = r.u32()?;
    }
    m.colors_min = r.u32()?;
    m.colors_max = r.u32()?;
    m.speed = r.u32()?;
    if proto >= 3 {
        m.brightness = r.u32()?;
    }
    m.direction = r.u32()?;
    m.color_mode = r.u32()?;
    m.colors = r.colors()?;
    Some(m)
}

fn write_mode(b: &mut Vec<u8>, m: &Mode, proto: u32) {
    put_string(b, &m.name);
    put_u32(b, m.value as u32);
    put_u32(b, m.flags);
    put_u32(b, m.speed_min);
    put_u32(b, m.speed_max);
    if proto >= 3 {
        put_u32(b, m.brightness_min);
        put_u32(b, m.brightness_max);
    }
    put_u32(b, m.colors_min);
    put_u32(b, m.colors_max);
    put_u32(b, m.speed);
    if proto >= 3 {
        put_u32(b, m.brightness);
    }
    put_u32(b, m.direction);
    put_u32(b, m.color_mode);
    put_u16(b, m.colors.len() as u16);
    for c in &m.colors {
        put_color(b, *c);
    }
}

/// A device description (the answer to "controller data").
fn parse_device(data: &[u8], proto: u32, index: u32) -> Option<Device> {
    let mut r = Rd::new(data);
    let _size = r.u32()?;
    let mut d = Device { index, kind: r.i32()?, name: r.string()?, ..Default::default() };
    if proto >= 1 {
        d.vendor = r.string()?;
    }
    d.description = r.string()?;
    let _version = r.string()?;
    d.serial = r.string()?;
    d.location = r.string()?;
    let n_modes = r.u16()? as usize;
    d.active = r.i32()?.max(0) as usize;
    for _ in 0..n_modes {
        d.modes.push(read_mode(&mut r, proto)?);
    }
    // Zones: where each light sits left to right (from a zone's key matrix, else in order),
    // for effects ArcheryCrate draws itself.
    let n_zones = r.u16()?;
    let mut led_x: Vec<f32> = Vec::new();
    let mut led_y: Vec<f32> = Vec::new();
    for _ in 0..n_zones {
        r.string()?;
        r.i32()?;
        r.u32()?;
        r.u32()?;
        let count = r.u32()? as usize;
        let start = led_x.len();
        let spread = |i: usize| if count > 1 { i as f32 / (count - 1) as f32 } else { 0.5 };
        led_x.extend((0..count).map(spread));
        let matrix = r.u16()? as usize;
        let m = r.take(matrix)?;
        if matrix >= 8 {
            let mut mr = Rd::new(m);
            let (h, w) = (mr.u32()? as usize, mr.u32()? as usize);
            for row in 0..h {
                for col in 0..w {
                    let Some(v) = mr.u32() else { break };
                    let v = v as usize;
                    if v < count && w > 1 {
                        led_x[start + v] = col as f32 / (w - 1) as f32;
                        led_y.resize(led_x.len(), 0.5);
                        led_y[start + v] = if h > 1 { row as f32 / (h - 1) as f32 } else { 0.5 };
                    }
                }
                let _ = row;
            }
        }
        if proto >= 4 {
            let segments = r.u16()?;
            for _ in 0..segments {
                r.string()?;
                r.i32()?;
                r.u32()?;
                r.u32()?;
            }
        }
    }
    let n_leds = r.u16()? as usize;
    for _ in 0..n_leds {
        d.led_names.push(r.string()?);
        r.u32()?;
    }
    d.leds = n_leds;
    d.colors = r.colors().unwrap_or_default();
    if d.leds == 0 {
        d.leds = d.colors.len();
    }
    led_x.resize(d.leds, 0.5);
    d.led_x = led_x;
    led_y.resize(d.leds, 0.5);
    d.led_y = led_y;
    Some(d)
}

// ---------------------------------------------------------------------------------------------
// The connection.

pub struct Client {
    s: TcpStream,
    proto: u32,
    /// OpenRGB said its device list changed (a device came or went).
    pub list_changed: bool,
}

impl Client {
    pub fn connect() -> Result<Self, String> {
        let addr = SocketAddr::from(([127, 0, 0, 1], PORT));
        let s = TcpStream::connect_timeout(&addr, Duration::from_millis(400)).map_err(|e| e.to_string())?;
        let _ = s.set_nodelay(true);
        let _ = s.set_write_timeout(Some(Duration::from_secs(3)));
        let mut c = Self { s, proto: 0, list_changed: false };
        // Servers from before protocol 1 never answer this question; they speak version 0.
        let _ = c.s.set_read_timeout(Some(Duration::from_millis(1500)));
        c.send(0, PKT_PROTOCOL_VERSION, &PROTOCOL.to_le_bytes())?;
        if let Ok(d) = c.recv(PKT_PROTOCOL_VERSION) {
            let server = Rd::new(&d).u32().unwrap_or(0);
            c.proto = server.min(PROTOCOL);
        }
        let _ = c.s.set_read_timeout(Some(Duration::from_secs(5)));
        let mut name = b"ArcheryCrate".to_vec();
        name.push(0);
        c.send(0, PKT_CLIENT_NAME, &name)?;
        Ok(c)
    }

    fn send(&mut self, dev: u32, id: u32, data: &[u8]) -> Result<(), String> {
        let mut b = Vec::with_capacity(16 + data.len());
        b.extend_from_slice(b"ORGB");
        put_u32(&mut b, dev);
        put_u32(&mut b, id);
        put_u32(&mut b, data.len() as u32);
        b.extend_from_slice(data);
        self.s.write_all(&b).map_err(|e| e.to_string())
    }

    /// The next answer with this packet id (notices in between are noted and skipped).
    fn recv(&mut self, want: u32) -> Result<Vec<u8>, String> {
        for _ in 0..64 {
            let mut h = [0u8; 16];
            self.s.read_exact(&mut h).map_err(|e| e.to_string())?;
            if &h[0..4] != b"ORGB" {
                return Err("OpenRGB sent something unexpected".into());
            }
            let id = u32::from_le_bytes([h[8], h[9], h[10], h[11]]);
            let size = u32::from_le_bytes([h[12], h[13], h[14], h[15]]) as usize;
            if size > 64 << 20 {
                return Err("OpenRGB sent an oversized answer".into());
            }
            let mut data = vec![0u8; size];
            self.s.read_exact(&mut data).map_err(|e| e.to_string())?;
            if id == want {
                return Ok(data);
            }
            if id == PKT_DEVICE_LIST_UPDATED {
                self.list_changed = true;
            }
        }
        Err("no answer from OpenRGB".into())
    }

    pub fn count(&mut self) -> Result<u32, String> {
        self.send(0, PKT_CONTROLLER_COUNT, &[])?;
        let d = self.recv(PKT_CONTROLLER_COUNT)?;
        Rd::new(&d).u32().ok_or_else(|| "short answer".into())
    }

    pub fn device(&mut self, i: u32) -> Result<Device, String> {
        let ask: Vec<u8> = if self.proto > 0 { self.proto.to_le_bytes().to_vec() } else { vec![] };
        self.send(i, PKT_CONTROLLER_DATA, &ask)?;
        let d = self.recv(PKT_CONTROLLER_DATA)?;
        parse_device(&d, self.proto, i).ok_or_else(|| format!("couldn't read device {i}'s description"))
    }

    pub fn devices(&mut self) -> Result<Vec<Device>, String> {
        self.list_changed = false;
        let n = self.count()?;
        let mut out = Vec::new();
        for i in 0..n {
            match self.device(i) {
                // The laptop's own keyboard is ArcheryCrate's Lighting page above (asusctl).
                Ok(d) if d.is_laptop_builtin() => {}
                Ok(d) => out.push(d),
                Err(e) => eprintln!("openrgb: {e}"),
            }
        }
        Ok(out)
    }

    fn update_mode(&mut self, dev: u32, index: usize, m: &Mode) -> Result<(), String> {
        let mut body = Vec::new();
        put_u32(&mut body, index as u32);
        write_mode(&mut body, m, self.proto);
        let mut b = Vec::new();
        put_u32(&mut b, body.len() as u32 + 4);
        b.extend_from_slice(&body);
        self.send(dev, PKT_UPDATE_MODE, &b)
    }

    fn update_leds(&mut self, dev: u32, colors: &[[u8; 3]]) -> Result<(), String> {
        let mut body = Vec::new();
        put_u16(&mut body, colors.len() as u16);
        for c in colors {
            put_color(&mut body, *c);
        }
        let mut b = Vec::new();
        put_u32(&mut b, body.len() as u32 + 4);
        b.extend_from_slice(&body);
        self.send(dev, PKT_UPDATE_LEDS, &b)
    }

    /// Put a choice on a device. Returns a short description of what was sent.
    pub fn apply(&mut self, d: &Device, c: &Choice) -> Result<String, String> {
        if d.draws(c) {
            // "Direct" now; the animator (`spawn_animator`) keeps it going.
            let (index, m) = d.mode("direct").ok_or("no Direct effect")?;
            let m = m.clone();
            self.update_mode(d.index, index, &m)?;
            self.update_leds(d.index, &effect_frame(d, c, now_secs()))?;
            self.count()?;
            return Ok(format!("{} (drawn by ArcheryCrate)", c.mode));
        }
        let (index, m) = d.mode(&c.mode).ok_or_else(|| format!("{} has no \"{}\" effect", d.name, c.mode))?;
        let mut m = m.clone();
        let hw_brightness = m.has_brightness();
        if hw_brightness {
            m.brightness = Mode::from_pct(c.brightness, m.brightness_min, m.brightness_max);
        }
        if m.has_speed() {
            m.speed = Mode::from_pct(c.speed, m.speed_min, m.speed_max);
        }
        if m.has_direction() {
            m.direction = c.direction.min(1);
        }
        // Without its own brightness control the device gets a darker colour instead.
        let color = if hw_brightness {
            c.color
        } else {
            let k = c.brightness.min(100) as f32 / 100.0;
            c.color.map(|v| (v as f32 * k).round() as u8)
        };
        let per_led = m.color_mode == COLORS_PER_LED || (m.flags & FLAG_PER_LED_COLOR != 0 && m.flags & FLAG_MODE_COLOR == 0);
        if !per_led && m.flags & FLAG_MODE_COLOR != 0 {
            let n = (m.colors.len() as u32).max(m.colors_min).max(1).min(m.colors_max.max(1)) as usize;
            m.colors = vec![color; n];
            m.color_mode = COLORS_MODE_SPECIFIC;
        }
        self.update_mode(d.index, index, &m)?;
        // A wave picture already on its way may land just after the new effect and cover it
        // on the keyboard: send the effect once more after it.
        if d.draws_effects_itself() {
            self.count()?;
            std::thread::sleep(Duration::from_millis(250));
            self.update_mode(d.index, index, &m)?;
        }
        if per_led && d.leds > 0 {
            m.color_mode = COLORS_PER_LED;
            self.update_leds(d.index, &vec![color; d.leds])?;
        }
        // Answers nothing; a count round-trip makes sure the server took it before we report.
        self.count()?;
        let mut what = m.title();
        if m.uses_color() {
            what.push_str(&format!(", #{:02X}{:02X}{:02X}", c.color[0], c.color[1], c.color[2]));
        }
        Ok(what)
    }
}

// ---------------------------------------------------------------------------------------------
// Effects ArcheryCrate draws itself.

pub fn is_wave(mode: &str) -> bool {
    mode.to_lowercase().contains("wave")
}

/// The effects ArcheryCrate can draw itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    Static,
    Off,
    Breathing,
    Cycle,
    Wave,
    /// Keys light up as they're pressed and a ring spreads out from each one.
    Ripple,
}

pub fn effect_of(mode: &str) -> Option<Effect> {
    let m = mode.to_lowercase();
    if m.contains("reactive") || m.contains("ripple") {
        Some(Effect::Ripple)
    } else if m.contains("wave") {
        Some(Effect::Wave)
    } else if m.contains("breath") {
        Some(Effect::Breathing)
    } else if m.contains("cycle") || m.contains("spectrum") {
        Some(Effect::Cycle)
    } else if m == "static" {
        Some(Effect::Static)
    } else if m == "off" {
        Some(Effect::Off)
    } else {
        None
    }
}

/// One picture of any effect ArcheryCrate draws itself.
pub fn effect_frame(d: &Device, c: &Choice, t: f64) -> Vec<[u8; 3]> {
    let v = c.brightness.min(100) as f32 / 100.0;
    let one = |rgb: [u8; 3], k: f32| vec![rgb.map(|x| (x as f32 * k).round() as u8); d.leds];
    match effect_of(&c.mode) {
        Some(Effect::Wave) => wave_frame(d, c, t),
        Some(Effect::Off) => vec![[0, 0, 0]; d.leds],
        Some(Effect::Ripple) => ripple_frame(d, c),
        Some(Effect::Breathing) => {
            // One breath: 8 s at 0 % speed, 0.8 s at 100 %. 40 brightness levels.
            let period = 8.0 * (0.1f64).powf(c.speed.min(100) as f64 / 100.0);
            let k = (0.5 - 0.5 * (std::f64::consts::TAU * (t / period).fract()).cos()) as f32;
            one(c.color, (k * k * 40.0).round() / 40.0 * v)
        }
        Some(Effect::Cycle) => {
            // Once round the rainbow: 40 s at 0 %, 1.5 s at 100 %.
            let period = 40.0 * (1.5f64 / 40.0).powf(c.speed.min(100) as f64 / 100.0);
            let h = ((t / period).fract() as f32 * 180.0).round() / 180.0;
            vec![hsv_rgb(h, v.max(0.05)); d.leds]
        }
        _ => one(c.color, v),
    }
}

/// Seconds on the wall clock: every process drawing the wave (window and tray) agrees on it.
fn now_secs() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn hsv_rgb(h: f32, v: f32) -> [u8; 3] {
    let h = h.rem_euclid(1.0) * 6.0;
    let x = 1.0 - (h % 2.0 - 1.0).abs();
    let (r, g, b) = match h as u32 {
        0 => (1.0, x, 0.0),
        1 => (x, 1.0, 0.0),
        2 => (0.0, 1.0, x),
        3 => (0.0, x, 1.0),
        4 => (x, 0.0, 1.0),
        _ => (1.0, 0.0, x),
    };
    [r, g, b].map(|c: f32| (c * v * 255.0).round() as u8)
}

/// How long one full rainbow takes to cross the device: 0 % = 30 s, 50 % ≈ 6.7 s, 100 % = 1.5 s.
pub fn wave_period(speed: u8) -> f64 {
    30.0 * (1.5f64 / 30.0).powf(speed.min(100) as f64 / 100.0)
}

/// One picture of the rainbow wave: a full rainbow across the device, moving left or right.
/// Hues come in 5° steps (72 per rainbow), fine enough that each key fades from colour to
/// colour; keys in the same column share a colour, so a picture holds only about 20 distinct
/// colours, which keeps it small enough for a wireless link.
pub fn wave_frame(d: &Device, c: &Choice, t: f64) -> Vec<[u8; 3]> {
    const STEPS: f32 = 72.0;
    let phase = (t / wave_period(c.speed)).fract() as f32;
    // Direction 1 = "Right": colours travel to the right.
    let shift = if c.direction == 1 { -phase } else { phase };
    let v = c.brightness.clamp(5, 100) as f32 / 100.0;
    (0..d.leds)
        .map(|i| {
            let h = (d.led_x.get(i).copied().unwrap_or(0.5) + shift).rem_euclid(1.0);
            hsv_rgb((h * STEPS).round() / STEPS, v)
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Key presses, for the ripple effect.
//
// The keyboard's own reactive effect doesn't start through OpenRGB, and OpenRGB doesn't say
// which keys are pressed, so ArcheryCrate reads that from the keyboard's HID interface
// (the hidraw device named "...G915...", which OpenRGB's device rules already open to the
// person logged in). Only while a ripple is picked; presses are kept for 3 s, never saved.

static PRESSES: Mutex<Vec<(u16, Instant)>> = Mutex::new(Vec::new());
static KEYS_WANTED: Mutex<Option<Instant>> = Mutex::new(None);
static KEYS_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// OpenRGB's light name for a HID keyboard usage.
fn key_name(usage: u16) -> Option<String> {
    let n = |s: &str| Some(format!("Key: {s}"));
    match usage {
        4..=29 => n(&((b'A' + (usage - 4) as u8) as char).to_string()),
        30..=38 => n(&(usage - 29).to_string()),
        39 => n("0"),
        58..=69 => n(&format!("F{}", usage - 57)),
        _ => n(match usage {
            40 => "Enter",
            41 => "Escape",
            42 => "Backspace",
            43 => "Tab",
            44 => "Space",
            45 => "-",
            46 => "=",
            47 => "[",
            48 => "]",
            49 => "\\ (ANSI)",
            50 => "#",
            51 => ";",
            52 => "'",
            53 => "`",
            54 => ",",
            55 => ".",
            56 => "/",
            57 => "Caps Lock",
            70 => "Print Screen",
            71 => "Scroll Lock",
            72 => "Pause/Break",
            73 => "Insert",
            74 => "Home",
            75 => "Page Up",
            76 => "Delete",
            77 => "End",
            78 => "Page Down",
            79 => "Right Arrow",
            80 => "Left Arrow",
            81 => "Down Arrow",
            82 => "Up Arrow",
            100 => "\\ (ISO)",
            101 => "Menu",
            0xE0 => "Left Control",
            0xE1 => "Left Shift",
            0xE2 => "Left Alt",
            0xE3 => "Left Windows",
            0xE4 => "Right Control",
            0xE5 => "Right Shift",
            0xE6 => "Right Alt",
            0xE7 => "Right Windows",
            _ => return None,
        }),
    }
}

/// The keyboard's HID interface that carries its key reports.
fn find_key_device() -> Option<std::path::PathBuf> {
    for e in std::fs::read_dir("/sys/class/hidraw").ok()?.flatten() {
        let uevent = std::fs::read_to_string(e.path().join("device/uevent")).unwrap_or_default();
        let named = uevent.lines().any(|l| l.starts_with("HID_NAME=") && l.to_uppercase().contains("G915"));
        if !named {
            continue;
        }
        // Report 1 must be a keyboard (usage page 1, usage 6): 05 01 09 06.
        let desc = std::fs::read(e.path().join("device/report_descriptor")).unwrap_or_default();
        if desc.starts_with(&[0x05, 0x01, 0x09, 0x06]) {
            return Some(std::path::Path::new("/dev").join(e.file_name()));
        }
    }
    None
}

/// The keys held down in one key report (report 1: modifiers, then one bit per key from
/// usage 4 up).
fn keys_in_report(r: &[u8]) -> Vec<u16> {
    let mut out = Vec::new();
    if r.first() != Some(&1) || r.len() < 16 {
        return out;
    }
    for b in 0..8u16 {
        if r[1] & (1 << b) != 0 {
            out.push(0xE0 + b);
        }
    }
    for (i, byte) in r[2..16].iter().enumerate() {
        for b in 0..8 {
            if byte & (1 << b) != 0 {
                out.push(4 + (i * 8 + b) as u16);
            }
        }
    }
    out
}

/// Starts reading key presses (if it isn't already), for as long as ripples are wanted.
fn want_key_presses() {
    *KEYS_WANTED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    if KEYS_RUNNING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let spawned = std::thread::Builder::new().name("openrgb-keys".into()).spawn(|| {
        let wanted = || {
            KEYS_WANTED
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some_and(|t| t.elapsed() < Duration::from_secs(3))
        };
        while wanted() {
            let Some(path) = find_key_device() else {
                std::thread::sleep(Duration::from_secs(2));
                continue;
            };
            let Ok(mut f) = std::fs::File::open(&path) else {
                std::thread::sleep(Duration::from_secs(2));
                continue;
            };
            let mut held: Vec<u16> = Vec::new();
            let mut buf = [0u8; 64];
            // A read waits for the next report; the keyboard sends one per press and release.
            while let Ok(n) = f.read(&mut buf) {
                if n == 0 {
                    break;
                }
                if buf[0] == 1 {
                    let now = keys_in_report(&buf[..n]);
                    let mut p = PRESSES.lock().unwrap_or_else(|e| e.into_inner());
                    p.retain(|(_, t)| t.elapsed() < Duration::from_secs(3));
                    for k in now.iter().filter(|k| !held.contains(k)) {
                        p.push((*k, Instant::now()));
                    }
                    held = now;
                }
                if !wanted() {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        PRESSES.lock().unwrap_or_else(|e| e.into_inner()).retain(|_| false);
        KEYS_RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
    });
    if spawned.is_err() {
        KEYS_RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// One picture of the ripple: dark keys; a pressed key flashes in the colour and a ring of
/// it spreads across the keyboard. Speed 0 % spreads at half a keyboard a second, 100 % at
/// three keyboards a second.
fn ripple_frame(d: &Device, c: &Choice) -> Vec<[u8; 3]> {
    want_key_presses();
    let presses: Vec<(u16, Instant)> = PRESSES.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let rate = 0.5 * 6.0f32.powf(c.speed.min(100) as f32 / 100.0);
    let v = c.brightness.min(100) as f32 / 100.0;
    // Rows are closer together than the keyboard is wide.
    const ROW: f32 = 0.33;
    let origins: Vec<(f32, f32, f32)> = presses
        .iter()
        .filter_map(|(k, t)| {
            let name = key_name(*k)?;
            let i = d.led_names.iter().position(|n| *n == name)?;
            Some((d.led_x.get(i).copied()?, d.led_y.get(i).copied().unwrap_or(0.5) * ROW, t.elapsed().as_secs_f32()))
        })
        .collect();
    (0..d.leds)
        .map(|i| {
            let (x, y) = (d.led_x.get(i).copied().unwrap_or(0.5), d.led_y.get(i).copied().unwrap_or(0.5) * ROW);
            let mut k: f32 = 0.0;
            for (ox, oy, age) in &origins {
                let dist = ((x - ox).powi(2) + (y - oy).powi(2)).sqrt();
                let radius = age * rate;
                let life = (1.0 - radius / 1.2).max(0.0);
                // The ring, about a key wide, fading as it spreads.
                let ring = (1.0 - (dist - radius).abs() / 0.07).max(0.0) * life;
                // The pressed key itself, fading over half a second.
                let key = if dist < 0.02 { (1.0 - age / 0.5).max(0.0) } else { 0.0 };
                k = k.max(ring).max(key);
            }
            let k = (k * 8.0).round() / 8.0 * v;
            c.color.map(|x| (x as f32 * k).round() as u8)
        })
        .collect()
}

/// Accounts other than this one that are running ArcheryCrate right now (from the process
/// list). Their copy shares OpenRGB with this one; an older copy draws its own wave, and two
/// waves on one keyboard flash and fight. Looked up at most every few seconds.
pub fn other_accounts_running() -> Vec<String> {
    static CACHE: Mutex<Option<(Instant, Vec<String>)>> = Mutex::new(None);
    let mut g = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((t, v)) = g.as_ref() {
        if t.elapsed() < Duration::from_secs(5) {
            return v.clone();
        }
    }
    let v = scan_other_accounts();
    *g = Some((Instant::now(), v.clone()));
    v
}

fn scan_other_accounts() -> Vec<String> {
    use std::os::unix::fs::MetadataExt;
    let me = std::fs::metadata("/proc/self").map(|m| m.uid()).unwrap_or(u32::MAX);
    let mut uids: Vec<u32> = Vec::new();
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let p = e.path();
        if !p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit())) {
            continue;
        }
        let comm = std::fs::read_to_string(p.join("comm")).unwrap_or_default();
        if comm.trim() != "archerycrate" {
            continue;
        }
        if let Ok(m) = std::fs::metadata(&p) {
            if m.uid() != me && !uids.contains(&m.uid()) {
                uids.push(m.uid());
            }
        }
    }
    let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    uids.iter()
        .map(|u| {
            passwd
                .lines()
                .find_map(|l| {
                    let f: Vec<&str> = l.split(':').collect();
                    (f.len() > 2 && f[2] == u.to_string()).then(|| f[0].to_string())
                })
                .unwrap_or_else(|| format!("user {u}"))
        })
        .collect()
}

/// Every ArcheryCrate on this computer, in every user account, shares one OpenRGB server, so
/// only one of them may draw waves: the one that holds this local port. The system frees it
/// when that program ends, and another one takes over. The others send it each choice the
/// person makes (one JSON line per choice), so the newest choice from any account is drawn.
const WAVE_PORT: u16 = 6745;

#[derive(Serialize, Deserialize)]
struct WaveNote {
    key: String,
    choice: Choice,
}

fn tell_drawer(notes: &[WaveNote]) {
    let addr = SocketAddr::from(([127, 0, 0, 1], WAVE_PORT));
    if let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_millis(300)) {
        let _ = s.set_write_timeout(Some(Duration::from_millis(500)));
        for n in notes {
            if let Ok(mut line) = serde_json::to_string(n) {
                line.push('\n');
                let _ = s.write_all(line.as_bytes());
            }
        }
    }
}

/// Choices other ArcheryCrates sent to the drawer.
fn read_notes(l: &std::net::TcpListener) -> Vec<WaveNote> {
    use std::io::BufRead;
    let mut out = Vec::new();
    while let Ok((s, _)) = l.accept() {
        let _ = s.set_nonblocking(false);
        let _ = s.set_read_timeout(Some(Duration::from_millis(300)));
        for line in std::io::BufReader::new(s).lines().take(64) {
            let Ok(line) = line else { break };
            if let Ok(n) = serde_json::from_str::<WaveNote>(&line) {
                out.push(n);
            }
        }
    }
    out
}

/// Keeps ArcheryCrate-drawn waves moving (about 15 pictures a second) on devices whose newest
/// choice is a wave, while OpenRGB has them in Direct. Reads the saved settings, so it runs in
/// both the window and the tray process; only the holder of `WAVE_PORT` draws.
pub fn spawn_animator() {
    std::thread::Builder::new()
        .name("openrgb-wave".into())
        .spawn(move || {
            let mut client: Option<Client> = None;
            let mut lock: Option<std::net::TcpListener> = None;
            // The newest choice per device (from these settings or another ArcheryCrate).
            let mut latest: std::collections::BTreeMap<String, Choice> = Default::default();
            // This account's choices as last seen (a change is a new choice to pass on).
            let mut own: std::collections::BTreeMap<String, Choice> = Default::default();
            let mut loaded: Option<Instant> = None;
            let mut on = false;
            let mut list: Vec<Device> = Vec::new();
            let mut listed: Option<Instant> = None;
            let mut sent: std::collections::HashMap<u32, (Vec<[u8; 3]>, Instant)> = Default::default();
            loop {
                if loaded.is_none_or(|t| t.elapsed() > Duration::from_millis(400)) {
                    let settings = crate::settings::Settings::load();
                    on = settings.openrgb;
                    let changed: Vec<WaveNote> = settings
                        .openrgb_devices
                        .iter()
                        .filter(|(k, c)| own.get(*k) != Some(*c))
                        .map(|(k, c)| WaveNote { key: k.clone(), choice: c.clone() })
                        .collect();
                    own = settings.openrgb_devices;
                    if !changed.is_empty() {
                        if lock.is_none() {
                            tell_drawer(&changed);
                        }
                        for n in changed {
                            latest.insert(n.key, n.choice);
                        }
                    }
                    loaded = Some(Instant::now());
                }
                if !on {
                    client = None;
                    lock = None;
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                }
                if lock.is_none() {
                    lock = std::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], WAVE_PORT)))
                        .ok()
                        .filter(|l| l.set_nonblocking(true).is_ok());
                }
                let Some(l) = &lock else {
                    // Another ArcheryCrate draws; look again now and then in case it ends.
                    client = None;
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                };
                for n in read_notes(l) {
                    latest.insert(n.key, n.choice);
                }
                if !latest.values().any(|c| effect_of(&c.mode).is_some()) {
                    client = None;
                    std::thread::sleep(Duration::from_millis(250));
                    continue;
                }
                if client.is_none() {
                    client = Client::connect().ok();
                    listed = None;
                    sent.clear();
                    if client.is_none() {
                        std::thread::sleep(Duration::from_secs(3));
                        continue;
                    }
                }
                let Some(c) = client.as_mut() else { continue };
                let mut ok = true;
                // The device list (and which effect each one is in) every second, not every
                // picture: asking for it costs more than the picture itself.
                if listed.is_none_or(|t| t.elapsed() > Duration::from_secs(1)) || c.list_changed {
                    match c.devices() {
                        Ok(l) => list = l,
                        Err(_) => ok = false,
                    }
                    listed = Some(Instant::now());
                }
                let t = now_secs();
                for d in list.iter_mut().filter(|d| d.draws_effects_itself()) {
                    // Which effect it's in, fresh for every picture: once another effect is
                    // picked, not one more wave picture may reach the keyboard (it would
                    // cover the new effect).
                    match c.device(d.index) {
                        Ok(fresh) if fresh.key() == d.key() => d.active = fresh.active,
                        _ => {
                            ok = false;
                            break;
                        }
                    }
                    // Only while it's still in Direct (another effect picked since: stop).
                    let direct = d.modes.get(d.active).is_some_and(|m| m.name.eq_ignore_ascii_case("direct"));
                    let Some(choice) = latest.get(&d.key()).filter(|c| d.draws(c)) else { continue };
                    if !direct {
                        sent.remove(&d.index);
                        continue;
                    }
                    let frame = effect_frame(d, choice, t);
                    // Same picture as last time: nothing to send (keeps the wireless link free),
                    // except every few seconds, for a keyboard that just woke up.
                    if sent.get(&d.index).is_some_and(|(f, at)| *f == frame && at.elapsed() < Duration::from_secs(4)) {
                        continue;
                    }
                    if c.update_leds(d.index, &frame).is_err() {
                        ok = false;
                    }
                    sent.insert(d.index, (frame, Instant::now()));
                }
                if !ok {
                    client = None;
                }
                let ripple = latest.values().any(|c| effect_of(&c.mode) == Some(Effect::Ripple));
                std::thread::sleep(Duration::from_millis(if ripple { 40 } else { 66 }));
            }
        })
        .ok();
}

// ---------------------------------------------------------------------------------------------
// Finding and installing OpenRGB.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Install {
    /// From the system's packages (`openrgb` on the PATH).
    System,
    /// From Flathub.
    Flatpak,
}

/// What `check_install` found.
#[derive(Clone, Debug, Default)]
pub struct Found {
    pub install: Option<Install>,
    pub version: Option<String>,
    /// OpenRGB's device-access rules (udev) are installed, so it reaches USB devices without root.
    pub udev_rules: bool,
}

pub fn check_install() -> Found {
    let mut f = Found::default();
    if let Ok(p) = crate::ctl::run_host(&["sh", "-c", "command -v openrgb"]) {
        if !p.trim().is_empty() {
            f.install = Some(Install::System);
        }
    }
    if f.install.is_none() && crate::ctl::run_host(&["flatpak", "info", FLATPAK_ID]).is_ok() {
        f.install = Some(Install::Flatpak);
    }
    if f.install == Some(Install::System) {
        f.version = crate::ctl::run_host(&["openrgb", "--version"])
            .ok()
            .and_then(|t| t.lines().find(|l| l.contains("OpenRGB")).map(|l| l.trim().to_string()))
            // "OpenRGB 1.1, for controlling RGB lighting." -> "1.1"
            .and_then(|l| l.trim_start_matches("OpenRGB").split_whitespace().next().map(|v| v.trim_end_matches([',', '.']).to_string()))
            .filter(|v| !v.is_empty());
    }
    let rules = "for f in /usr/lib/udev/rules.d/*openrgb* /lib/udev/rules.d/*openrgb* \
                 /etc/udev/rules.d/*openrgb* /usr/local/lib/udev/rules.d/*openrgb*; do \
                 [ -e \"$f\" ] && echo \"$f\"; done; true";
    f.udev_rules = crate::ctl::run_host(&["sh", "-c", rules]).map(|o| !o.trim().is_empty()).unwrap_or(false);
    f
}

/// Shell commands (run as root) that install OpenRGB from this Linux's packages and load its
/// device-access rules. None when the distribution has no package: Flathub then.
pub fn install_script(f: crate::setup::Family) -> Option<String> {
    use crate::setup::Family::*;
    let reload = "(udevadm control --reload-rules && udevadm trigger) || true";
    let pkg = match f {
        Arch => "pacman -S --needed --noconfirm openrgb",
        Fedora => "dnf install -y openrgb",
        Suse => "zypper --non-interactive in OpenRGB",
        Debian => "apt-get install -y openrgb",
        Other => return None,
    };
    Some(format!("{pkg} && {reload}"))
}

/// The same for a terminal, for "Copy command" (the packages load their device rules).
pub fn manual_command(f: crate::setup::Family) -> String {
    use crate::setup::Family::*;
    let pm = match f {
        Arch => "pacman -S --needed openrgb",
        Fedora => "dnf install openrgb",
        Suse => "zypper in OpenRGB",
        Debian => "apt install openrgb",
        Other => return format!("flatpak install flathub {FLATPAK_ID}   (then add the device rules from {UDEV_URL})"),
    };
    format!("sudo {pm}")
}

pub fn install_action(f: crate::setup::Family) -> crate::ctl::Action {
    let cmd: Vec<String> = match install_script(f) {
        Some(s) => vec!["pkexec".into(), "sh".into(), "-c".into(), s],
        None => ["flatpak", "install", "-y", "--user", "flathub", FLATPAK_ID].iter().map(|s| s.to_string()).collect(),
    };
    crate::ctl::Action { label: INSTALL_LABEL.into(), groups: vec![vec![cmd]], ..Default::default() }
}

/// Start OpenRGB's server in the background (it keeps running after ArcheryCrate closes, so the
/// lighting stays as set).
fn start_server(install: Install) -> Result<(), String> {
    let args: Vec<&str> = match install {
        Install::System => vec!["openrgb", "--server", "--server-port", "6742"],
        Install::Flatpak => vec!["flatpak", "run", FLATPAK_ID, "--server", "--server-port", "6742"],
    };
    crate::ctl::spawn_host_detached(&args)
}

// ---------------------------------------------------------------------------------------------
// The background worker.

pub enum Cmd {
    /// Look again now: installation, server, devices.
    Refresh,
    /// Start OpenRGB's server.
    StartServer,
    /// Put a choice on the device with this key.
    Apply { key: String, choice: Choice },
}

/// What the window shows. Updated by the worker.
#[derive(Clone, Debug, Default)]
pub struct State {
    /// The first look has finished.
    pub checked: bool,
    pub found: Found,
    /// The SDK server answers.
    pub server: bool,
    /// The server was started and hasn't answered yet.
    pub starting: bool,
    /// Why starting the server failed (shown under its row).
    pub server_error: Option<String>,
    pub devices: Vec<Device>,
    /// The device list has been read at least once since connecting.
    pub listed: bool,
}

pub struct Worker {
    pub state: Arc<Mutex<State>>,
    tx: Sender<Cmd>,
}

impl Worker {
    /// `auto_start`: start the server when it's installed but not running (once).
    /// `msgs`: outcomes of changes, shown like every other change (status bar, Activity page).
    pub fn start(auto_start: bool, msgs: Sender<Msg>, repaint: impl Fn() + Send + 'static) -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let (tx, rx) = channel();
        let st = state.clone();
        std::thread::Builder::new()
            .name("openrgb".into())
            .spawn(move || run(rx, st, auto_start, msgs, repaint))
            .ok();
        Self { state, tx }
    }

    /// A worker that never touches anything: shows a sample device (screenshots only).
    pub fn sample() -> Self {
        let (tx, _rx) = channel();
        let state = State {
            checked: true,
            found: Found { install: Some(Install::System), version: Some("1.1".into()), udev_rules: true },
            server: true,
            starting: false,
            server_error: None,
            devices: vec![sample_device()],
            listed: true,
        };
        Self { state: Arc::new(Mutex::new(state)), tx }
    }

    pub fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
    }

    pub fn snapshot(&self) -> State {
        self.state.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

fn run(rx: Receiver<Cmd>, state: Arc<Mutex<State>>, auto_start: bool, msgs: Sender<Msg>, repaint: impl Fn()) {
    let set = |f: &dyn Fn(&mut State)| {
        if let Ok(mut g) = state.lock() {
            f(&mut g);
        }
        repaint();
    };
    let mut client: Option<Client> = None;
    let mut found = check_install();
    let mut tried_start = false;
    let mut started_at: Option<Instant> = None;
    let mut last_count: Option<u32> = None;
    let mut cmd: Option<Cmd> = Some(Cmd::Refresh);
    {
        let f = found.clone();
        set(&|s| {
            s.found = f.clone();
            s.checked = true;
        });
    }
    loop {
        let mut relist = false;
        let mut apply = None;
        match cmd.take() {
            Some(Cmd::Refresh) => {
                found = check_install();
                let f = found.clone();
                set(&|s| s.found = f.clone());
                relist = true;
            }
            Some(Cmd::StartServer) => {
                tried_start = true;
                match found.install {
                    Some(i) => match start_server(i) {
                        Ok(()) => {
                            started_at = Some(Instant::now());
                            set(&|s| {
                                s.starting = true;
                                s.server_error = None;
                            });
                        }
                        Err(e) => set(&|s| s.server_error = Some(e.clone())),
                    },
                    None => set(&|s| s.server_error = Some("OpenRGB isn't installed".into())),
                }
            }
            Some(Cmd::Apply { key, choice }) => apply = Some((key, choice)),
            None => {}
        }

        // Connected?
        if client.is_none() {
            match Client::connect() {
                Ok(c) => {
                    client = Some(c);
                    relist = true;
                    started_at = None;
                    set(&|s| {
                        s.server = true;
                        s.starting = false;
                        s.server_error = None;
                    });
                }
                Err(_) => {
                    let starting = started_at.is_some_and(|t| t.elapsed() < Duration::from_secs(25));
                    if started_at.is_some() && !starting {
                        started_at = None;
                        set(&|s| s.server_error = Some("OpenRGB's server didn't answer after starting".into()));
                    }
                    set(&|s| {
                        s.server = false;
                        s.starting = starting;
                        s.devices.clear();
                        s.listed = false;
                    });
                    if auto_start && !tried_start && found.install.is_some() {
                        cmd = Some(Cmd::StartServer);
                        continue;
                    }
                }
            }
        }

        if let Some(c) = client.as_mut() {
            // Re-read the list when it changed (OpenRGB finds devices a few seconds after starting).
            let count = c.count();
            match count {
                Ok(n) => {
                    if last_count != Some(n) || c.list_changed {
                        relist = true;
                    }
                    last_count = Some(n);
                }
                Err(_) => relist = false,
            }
            let mut ok = count.is_ok();
            if ok && relist {
                match c.devices() {
                    Ok(list) => set(&|s| {
                        s.devices = list.clone();
                        s.listed = true;
                    }),
                    Err(_) => ok = false,
                }
            }
            if ok {
                if let Some((key, choice)) = apply.take() {
                    let dev = state.lock().ok().and_then(|g| g.devices.iter().find(|d| d.key() == key).cloned());
                    let label = format!(
                        "{} → {}",
                        dev.as_ref().map(|d| d.name.clone()).unwrap_or_else(|| "OpenRGB device".into()),
                        choice.mode
                    );
                    let (res, refreshed) = match dev {
                        Some(d) => {
                            let r = c.apply(&d, &choice);
                            (r, c.device(d.index).ok())
                        }
                        None => (Err("the device isn't connected right now".into()), None),
                    };
                    if let Some(nd) = refreshed {
                        set(&|s| {
                            if let Some(x) = s.devices.iter_mut().find(|x| x.index == nd.index) {
                                *x = nd.clone();
                            }
                        });
                    }
                    let out = match res {
                        Ok(what) => Outcome { label, ok: true, via: "OpenRGB".into(), log: vec![what], needs_reboot: false },
                        Err(e) => Outcome { label, ok: false, via: "OpenRGB".into(), log: vec![e], needs_reboot: false },
                    };
                    let _ = msgs.send(Msg::Done(out));
                    repaint();
                }
            } else {
                client = None;
                last_count = None;
                set(&|s| {
                    s.server = false;
                    s.devices.clear();
                    s.listed = false;
                });
            }
        }
        if let Some((key, _)) = apply {
            let _ = msgs.send(Msg::Done(Outcome {
                label: "OpenRGB lighting".into(),
                ok: false,
                via: "OpenRGB".into(),
                log: vec![format!("OpenRGB's server isn't running, so {key} wasn't changed")],
                needs_reboot: false,
            }));
            repaint();
        }

        // Wait for the next request, or look again in a few seconds (sooner while starting).
        let wait = if started_at.is_some() { Duration::from_secs(1) } else { Duration::from_secs(4) };
        match rx.recv_timeout(wait) {
            Ok(c) => cmd = Some(c),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

/// A Logitech keyboard as OpenRGB describes one (for screenshots).
fn sample_device() -> Device {
    let m = |name: &str, flags: u32, color_mode: u32, colors: Vec<[u8; 3]>| Mode {
        name: name.into(),
        flags,
        color_mode,
        colors_min: colors.len() as u32,
        colors_max: colors.len() as u32,
        colors,
        speed_min: 1000,
        speed_max: 20000,
        speed: 10000,
        brightness_min: 0,
        brightness_max: 100,
        brightness: 100,
        ..Default::default()
    };
    Device {
        index: 0,
        kind: 5,
        name: "Logitech G915 TKL".into(),
        vendor: "Logitech".into(),
        description: "Logitech Keyboard Device".into(),
        serial: "SAMPLE".into(),
        location: "HID: Lightspeed receiver".into(),
        modes: vec![
            m("Direct", FLAG_PER_LED_COLOR, COLORS_PER_LED, vec![]),
            m("Off", 0, 0, vec![]),
            m("Static", FLAG_MODE_COLOR | FLAG_BRIGHTNESS, COLORS_MODE_SPECIFIC, vec![[0, 200, 255]]),
            m("Cycle", FLAG_SPEED | FLAG_BRIGHTNESS, 0, vec![]),
            m("Breathing", FLAG_SPEED | FLAG_BRIGHTNESS | FLAG_MODE_COLOR, COLORS_MODE_SPECIFIC, vec![[0, 200, 255]]),
            m("Wave", FLAG_SPEED | FLAG_BRIGHTNESS | FLAG_DIR_LR, 0, vec![]),
        ],
        active: 2,
        leds: 92,
        colors: vec![[0, 200, 255]; 92],
        led_x: (0..92).map(|i| (i % 18) as f32 / 17.0).collect(),
        led_y: (0..92).map(|i| (i / 18) as f32 / 5.0).collect(),
        led_names: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_device(d: &Device, proto: u32) -> Vec<u8> {
        let mut b = Vec::new();
        put_u32(&mut b, d.kind as u32);
        put_string(&mut b, &d.name);
        if proto >= 1 {
            put_string(&mut b, &d.vendor);
        }
        put_string(&mut b, &d.description);
        put_string(&mut b, "1.0");
        put_string(&mut b, &d.serial);
        put_string(&mut b, &d.location);
        put_u16(&mut b, d.modes.len() as u16);
        put_u32(&mut b, d.active as u32);
        for m in &d.modes {
            write_mode(&mut b, m, proto);
        }
        // One zone with a 2×1 matrix and (v4) one segment.
        put_u16(&mut b, 1);
        put_string(&mut b, "Keyboard");
        put_u32(&mut b, 2);
        put_u32(&mut b, 2);
        put_u32(&mut b, 2);
        put_u32(&mut b, 2);
        put_u16(&mut b, 16);
        for v in [1u32, 2, 0, 1] {
            put_u32(&mut b, v);
        }
        if proto >= 4 {
            put_u16(&mut b, 1);
            put_string(&mut b, "All");
            put_u32(&mut b, 0);
            put_u32(&mut b, 0);
            put_u32(&mut b, 2);
        }
        put_u16(&mut b, 2);
        for k in ["Key: A", "Key: B"] {
            put_string(&mut b, k);
            put_u32(&mut b, 0);
        }
        put_u16(&mut b, 2);
        put_color(&mut b, [255, 0, 0]);
        put_color(&mut b, [0, 0, 255]);
        let mut out = Vec::new();
        put_u32(&mut out, b.len() as u32 + 4);
        out.extend_from_slice(&b);
        out
    }

    #[test]
    fn device_description_round_trip() {
        let d = sample_device();
        for proto in [0, 1, 3, 4] {
            let p = parse_device(&encode_device(&d, proto), proto, 3).expect("parses");
            assert_eq!(p.index, 3);
            assert_eq!(p.name, "Logitech G915 TKL");
            assert_eq!(p.modes.len(), d.modes.len());
            assert_eq!(p.active, 2);
            assert_eq!(p.leds, 2);
            assert_eq!(p.colors, vec![[255, 0, 0], [0, 0, 255]]);
            assert_eq!(p.modes[2].colors, vec![[0, 200, 255]]);
            if proto >= 3 {
                assert!(p.modes[2].has_brightness());
            }
        }
    }

    /// Read-only look at a running OpenRGB server (`cargo test -- --ignored --nocapture`).
    #[test]
    #[ignore]
    fn dump_live_server() {
        let mut c = Client::connect().expect("OpenRGB server running");
        println!("protocol {}", c.proto);
        let n = c.count().expect("count");
        for d in (0..n).filter_map(|i| c.device(i).ok()) {
            let xs: Vec<String> = d.led_x.iter().take(20).map(|x| format!("{x:.2}")).collect();
            println!("    led_x[..20] = {}", xs.join(" "));
            println!("    names = {:?}", d.led_names);
            println!(
                "#{} kind={} name={:?} vendor={:?} desc={:?} serial={:?} loc={:?} leds={} active={} ignored={}",
                d.index, d.kind, d.name, d.vendor, d.description, d.serial, d.location, d.leds, d.active, d.is_laptop_builtin()
            );
            for m in &d.modes {
                println!(
                    "    {:?} value={} flags={:#x} speed={}..{} ({}) bri={}..{} ({}) colors={}..{} cm={} dir={} n={}",
                    m.name, m.value, m.flags, m.speed_min, m.speed_max, m.speed, m.brightness_min, m.brightness_max,
                    m.brightness, m.colors_min, m.colors_max, m.color_mode, m.direction, m.colors.len()
                );
            }
        }
    }

    #[test]
    fn faster_wave_moves_further() {
        let d = sample_device();
        let moved = |speed: u8| {
            let c = Choice { mode: "Rainbow Wave".into(), speed, ..Default::default() };
            // 0.15 s: slow moves less than one colour step, fast more than one.
            let (a, b) = (wave_frame(&d, &c, 1000.0), wave_frame(&d, &c, 1000.15));
            a.iter().zip(&b).filter(|(x, y)| x != y).count()
        };
        assert!(moved(100) > moved(0), "fast {} vs slow {}", moved(100), moved(0));
    }

    #[test]
    fn percentages() {
        let m = Mode { speed_min: 1000, speed_max: 20000, speed: 1000, flags: FLAG_SPEED, ..Default::default() };
        assert_eq!(m.speed_pct(), 0);
        assert_eq!(Mode::from_pct(100, 1000, 20000), 20000);
        // Some devices count speed backwards (smaller = faster).
        let r = Mode { speed_min: 10, speed_max: 0, speed: 0, flags: FLAG_SPEED, ..Default::default() };
        assert_eq!(r.speed_pct(), 100);
        assert_eq!(Mode::from_pct(100, 10, 0), 0);
    }
}
