//! Wayland protocol event handlers.

use smithay_client_toolkit::{
    compositor::CompositorHandler,
    delegate_registry,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers},
        pointer::{PointerEvent, PointerHandler},
    },
    shell::{
        WaylandSurface,
        wlr_layer::{LayerShellHandler, LayerSurface, LayerSurfaceConfigure},
    },
    shm::{Shm, ShmHandler},
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_surface},
};
use wayland_protocols::wp::{
    fractional_scale::v1::client::{
        wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
        wp_fractional_scale_v1::{self, WpFractionalScaleV1},
    },
    viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
};

use wayland_protocols_plasma::output_order::v1::client::kde_output_order_v1::{
    self, KdeOutputOrderV1,
};

use crate::app::WaylandApp;
use crate::surfaces::{ChromeSurface, ShellSurface, SurfaceRole};

impl WaylandApp {
    fn chrome_mut(&mut self, role: SurfaceRole) -> Option<&mut ChromeSurface> {
        match role {
            SurfaceRole::Overlay(_) => None,
            SurfaceRole::Control => self.control.as_mut(),
            SurfaceRole::Floating => self.floating.as_mut(),
            SurfaceRole::Tooltip => self.tooltip.as_mut().map(|tooltip| &mut tooltip.surface),
        }
    }

    fn shell_mut(&mut self, role: SurfaceRole) -> Option<&mut ShellSurface> {
        match role {
            SurfaceRole::Overlay(id) => self
                .overlays
                .iter_mut()
                .find(|overlay| overlay.output_id == id)
                .map(|overlay| &mut overlay.shell),
            _ => self.chrome_mut(role).map(|chrome| &mut chrome.shell),
        }
    }

    fn draw_role(&mut self, role: SurfaceRole) {
        match role {
            SurfaceRole::Overlay(_) => self.draw_overlays(),
            SurfaceRole::Control => self.draw_control(),
            SurfaceRole::Floating => self.draw_floating(),
            SurfaceRole::Tooltip => self.draw_tooltip(),
        }
    }

    /// Integer scales are ignored on the surfaces that receive fractional ones.
    fn rescale(&mut self, role: SurfaceRole, scale: f64, fractional: bool) {
        let Some(shell) = self.shell_mut(role) else {
            return;
        };
        if shell.has_fractional_scale() != fractional {
            return;
        }
        if let SurfaceRole::Overlay(id) = role {
            let Some(overlay) = self.overlays.iter_mut().find(|o| o.output_id == id) else {
                return;
            };
            let (width, height) = overlay.logical_size();
            if !overlay.set_geometry(overlay.canvas.origin(), width, height, scale) {
                return;
            }
            overlay.request(None);
            self.sync_cursor();
        } else if !self
            .chrome_mut(role)
            .is_some_and(|chrome| chrome.set_scale(scale))
        {
            return;
        }
        self.draw_role(role);
    }
}

impl CompositorHandler for WaylandApp {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        if let Some(role) = self.surface_role(surface) {
            self.rescale(role, f64::from(new_factor.max(1)), false);
        }
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
        let Some(role) = self.surface_role(surface) else {
            return;
        };
        if let Some(shell) = self.shell_mut(role) {
            shell.waiting_frame = false;
        }
        if matches!(role, SurfaceRole::Control | SurfaceRole::Floating) {
            self.drag_frame_done();
        }
        self.draw_role(role);
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for WaylandApp {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        self.ensure_overlay(output);
        self.ensure_chrome();
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        self.ensure_overlay(output);
        self.ensure_chrome();
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        self.remove_output(&output);
    }
}

