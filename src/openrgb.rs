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

    /// Its own "Rainbow Wave" doesn't start when OpenRGB sends it (the G915 TKL on OpenRGB 1.1
    /// stays dark or still), so ArcheryCrate draws the wave itself through "Direct".
    pub fn draws_wave_itself(&self) -> bool {
        self.name.to_uppercase().contains("G915") && self.mode("direct").is_some()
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
        r.string()?;
        r.u32()?;
    }
    d.leds = n_leds;
    d.colors = r.colors().unwrap_or_default();
    if d.leds == 0 {
        d.leds = d.colors.len();
    }
    led_x.resize(d.leds, 0.5);
    d.led_x = led_x;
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
        if is_wave(&c.mode) && d.draws_wave_itself() {
            // "Direct" now; the animator (`spawn_animator`) keeps the wave moving.
            let (index, m) = d.mode("direct").ok_or("no Direct effect")?;
            let m = m.clone();
            self.update_mode(d.index, index, &m)?;
            self.update_leds(d.index, &wave_frame(d, c, now_secs()))?;
            self.count()?;
            return Ok("Rainbow Wave (drawn by ArcheryCrate)".into());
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

/// One picture of the rainbow wave: a full rainbow across the device, moving left or right.
/// Speed 0 % takes 10 s per pass, 100 % takes 2.5 s (faster only skips colours on a wireless
/// keyboard). Colours come in 18 steps: keys sharing a colour go to the keyboard together,
/// which keeps each picture small enough for a wireless link.
pub fn wave_frame(d: &Device, c: &Choice, t: f64) -> Vec<[u8; 3]> {
    const STEPS: f32 = 18.0;
    let period = 10.0 - 7.5 * c.speed.min(100) as f64 / 100.0;
    let phase = (t / period).fract() as f32;
    // Direction 1 = "Right": colours travel to the right.
    let shift = if c.direction == 1 { -phase } else { phase };
    let v = c.brightness.clamp(5, 100) as f32 / 100.0;
    (0..d.leds)
        .map(|i| {
            let h = (d.led_x.get(i).copied().unwrap_or(0.5) + shift).rem_euclid(1.0);
            hsv_rgb((h * STEPS).floor() / STEPS, v)
        })
        .collect()
}

/// Only one ArcheryCrate process (window or tray) draws waves at a time: whichever holds this
/// lock. The system lets go of it when that process ends, so another one takes over.
fn wave_lock() -> Option<std::fs::File> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let f = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("archerycrate-wave.lock")).ok()?;
    f.try_lock().ok().map(|_| f)
}

/// Keeps ArcheryCrate-drawn waves moving (about 15 pictures a second) on devices whose saved
/// choice is a wave, while OpenRGB has them in Direct. Reads the saved settings, so it runs in
/// both the window and the tray process; `wave_lock` lets only one of them draw, and the other
/// takes over when that one ends (the wave keeps going after the window closes).
pub fn spawn_animator() {
    std::thread::Builder::new()
        .name("openrgb-wave".into())
        .spawn(move || {
            let mut client: Option<Client> = None;
            let mut settings = crate::settings::Settings::load();
            let mut loaded = Instant::now();
            let mut lock: Option<std::fs::File> = None;
            loop {
                if loaded.elapsed() > Duration::from_millis(400) {
                    settings = crate::settings::Settings::load();
                    loaded = Instant::now();
                }
                let waves: Vec<(&String, &Choice)> =
                    settings.openrgb_devices.iter().filter(|(_, c)| is_wave(&c.mode)).collect();
                let idle = !settings.openrgb || waves.is_empty();
                if !idle && lock.is_none() {
                    lock = wave_lock();
                }
                if idle || lock.is_none() {
                    client = None;
                    lock = None;
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                }
                if client.is_none() {
                    client = Client::connect().ok();
                    if client.is_none() {
                        std::thread::sleep(Duration::from_secs(3));
                        continue;
                    }
                }
                let Some(c) = client.as_mut() else { continue };
                let t = now_secs();
                let mut ok = true;
                match c.devices() {
                    Ok(list) => {
                        for d in list.iter().filter(|d| d.draws_wave_itself()) {
                            // Only while it's still in Direct (another effect picked since: stop).
                            let direct = d.modes.get(d.active).is_some_and(|m| m.name.eq_ignore_ascii_case("direct"));
                            if let Some((_, choice)) = waves.iter().find(|(k, _)| **k == d.key()) {
                                if direct && c.update_leds(d.index, &wave_frame(d, choice, t)).is_err() {
                                    ok = false;
                                }
                            }
                        }
                    }
                    Err(_) => ok = false,
                }
                if !ok {
                    client = None;
                }
                std::thread::sleep(Duration::from_millis(66));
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
