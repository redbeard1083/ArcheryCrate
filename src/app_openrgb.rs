//! OpenRGB in the window: Settings › External features, the Lighting page's "Other devices"
//! cards, and keeping the background connection (`openrgb::Worker`) in step with the setting.

use super::*;
use crate::openrgb::{self, Choice, Cmd, Device, Install, Worker};

/// The colours offered as one-click circles (the same as the laptop keyboard's).
const SWATCHES: [[u8; 3]; 8] = [
    [255, 32, 64],
    [255, 120, 0],
    [255, 220, 0],
    [40, 230, 90],
    [0, 200, 255],
    [40, 80, 255],
    [170, 60, 255],
    [255, 255, 255],
];

impl CrateApp {
    /// Every frame: start or stop the connection with the setting, put remembered lighting back
    /// once per device, and send edits that have settled.
    pub(super) fn sync_openrgb(&mut self) {
        if !self.settings.openrgb {
            self.orgb = None;
            self.orgb_pending.clear();
            return;
        }
        if self.orgb.is_none() {
            let c = self.ctx.clone();
            // A screenshot run only looks: it never starts OpenRGB's server.
            let auto = self.settings.openrgb_start_server && self.shot.is_none();
            self.orgb = Some(Worker::start(auto, self.tx.clone(), move || c.request_repaint()));
        }
        let Some(w) = &self.orgb else { return };
        if self.shot.is_some() {
            return;
        }
        let st = w.snapshot();
        if st.listed {
            for d in &st.devices {
                let key = d.key();
                if !self.orgb_restored.insert(key.clone()) {
                    continue;
                }
                if self.settings.openrgb_restore {
                    if let Some(c) = self.settings.openrgb_devices.get(&key) {
                        if d.mode(&c.mode).is_some() {
                            w.send(Cmd::Apply { key, choice: c.clone() });
                        }
                    }
                }
            }
        }
        let wait = Duration::from_millis(250);
        let ready: Vec<String> =
            self.orgb_pending.iter().filter(|(_, t)| t.elapsed() >= wait).map(|(k, _)| k.clone()).collect();
        if !ready.is_empty() {
            self.settings.save();
        }
        for key in ready {
            self.orgb_pending.remove(&key);
            if let Some(c) = self.settings.openrgb_devices.get(&key) {
                w.send(Cmd::Apply { key, choice: c.clone() });
            }
        }
        if !self.orgb_pending.is_empty() {
            self.ctx.request_repaint_after(wait);
        }
    }

    fn orgb_state(&self) -> Option<openrgb::State> {
        self.orgb.as_ref().map(|w| w.snapshot())
    }

    // -----------------------------------------------------------------------
    // Settings › External features
    // -----------------------------------------------------------------------