impl LayerShellHandler for WaylandApp {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, layer: &LayerSurface) {
        match self.surface_role(layer.wl_surface()) {
            Some(SurfaceRole::Control | SurfaceRole::Floating) => self.chrome_closed(),
            Some(SurfaceRole::Tooltip) => self.tooltip = None,
            Some(SurfaceRole::Overlay(id)) => {
                self.interrupt_stroke();
                self.overlays.retain(|overlay| overlay.output_id != id);
            }
            None => {}
        }
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        let Some(role) = self.surface_role(layer.wl_surface()) else {
            return;
        };
        match role {
            SurfaceRole::Overlay(id) => {
                let Some(overlay) = self.overlays.iter_mut().find(|o| o.output_id == id) else {
                    return;
                };
                let (width, height) = match configure.new_size {
                    (0, _) | (_, 0) => overlay.logical_size(),
                    size => size,
                };
                overlay.set_geometry(overlay.canvas.origin(), width, height, overlay.shell.scale);
                overlay.shell.configured = true;
                overlay.shell.waiting_frame = false;
                overlay.request(None);
                self.ensure_chrome();
            }
            SurfaceRole::Control | SurfaceRole::Floating | SurfaceRole::Tooltip => {
                if let Some(chrome) = self.chrome_mut(role) {
                    chrome.configure(&configure);
                }
            }
        }
        self.draw_role(role);
    }
}

impl SeatHandler for WaylandApp {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard
            && self.keyboard.is_none()
            && let Ok(kbd) = self.seat_state.get_keyboard(qh, &seat, None)
        {
            self.keyboard = Some(kbd);
        }
        if capability == Capability::Pointer
            && self.pointer.is_none()
            && let Ok(ptr) = self.seat_state.get_pointer(qh, &seat)
        {
            if let Some(mgr) = &self.cursor_shape_manager {
                self.cursor_shape_device = Some(mgr.get_shape_device(&ptr, qh));
            }
            self.pointer = Some(ptr);
        }
    }

    fn remove_capability(
        &mut self,
        _conn: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard
            && let Some(kbd) = self.keyboard.take()
        {
            kbd.release();
        }
        if capability == Capability::Pointer {
            if let Some(dev) = self.cursor_shape_device.take() {
                dev.destroy();
            }
            if let Some(ptr) = self.pointer.take() {
                ptr.release();
            }
            self.pointer_lost();
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl PointerHandler for WaylandApp {
    fn pointer_frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            self.handle_pointer(event);
        }
    }
}

impl KeyboardHandler for WaylandApp {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
    }

    fn press_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        event: KeyEvent,
    ) {
        self.handle_key(&event);
    }

    fn repeat_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        _event: KeyEvent,
    ) {
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: KeyEvent,
    ) {
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _serial: u32,
        modifiers: Modifiers,
        _raw_modifiers: RawModifiers,
        _layout: u32,
    ) {
        self.modifiers = modifiers;
    }
}

impl ShmHandler for WaylandApp {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.factory.shm
    }
}

impl ProvidesRegistryState for WaylandApp {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

// Dispatch implementations for wp_fractional_scale_v1 and wp_viewporter
impl Dispatch<WpFractionalScaleManagerV1, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &WpFractionalScaleManagerV1,
        _: <WpFractionalScaleManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpFractionalScaleV1, SurfaceRole> for WaylandApp {
    fn event(
        state: &mut Self,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        role: &SurfaceRole,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let wp_fractional_scale_v1::Event::PreferredScale { scale } = event else {
            return;
        };
        state.rescale(*role, (f64::from(scale) / 120.0).max(1.0 / 120.0), true);
    }
}

impl Dispatch<KdeOutputOrderV1, ()> for WaylandApp {
    fn event(
        state: &mut Self,
        _: &KdeOutputOrderV1,
        event: kde_output_order_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            kde_output_order_v1::Event::Output { output_name } => {
                state.pending_output_order.push(output_name);
            }
            kde_output_order_v1::Event::Done => {
                state.output_order = std::mem::take(&mut state.pending_output_order);
            }
            _ => {}
        }
    }
}

impl Dispatch<WpViewporter, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &WpViewporter,
        _: <WpViewporter as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpViewport, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &WpViewport,
        _: <WpViewport as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_registry!(WaylandApp);
smithay_client_toolkit::delegate_dispatch2!(WaylandApp);
