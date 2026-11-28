//! Bring the open window to the front on Wayland.
//!
//! A Wayland program can't raise itself: the compositor only does it for a request that carries
//! an *activation token* from something the person just used. Clicking the tray icon gives the
//! tray process such a token; it passes it to the window ("show <token>"), and the window hands
//! it to the compositor here (xdg_activation_v1.activate) for its own surface.
//!
//! This talks over the window toolkit's own Wayland connection, in a queue of its own.

use eframe::egui::Context;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use wayland_client::backend::{Backend, ObjectId};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry::WlRegistry, wl_surface::WlSurface};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::XdgActivationV1;

struct State;

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(_: &mut Self, _: &WlRegistry, _: <WlRegistry as Proxy>::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<XdgActivationV1, ()> for State {
    fn event(_: &mut Self, _: &XdgActivationV1, _: <XdgActivationV1 as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

/// Ask the compositor to activate (raise and focus) the window with `token`.
pub fn activate(frame: &eframe::Frame, token: &str) -> Result<(), String> {
    let display = frame.display_handle().map_err(|e| e.to_string())?.as_raw();
    let window = frame.window_handle().map_err(|e| e.to_string())?.as_raw();
    let (RawDisplayHandle::Wayland(d), RawWindowHandle::Wayland(w)) = (display, window) else {
        return Err("not a Wayland window".into());
    };
    // SAFETY: both pointers come from the live window this frame belongs to, and are only used
    // during this call.
    let conn = Connection::from_backend(unsafe { Backend::from_foreign_display(d.display.as_ptr().cast()) });
    let (globals, mut queue) = registry_queue_init::<State>(&conn).map_err(|e| e.to_string())?;
    let qh = queue.handle();
    let activation: XdgActivationV1 = globals.bind(&qh, 1..=1, ()).map_err(|e| format!("no xdg-activation: {e}"))?;
    let id = unsafe { ObjectId::from_ptr(WlSurface::interface(), w.surface.as_ptr().cast()) }.map_err(|e| e.to_string())?;
    let surface = WlSurface::from_id(&conn, id).map_err(|e| e.to_string())?;
    activation.activate(token.to_string(), &surface);
    activation.destroy();
    queue.roundtrip(&mut State).map_err(|e| e.to_string())?;
    Ok(())
}

/// Un-minimise first (a minimised window isn't raised by activation alone).
pub fn show(ctx: &Context) {
    ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Minimized(false));
}