    pub(super) fn external_card(&mut self, ui: &mut Ui) {
        card(ui, "External features", |ui| {
            ui.label(
                RichText::new("Extra hardware ArcheryCrate can control with the help of other programs.").color(DIM()),
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let mut on = self.settings.openrgb;
                if switch(ui, &mut on).changed() {
                    self.settings.openrgb = on;
                    self.settings.save();
                    if !on {
                        self.orgb_restored.clear();
                    }
                }
                ui.label(RichText::new("OpenRGB lighting").color(TEXT()).strong());
                ui.label(
                    RichText::new("Logitech G keyboards and mice (such as the G915 TKL) and many other RGB devices")
                        .color(DIM()),
                );
            });
            if !self.settings.openrgb {
                ui.label(
                    RichText::new("Turn it on to check for OpenRGB and show your devices on the Lighting page.")
                        .color(DIM())
                        .size(12.5),
                );
                return;
            }
            ui.add_space(4.0);
            ui.indent("openrgb-setup", |ui| self.openrgb_setup(ui));
        });
    }

    fn openrgb_setup(&mut self, ui: &mut Ui) {
        let st = self.orgb_state().unwrap_or_default();
        let fam = self.distro.family;
        let known = st.checked;
        let mark = |ui: &mut Ui, ok: Option<bool>, warn: bool| {
            let (m, c) = match ok {
                None => ("…", DIM()),
                Some(true) => ("✔", GREEN()),
                Some(false) if warn => ("✖", AMBER()),
                Some(false) => ("✖", RED()),
            };
            ui.label(RichText::new(m).color(c).strong());
        };
        let k = |b: bool| if known { Some(b) } else { None };
        let installed = st.found.install.is_some();
        let mut install_click = false;
        let mut start_click = false;
        let mut lighting_click = false;

        // 1. Installed.
        ui.horizontal(|ui| {
            mark(ui, k(installed), false);
            ui.label(RichText::new("OpenRGB installed").color(TEXT()));
            let detail = match (known, st.found.install, &st.found.version) {
                (false, _, _) => "checking…".to_string(),
                (true, Some(Install::System), Some(v)) => format!("version {v}"),
                (true, Some(Install::System), None) => "from your Linux's packages".into(),
                (true, Some(Install::Flatpak), _) => "from Flathub".into(),
                (true, None, _) => "not found".into(),
            };
            ui.label(RichText::new(detail).color(DIM()));
            if known && !installed {
                let script = openrgb::install_script(fam).is_some();
                let can = (!script || self.tools.pkexec) && self.busy == 0;
                ui.add_enabled_ui(can, |ui| {
                    let hint = if script {
                        "Asks for your password, then installs OpenRGB from your Linux's packages \
                         (with its device-access rules)."
                    } else {
                        "Installs OpenRGB from Flathub for your user (no password needed)."
                    };
                    install_click = accent_button(ui, "Install OpenRGB").on_hover_text(hint).clicked();
                });
            }
        });

        // 2. Device access.
        ui.horizontal(|ui| {
            mark(ui, if known && installed { Some(st.found.udev_rules) } else { None }, true);
            ui.label(RichText::new("Device access rules").color(TEXT()));
            let detail = if !known || !installed {
                "let OpenRGB reach USB devices without a password"
            } else if st.found.udev_rules {
                "installed"
            } else {
                "missing: OpenRGB may find no devices"
            };
            ui.label(RichText::new(detail).color(DIM()));
            if known && installed && !st.found.udev_rules {
                ui.hyperlink_to("How to add them", openrgb::UDEV_URL);
            }
        });

        // 3. Server.
        ui.horizontal(|ui| {
            let ok = if known && installed { Some(st.server) } else { None };
            mark(ui, if st.starting { None } else { ok }, false);
            ui.label(RichText::new("OpenRGB server running").color(TEXT()));
            let detail = if st.server {
                format!("connected on port {}", openrgb::PORT)
            } else if st.starting {
                "starting…".into()
            } else if !installed {
                "ArcheryCrate talks to OpenRGB through it".into()
            } else {
                "not running".into()
            };
            ui.label(RichText::new(detail).color(DIM()));
            if installed && !st.server && !st.starting && ui.small_button("Start it").clicked() {
                start_click = true;
            }
            if st.starting {
                ui.spinner();
            }
        });
        if let Some(e) = &st.server_error {
            ui.label(RichText::new(format!("Couldn't start it: {e}")).color(AMBER()).size(12.5));
        }

        // 4. Devices.
        ui.horizontal(|ui| {
            let n = st.devices.len();
            let ok = if st.server && st.listed { Some(n > 0) } else { None };
            mark(ui, ok, true);
            let what = match n {
                0 if st.server && st.listed => "No devices found yet".to_string(),
                0 => "Devices".to_string(),
                1 => "1 device found".to_string(),
                n => format!("{n} devices found"),
            };
            ui.label(RichText::new(what).color(TEXT()));
            if n > 0 {
                let names: Vec<&str> = st.devices.iter().map(|d| d.name.as_str()).collect();
                ui.label(RichText::new(names.join(", ")).color(DIM()));
                lighting_click = ui.link("Open the Lighting page →").clicked();
            } else if st.server && st.listed {
                ui.label(
                    RichText::new("plug it in or wake it up; wireless ones need their USB receiver").color(DIM()),
                );
            }
        });
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let mut on = self.settings.openrgb_start_server;
            if switch(ui, &mut on).changed() {
                self.settings.openrgb_start_server = on;
                self.settings.save();
                // Picked up by the next connection.
                self.orgb = None;
            }
            ui.label("Start OpenRGB's server when ArcheryCrate opens");
        });
        ui.horizontal(|ui| {
            let mut on = self.settings.openrgb_restore;
            if switch(ui, &mut on).changed() {
                self.settings.openrgb_restore = on;
                self.settings.save();
            }
            ui.label("Bring back my device lighting when ArcheryCrate opens");
        });
        if known && !installed {
            ui.add_space(6.0);
            let cmd = openrgb::manual_command(fam);
            egui::Frame::new().fill(CODE_BG()).corner_radius(6).inner_margin(8).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(&cmd).monospace().size(12.5).color(TEXT()));
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.button("Copy command").clicked() {
                    ui.ctx().copy_text(cmd.clone());
                }
                ui.hyperlink_to("About OpenRGB", openrgb::HOME_URL);
            });
        }
        ui.horizontal(|ui| {
            if ui.button("Check again").clicked() {
                if let Some(w) = &self.orgb {
                    w.send(Cmd::Refresh);
                }
            }
            if self.busy > 0 {
                ui.spinner();
            }
        });

        if install_click && self.shot.is_none() {
            self.run(openrgb::install_action(fam));
        }
        if start_click && self.shot.is_none() {
            if let Some(w) = &self.orgb {
                w.send(Cmd::StartServer);
            }
        }
        if lighting_click {
            self.page = Page::Lighting;
        }
    }

    // -----------------------------------------------------------------------
    // Lighting › Other devices
    // -----------------------------------------------------------------------

    pub(super) fn openrgb_lighting(&mut self, ui: &mut Ui) {
        if !self.settings.openrgb {
            return;
        }
        let st = self.orgb_state().unwrap_or_default();
        ui.add_space(10.0);
        ui.label(RichText::new("Other devices").size(20.0).strong().color(TEXT()));
        ui.label(RichText::new("Lighting on your other devices, through OpenRGB.").color(DIM()));
        ui.add_space(6.0);
        let problem = if !st.checked {
            Some("Looking for OpenRGB…")
        } else if st.found.install.is_none() {
            Some("OpenRGB isn't installed yet. Settings › External features can install it for you.")
        } else if st.starting {
            Some("Starting OpenRGB's server…")
        } else if !st.server {
            Some("OpenRGB's server isn't running, so your devices can't be reached.")
        } else if !st.listed {
            Some("Asking OpenRGB for your devices…")
        } else if st.devices.is_empty() {
            Some(
                "OpenRGB found no devices yet. Wireless keyboards and mice need their USB receiver \
                 plugged in and the device awake (press a key).",
            )
        } else {
            None
        };
        if let Some(msg) = problem {
            let mut go_settings = false;
            let mut start = false;
            card(ui, "OpenRGB", |ui| {
                ui.horizontal(|ui| {
                    if !st.checked || st.starting || (st.server && !st.listed) {
                        ui.spinner();
                    }
                    ui.label(RichText::new(msg).color(TEXT()));
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if st.found.install.is_some() && !st.server && !st.starting {
                        start = accent_button(ui, "Start OpenRGB").clicked();
                    }
                    go_settings = ui.button("Open Settings › External features").clicked();
                });
            });
            if go_settings {
                self.page = Page::System;
            }
            if start && self.shot.is_none() {
                if let Some(w) = &self.orgb {
                    w.send(Cmd::StartServer);
                }
            }
            return;
        }
        for d in &st.devices {
            self.rgb_device_card(ui, d);
            ui.add_space(4.0);
        }
    }

    fn rgb_device_card(&mut self, ui: &mut Ui, d: &Device) {
        let key = d.key();
        let mut c = self.settings.openrgb_devices.get(&key).cloned().unwrap_or_else(|| d.current_choice());
        // A remembered effect the device no longer has: show what it's doing now.
        if d.mode(&c.mode).is_none() {
            c = d.current_choice();
        }
        let before = c.clone();
        let laptop = self.settings.aura.color1;
        let t = self.started.elapsed().as_secs_f32();
        let mode = d.mode(&c.mode).map(|(_, m)| m.clone()).unwrap_or_default();
        card(ui, &d.name, |ui| {
            let mut info = vec![d.kind_name().to_string()];
            if !d.vendor.is_empty() && !d.name.starts_with(&d.vendor) {
                info.push(d.vendor.clone());
            }
            if d.leds > 0 {
                info.push(format!("{} lights", d.leds));
            }
            ui.label(RichText::new(info.join(" · ")).color(DIM()).size(12.5));
            ui.add_space(6.0);
            let wide = ui.available_width() >= 900.0;
            if wide {
                ui.columns(2, |cols| {
                    rgb_preview(&mut cols[0], d, &c, &mode, t);
                    rgb_controls(&mut cols[1], d, &mut c, laptop);
                });
            } else {
                rgb_preview(ui, d, &c, &mode, t);
                ui.add_space(6.0);
                rgb_controls(ui, d, &mut c, laptop);
            }
        });
        if !mode.is_off() && (mode_kind(&mode) != Anim::Steady) {
            ui.ctx().request_repaint_after(Duration::from_millis(33));
        }
        if c != before {
            self.settings.openrgb_devices.insert(key.clone(), c);
            if self.shot.is_none() {
                self.orgb_pending.insert(key, Instant::now());
            }
        }
    }
}

#[derive(PartialEq)]
enum Anim {
    Steady,
    Breathe,
    Cycle,
    Wave,
}

fn mode_kind(m: &openrgb::Mode) -> Anim {
    let n = m.name.to_lowercase();
    if n.contains("breath") || n.contains("pulse") {
        Anim::Breathe
    } else if n.contains("wave") || n.contains("rainbow") {
        Anim::Wave
    } else if n.contains("cycle") || n.contains("spectrum") || n.contains("random") {
        Anim::Cycle
    } else {
        Anim::Steady
    }
}

/// A picture of what the device will look like: the keyboard drawing for keyboards, a light
/// bar for everything else.
fn rgb_preview(ui: &mut Ui, d: &Device, c: &Choice, m: &openrgb::Mode, t: f32) {
    let col = Color32::from_rgb(c.color[0], c.color[1], c.color[2]);
    let spd = 0.4 + 1.6 * c.speed as f32 / 100.0;
    let dir = if c.direction == 0 { 1.0 } else { -1.0 };
    let wave_secs = openrgb::wave_period(c.speed) as f32;
    let off = m.is_off();
    let kind = mode_kind(m);
    let uses_color = m.uses_color();
    let color_at = move |x: f32| -> Color32 {
        if off {
            return Color32::from_rgb(18, 18, 22);
        }
        match kind {
            Anim::Steady if uses_color => col,
            Anim::Steady => hsv(x * 0.8, 1.0, 1.0),
            Anim::Breathe => {
                let base = if uses_color { col } else { hsv(t * 0.05, 1.0, 1.0) };
                lerp_color(Color32::BLACK, base, ((t * spd * 1.5).sin() * 0.5 + 0.5).powf(1.5))
            }
            Anim::Cycle => hsv(t * 0.1 * spd, 1.0, 1.0),
            // The same pace as the wave on the keyboard itself.
            Anim::Wave => hsv(x + dir * t / wave_secs, 1.0, 1.0),
        }
    };
    let bright = 0.35 + 0.65 * c.brightness as f32 / 100.0;
    if d.is_keyboard() {
        ui.vertical_centered(|ui| keyboard_preview(ui, color_at, bright));
    } else {
        let w = ui.available_width().min(620.0);
        let (rect, _) = ui.allocate_exact_size(vec2(w, 80.0), egui::Sense::hover());
        let p = ui.painter();
        p.rect_filled(rect, 12.0, Color32::from_rgb(16, 16, 20));
        let inner = rect.shrink(14.0);
        let n = 24;
        let cw = inner.width() / n as f32;
        for i in 0..n {
            let x = i as f32 / (n - 1) as f32;
            let r = egui::Rect::from_min_size(
                egui::pos2(inner.left() + i as f32 * cw + 2.0, inner.top()),
                vec2(cw - 4.0, inner.height()),
            );
            p.rect_filled(r, 4.0, lerp_color(Color32::BLACK, color_at(x), bright));
        }
    }
}

/// Effect, colour, brightness, speed and direction for one device.
fn rgb_controls(ui: &mut Ui, d: &Device, c: &mut Choice, laptop: [u8; 3]) {
    ui.label(RichText::new("Effect").color(DIM()));
    ui.horizontal_wrapped(|ui| {
        for m in &d.modes {
            let sel = m.name.eq_ignore_ascii_case(&c.mode);
            let b = egui::Button::new(RichText::new(m.title()).color(if sel { Color32::WHITE } else { TEXT() }))
                .fill(if sel { ACCENT() } else { CARD_HI() })
                .min_size(vec2(96.0, 30.0));
            if ui.add(b).clicked() && !sel {
                c.mode = m.name.clone();
                // Take over the effect's own speed and colour if it has them and we don't.
                if m.has_speed() && c.speed == 0 {
                    c.speed = m.speed_pct();
                }
            }
        }
    });
    let Some((_, m)) = d.mode(&c.mode) else { return };
    ui.add_space(6.0);
    if m.uses_color() {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Colour").color(DIM()));
            ui.color_edit_button_srgb(&mut c.color);
            for s in SWATCHES {
                let (r, resp) = ui.allocate_exact_size(vec2(24.0, 24.0), egui::Sense::click());
                ui.painter().circle_filled(r.center(), 10.0, Color32::from_rgb(s[0], s[1], s[2]));
                if c.color == s {
                    ui.painter().circle_stroke(r.center(), 12.0, egui::Stroke::new(2.0, TEXT()));
                }
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    c.color = s;
                }
            }
        });
    }
    if !m.is_off() && (m.has_brightness() || m.uses_color()) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Brightness").color(DIM()));
            ui.spacing_mut().slider_width = 220.0;
            let mut b = c.brightness as f32;
            if ui.add(egui::Slider::new(&mut b, 0.0..=100.0).step_by(5.0).fixed_decimals(0).suffix(" %")).changed() {
                c.brightness = b as u8;
            }
        });
    }
    if m.has_speed() {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Speed").color(DIM()));
            ui.spacing_mut().slider_width = 220.0;
            let mut s = c.speed as f32;
            let r = ui.add(egui::Slider::new(&mut s, 0.0..=100.0).step_by(5.0).show_value(false));
            if r.changed() {
                c.speed = s as u8;
            }
            ui.label(RichText::new(match c.speed {
                0..=33 => "slow",
                34..=66 => "medium",
                _ => "fast",
            }).color(DIM()));
        });
    }
    let drawn = d.draws(c);
    if m.has_direction() || (drawn && openrgb::is_wave(&m.name)) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Direction").color(DIM()));
            let mut i = c.direction.min(1) as usize;
            if segmented(ui, &["Left", "Right"], &mut i) {
                c.direction = i as u32;
            }
        });
    }
    if drawn {
        let others = openrgb::other_accounts_running();
        if !others.is_empty() {
            ui.label(
                RichText::new(format!(
                    "ArcheryCrate is also running in the account \"{}\". If that copy is an older \
                     version it draws on this keyboard too, and the two fight (fast flashing, \
                     effects that don't stick). Update ArcheryCrate there too, or quit it.",
                    others.join("\", \"")
                ))
                .color(Color32::from_rgb(255, 180, 60))
                .size(12.5),
            );
        }
        let moving = !matches!(openrgb::effect_of(&m.name), Some(openrgb::Effect::Static | openrgb::Effect::Off));
        ui.label(
            RichText::new(if openrgb::effect_of(&m.name) == Some(openrgb::Effect::Ripple) {
                "ArcheryCrate draws this ripple itself (this keyboard ignores its own effects through \
                 OpenRGB): it watches which keys of this keyboard you press, only to light them, and \
                 keeps nothing. Works while ArcheryCrate or its tray icon is running."
            } else if moving {
                "ArcheryCrate draws this effect itself (this keyboard ignores its own effects through \
                 OpenRGB). It keeps moving while ArcheryCrate or its tray icon is running."
            } else {
                "ArcheryCrate sets this itself, key by key (this keyboard ignores its own effects \
                 through OpenRGB)."
            })
            .color(DIM())
            .size(12.5),
        );
    }
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        if let Some(steady) = d.steady_mode() {
            let steady = steady.name.clone();
            if ui
                .button("Match the laptop keyboard")
                .on_hover_text("One steady colour: the laptop keyboard's colour from above.")
                .clicked()
            {
                c.mode = steady;
                c.color = laptop;
            }
        }
        ui.label(RichText::new("Changes are sent to the device as you pick them.").color(DIM()).size(12.5));
    });
}
