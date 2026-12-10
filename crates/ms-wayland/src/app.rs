//! Application state and actions shared by the Wayland event handlers.

use std::time::{Duration, Instant};

use calloop::LoopHandle;
use calloop::timer::{TimeoutAction, Timer};
use ms_core::layout::Rect;
use ms_core::{
    AppController, ControlHitTarget, ControlPanelLayout, FLOATING_SIZE, PANEL_WIDTH, Point,
    ShellGeometry, ToolType, TooltipState, tooltip_origin, tooltip_text, tooltip_widest_text,
};
use ms_infra::{SettingsStore, ShortcutAction, TrayAction};
use ms_render::{ChromeRenderer, LiveStroke, TOOLTIP_HEIGHT};
use smithay_client_toolkit::{
    output::OutputState,
    registry::RegistryState,
    seat::{SeatState, keyboard::Modifiers, pointer::cursor_shape::CursorShapeManager},
    shell::wlr_layer::KeyboardInteractivity,
    shm::slot::SlotPool,
};
use tracing::{debug, info};
use wayland_client::{
    QueueHandle,
    globals::GlobalList,
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_surface},
};
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::WpCursorShapeDeviceV1;
use wayland_protocols_plasma::output_order::v1::client::kde_output_order_v1::KdeOutputOrderV1;

use crate::input::{CursorKey, ShellDrag};
use crate::surfaces::{
    ChromePlacement, ChromeSurface, OutputGeometry, OverlayView, SurfaceFactory, SurfaceRole,
};

const PULSE_PERIOD_SECS: f64 = 1.5;
const PULSE_FRAME: Duration = Duration::from_millis(66);
const TOOLTIP_DELAY: Duration = Duration::from_millis(350);
/// How long a closed toolbar waits to find out whether its monitor is going away.
const CLOSE_GRACE: Duration = Duration::from_millis(250);
/// How long the Vulkan device stays alive without ink. Starting it again costs ~15 ms on the
/// next first stroke, so it is kept while the user is likely to draw again.
const GPU_IDLE_RELEASE: Duration = Duration::from_secs(10);
/// Wait before asking again for a swapchain image after a timeout.
const ACQUIRE_RETRY: Duration = Duration::from_millis(16);

/// External events delivered into the main loop from D-Bus workers and signals.
#[derive(Debug, Clone)]
pub enum ExternalEvent {
    Shortcut(ShortcutAction),
    Tray(TrayAction),
}

pub(crate) struct Tooltip {
    pub surface: ChromeSurface,
    pub text: String,
}

pub struct WaylandApp {
    pub exit: bool,

    pub(crate) registry_state: RegistryState,
    pub(crate) output_state: OutputState,
    pub(crate) seat_state: SeatState,
    pub(crate) factory: SurfaceFactory,
    pub(crate) cursor_shape_manager: Option<CursorShapeManager>,
    pub(crate) qh: QueueHandle<Self>,
    loop_handle: LoopHandle<'static, Self>,

    pub(crate) controller: AppController,
    settings_store: SettingsStore,
    pub(crate) chrome_renderer: ChromeRenderer,
    pub(crate) shell_geom: ShellGeometry,
    pub(crate) global_shortcuts_active: bool,

    pub(crate) overlays: Vec<OverlayView>,
    pub(crate) control: Option<ChromeSurface>,
    pub(crate) floating: Option<ChromeSurface>,
    pub(crate) tooltip: Option<Tooltip>,
    /// Monitor hosting the toolbar.
    home_output: Option<wl_output::WlOutput>,
    /// Monitor names from the primary one on, and the list being received.
    pub(crate) output_order: Vec<String>,
    pub(crate) pending_output_order: Vec<String>,
    _output_order_object: Option<KdeOutputOrderV1>,

    /// Stroke being drawn, in global coordinates so it can cross monitors.
    pub(crate) live: Option<LiveStroke>,

    pub(crate) pointer: Option<wl_pointer::WlPointer>,
    pub(crate) cursor_shape_device: Option<WpCursorShapeDeviceV1>,
    pub(crate) cursor_surface: wl_surface::WlSurface,
    pub(crate) cursor_pool: Option<SlotPool>,
    pub(crate) last_pointer_enter_serial: Option<u32>,
    pub(crate) pointer_surface: Option<wl_surface::WlSurface>,
    pub(crate) last_cursor_key: Option<CursorKey>,

    pub(crate) keyboard: Option<wl_keyboard::WlKeyboard>,
    pub(crate) modifiers: Modifiers,

    pub(crate) control_hovered: Option<ControlHitTarget>,
    pub(crate) control_pressed: Option<ControlHitTarget>,
    /// Size shown while the slider is being dragged.
    pub(crate) slider_preview: Option<u32>,
    pub(crate) drag: Option<ShellDrag>,
    /// Bumped whenever the hovered control changes, to cancel scheduled tooltips.
    hover_generation: u64,
    /// Last time an overlay used the Vulkan device, while a release is scheduled.
    gpu_last_used: Option<Instant>,
    acquire_retry_armed: bool,

    pulse_origin: Instant,
    pulse_timer_armed: bool,
}

impl WaylandApp {
    pub fn new(
        globals: &GlobalList,
        qh: QueueHandle<Self>,
        loop_handle: LoopHandle<'static, Self>,
        settings_store: SettingsStore,
        display_ptr: *mut std::ffi::c_void,
    ) -> Result<Self, String> {
        let factory = SurfaceFactory::bind(globals, &qh, display_ptr)?;
        let output_order_object = globals.bind(&qh, 1..=1, ()).ok();
        Ok(Self {
            exit: false,
            registry_state: RegistryState::new(globals),
            output_state: OutputState::new(globals, &qh),
            seat_state: SeatState::new(globals, &qh),
            cursor_shape_manager: CursorShapeManager::bind(globals, &qh).ok(),
            cursor_surface: factory.compositor.create_surface(&qh),
            factory,
            qh,
            loop_handle,
            controller: AppController::new(settings_store.data().clone()),
            settings_store,
            chrome_renderer: ChromeRenderer::new(),
            shell_geom: ShellGeometry::new(1920.0, 1080.0),
            global_shortcuts_active: false,
            overlays: Vec::new(),
            control: None,
            floating: None,
            tooltip: None,
            home_output: None,
            output_order: Vec::new(),
            pending_output_order: Vec::new(),
            _output_order_object: output_order_object,
            live: None,
            pointer: None,
            cursor_shape_device: None,
            cursor_pool: None,
            last_pointer_enter_serial: None,
            pointer_surface: None,
            last_cursor_key: None,
            keyboard: None,
            modifiers: Modifiers::default(),
            control_hovered: None,
            control_pressed: None,
            slider_preview: None,
            drag: None,
            hover_generation: 0,
            gpu_last_used: None,
            acquire_retry_armed: false,
            pulse_origin: Instant::now(),
            pulse_timer_armed: false,
        })
    }

    /// Called once after the initial roundtrips discovered the monitors.
    pub fn bootstrap_surfaces(&mut self) {
        if self.settings_store.data().show_control_on_start {
            self.shell_geom.show_control_panel();
        }
        let outputs: Vec<wl_output::WlOutput> = self.output_state.outputs().collect();
        for output in outputs {
            self.ensure_overlay(output);
        }
        self.ensure_chrome();
        info!("Applicazione avviata: {} monitor", self.overlays.len());
    }

    /// Removes every surface and waits until the settings are on disk.
    pub fn shutdown(&mut self) {
        self.tooltip = None;
        self.control = None;
        self.floating = None;
        self.overlays.clear();
        self.settings_store.close();
    }

    pub fn handle_external_event(&mut self, event: ExternalEvent) {
        match event {
            ExternalEvent::Shortcut(action) => match action {
                ShortcutAction::RegistrationFinished { success, message } => {
                    self.global_shortcuts_active = success;
                    if !success {
                        debug!("Fallback scorciatoie locali attivo ({message})");
                    }
                }
                ShortcutAction::ToggleDraw => self.toggle_drawing(),
                ShortcutAction::ToggleVisibility => self.toggle_visibility(),
                ShortcutAction::ClearScreen => self.clear_screen(),
                ShortcutAction::Undo => self.undo(),
                ShortcutAction::Redo => self.redo(),
            },
            ExternalEvent::Tray(action) => match action {
                TrayAction::ShowWindow => self.restore_control_panel(),
                TrayAction::ToggleDrawing => self.toggle_drawing(),
                TrayAction::ToggleVisibility => self.toggle_visibility(),
                TrayAction::ClearScreen => self.clear_screen(),
                TrayAction::Quit => self.exit = true,
            },
        }
    }

    // --- Actions ---

    pub(crate) fn toggle_drawing(&mut self) {
        self.controller.toggle_drawing();
        let active = self.controller.is_drawing_active();
        if active {
            self.pulse_origin = Instant::now();
            self.arm_pulse_timer();
        } else {
            self.cancel_stroke();
        }
        for overlay in &self.overlays {
            let surface = overlay.shell.surface();
            if active {
                surface.set_input_region(None);
            } else {
                self.factory.set_input_rect(surface, None);
            }
            surface.commit();
        }
        self.refresh_control();
        self.refresh_floating();
        self.sync_cursor();
    }

    pub(crate) fn toggle_visibility(&mut self) {
        self.controller.toggle_visibility();
        self.refresh_overlays();
        self.refresh_control();
    }

    pub(crate) fn clear_screen(&mut self) {
        self.cancel_stroke();
        if self.controller.clear_screen().history {
            self.refresh_overlays();
            self.refresh_control();
        }
    }

    pub(crate) fn undo(&mut self) {
        if self.live.is_some() {
            // The most recent stroke is the one being drawn.
            self.cancel_stroke();
            return;
        }
        if self.controller.undo().history {
            self.refresh_overlays();
            self.refresh_control();
        }
    }

    pub(crate) fn redo(&mut self) {
        if self.live.is_none() && self.controller.redo().history {
            self.refresh_overlays();
            self.refresh_control();
        }
    }

    pub(crate) fn select_tool(&mut self, tool: ToolType) {
        let changes = self.controller.set_tool(tool);
        self.persist_settings(changes.settings_dirty);
        if changes.tool_config {
            self.refresh_control();
            self.sync_cursor();
        }
    }

    pub(crate) fn select_color(&mut self, color: &str) {
        let changes = self.controller.set_tool_color(color);
        self.persist_settings(changes.settings_dirty);
        if changes.tool_config {
            self.refresh_control();
        }
    }

    pub(crate) fn set_tool_size(&mut self, size: f64) {
        let changes = self.controller.set_tool_size(size);
        self.persist_settings(changes.settings_dirty);
        self.refresh_control();
        self.sync_cursor();
    }

    fn persist_settings(&mut self, dirty: bool) {
        if dirty {
            self.settings_store
                .persist_snapshot(self.controller.settings().clone());
        }
    }

    pub(crate) fn cancel_stroke(&mut self) {
        if let Some(live) = self.live.take() {
            self.refresh_live(live.bounds());
        }
    }

    /// The release event of the stroke being drawn will never come: keep what is there.
    pub(crate) fn interrupt_stroke(&mut self) {
        if let Some(tip) = self.live.as_ref().and_then(LiveStroke::tip) {
            self.finish_stroke(tip);
        }
    }

    pub(crate) fn finish_stroke(&mut self, tip: Point) {
        if let Some(live) = self.live.take() {
            let (stroke, dirty) = live.finish(tip);
            self.controller.finalize_stroke(stroke);
            self.refresh_live(dirty);
            self.refresh_overlays();
            self.refresh_control();
        }
    }

    pub(crate) fn minimize_to_floating(&mut self) {
        self.shell_geom.minimize_to_floating();
        self.drop_chrome();
        self.ensure_chrome();
    }

    pub(crate) fn restore_control_panel(&mut self) {
        self.shell_geom.restore_control_panel();
        if self.floating.is_some() {
            self.drop_chrome();
        }
        self.ensure_chrome();
    }

    // --- Monitors and overlays ---

    pub(crate) fn ensure_overlay(&mut self, output: wl_output::WlOutput) {
        let Some(info) = self.output_state.info(&output) else {
            return;
        };
        let geometry = output_geometry(&info);
        if let Some(overlay) = self.overlays.iter_mut().find(|o| o.output_id == info.id) {
            let scale = if overlay.shell.has_fractional_scale() {
                overlay.shell.scale
            } else {
                geometry.scale
            };
            if overlay.set_geometry(geometry.origin, geometry.width, geometry.height, scale) {
                overlay.request(None);
                self.draw_overlays();
            }
            return;
        }
        // The toolbar must be mapped after the overlay it has to stay above.
        if self.home_output.as_ref() == Some(&output) {
            self.drop_chrome();
        }
        self.overlays.push(OverlayView::new(
            &self.factory,
            &self.qh,
            info.id,
            output,
            info.name,
            geometry,
            self.controller.is_drawing_active(),
        ));
    }

    /// The compositor closed an overlay: put it back unless its monitor is going away too.
    pub(crate) fn overlay_closed(&mut self, output_id: u32) {
        self.interrupt_stroke();
        self.overlays
            .retain(|overlay| overlay.output_id != output_id);
        self.schedule_gpu_release();
        let timer = Timer::from_duration(CLOSE_GRACE);
        let _ = self
            .loop_handle
            .insert_source(timer, |_, _, app: &mut Self| {
                let outputs: Vec<wl_output::WlOutput> = app.output_state.outputs().collect();
                for output in outputs {
                    if !app.overlays.iter().any(|overlay| overlay.output == output) {
                        app.ensure_overlay(output);
                    }
                }
                app.ensure_chrome();
                TimeoutAction::Drop
            });
    }

    pub(crate) fn remove_output(&mut self, output: &wl_output::WlOutput) {
        self.interrupt_stroke();
        self.overlays.retain(|overlay| &overlay.output != output);
        self.schedule_gpu_release();
        if self.home_output.as_ref() == Some(output) {
            self.home_output = None;
            self.drop_chrome();
        }
        self.ensure_chrome();
    }

    /// Monitor hosting the toolbar; initially the primary one.
    fn home(&self) -> Option<&OverlayView> {
        self.overlays
            .iter()
            .find(|overlay| Some(&overlay.output) == self.home_output.as_ref())
            .or_else(|| {
                self.output_order.iter().find_map(|name| {
                    self.overlays
                        .iter()
                        .find(|overlay| overlay.output_name.as_ref() == Some(name))
                })
            })
            .or(self.overlays.first())
    }

    // --- Toolbar, floating palette and tooltip ---

    pub(crate) fn control_layout(&self) -> ControlPanelLayout {
        ControlPanelLayout::compute(self.shell_geom.screen_height, self.shell_geom.scroll_offset)
    }

    /// Creates whichever of toolbar and floating palette should be visible, or moves it back
    /// on screen after its monitor changed.
    pub(crate) fn ensure_chrome(&mut self) {
        if !self.shell_geom.control_visible && !self.shell_geom.floating_visible {
            return;
        }
        let Some(home) = self.home() else {
            return;
        };
        let (output, scale) = (home.output.clone(), home.shell.scale);
        let (width, height) = home.logical_size();
        if self.home_output.as_ref() != Some(&output) {
            self.drop_chrome();
        }
        self.home_output = Some(output.clone());
        self.shell_geom.set_screen_size(
            f64::from(width).max(PANEL_WIDTH),
            f64::from(height).max(160.0),
        );

        if self.shell_geom.control_visible {
            let layout = self.control_layout();
            let placement = ChromePlacement {
                output: &output,
                scale,
                position: Point::new(self.shell_geom.control_x, self.shell_geom.control_y),
                size: (
                    layout.panel_width.round() as u32,
                    layout.panel_height.round() as u32,
                ),
                // The transparent margin around the pill lets clicks through.
                input: Some(layout.surface_rect),
                keyboard: KeyboardInteractivity::OnDemand,
            };
            if let Some(control) = &mut self.control {
                control.place(
                    &self.factory,
                    placement.position,
                    placement.size,
                    placement.input,
                );
                self.refresh_control();
            } else {
                self.control = Some(ChromeSurface::new(
                    &self.factory,
                    &self.qh,
                    SurfaceRole::Control,
                    "magicscribe-control",
                    &placement,
                ));
            }
        }
        if self.shell_geom.floating_visible {
            let side = FLOATING_SIZE as u32;
            let placement = ChromePlacement {
                output: &output,
                scale,
                position: Point::new(self.shell_geom.floating_x, self.shell_geom.floating_y),
                size: (side, side),
                input: Some(Rect::new(0.0, 0.0, FLOATING_SIZE, FLOATING_SIZE)),
                keyboard: KeyboardInteractivity::None,
            };
            if let Some(floating) = &mut self.floating {
                floating.place(
                    &self.factory,
                    placement.position,
                    placement.size,
                    placement.input,
                );
            } else {
                self.floating = Some(ChromeSurface::new(
                    &self.factory,
                    &self.qh,
                    SurfaceRole::Floating,
                    "magicscribe-floating",
                    &placement,
                ));
            }
        }
    }

    pub(crate) fn drop_chrome(&mut self) {
        self.reset_control_interaction();
        self.control = None;
        self.floating = None;
    }

    pub(crate) fn reset_control_interaction(&mut self) {
        self.set_hovered(None);
        self.control_pressed = None;
        self.slider_preview = None;
        self.drag = None;
    }

    /// The compositor closed the toolbar or the palette: either its monitor is being removed,
    /// and it has to move elsewhere, or the user closed it.
    pub(crate) fn chrome_closed(&mut self) {
        let was_control = self.control.is_some();
        let home = self.home_output.clone();
        self.drop_chrome();
        let timer = Timer::from_duration(CLOSE_GRACE);
        let _ = self
            .loop_handle
            .insert_source(timer, move |_, _, app: &mut Self| {
                if app.control.is_some() || app.floating.is_some() {
                    return TimeoutAction::Drop;
                }
                let home_is_connected = home
                    .as_ref()
                    .is_some_and(|home| app.output_state.outputs().any(|output| &output == home));
                if !home_is_connected {
                    app.ensure_chrome();
                } else if was_control {
                    info!("Barra chiusa dall'utente");
                    app.exit = true;
                } else {
                    app.shell_geom.floating_visible = false;
                }
                TimeoutAction::Drop
            });
    }

    pub(crate) fn set_hovered(&mut self, target: Option<ControlHitTarget>) {
        if target == self.control_hovered {
            return;
        }
        self.control_hovered = target;
        self.hover_generation += 1;
        self.tooltip = None;
        self.refresh_control();
        self.sync_cursor();
        if target.is_none() {
            return;
        }
        let generation = self.hover_generation;
        let _ = self.loop_handle.insert_source(
            Timer::from_duration(TOOLTIP_DELAY),
            move |_, _, app: &mut Self| {
                if app.hover_generation == generation {
                    app.show_tooltip();
                }
                TimeoutAction::Drop
            },
        );
    }

    /// Releases the Vulkan device once no overlay has used it for [`GPU_IDLE_RELEASE`].
    /// Draws again soon when an overlay skipped its frame after a swapchain timeout, so the
    /// ink shows up even if no input follows.
    pub(crate) fn schedule_acquire_retry(&mut self) {
        if self.acquire_retry_armed || !self.overlays.iter().any(OverlayView::wants_retry) {
            return;
        }
        self.acquire_retry_armed = self
            .loop_handle
            .insert_source(
                Timer::from_duration(ACQUIRE_RETRY),
                |_, _, app: &mut Self| {
                    app.acquire_retry_armed = false;
                    app.draw_overlays();
                    TimeoutAction::Drop
                },
            )
            .is_ok();
    }

    pub(crate) fn schedule_gpu_release(&mut self) {
        if !self.factory.holds_gpu() {
            return;
        }
        if self.overlays.iter().any(OverlayView::uses_gpu) {
            if let Some(last_used) = &mut self.gpu_last_used {
                *last_used = Instant::now();
            }
            return;
        }
        if self.gpu_last_used.is_some() {
            return;
        }
        let armed = self.loop_handle.insert_source(
            Timer::from_duration(GPU_IDLE_RELEASE),
            |_, _, app: &mut Self| {
                let Some(last_used) = app.gpu_last_used else {
                    return TimeoutAction::Drop;
                };
                if app.overlays.iter().any(OverlayView::uses_gpu) {
                    // In use again: the next time ink goes away schedules a new release.
                    app.gpu_last_used = None;
                    return TimeoutAction::Drop;
                }
                let idle = last_used.elapsed();
                if idle < GPU_IDLE_RELEASE {
                    return TimeoutAction::ToDuration(GPU_IDLE_RELEASE - idle);
                }
                app.gpu_last_used = None;
                for overlay in &mut app.overlays {
                    overlay.release_gpu();
                }
                app.factory.release_gpu();
                TimeoutAction::Drop
            },
        );
        if armed.is_ok() {
            self.gpu_last_used = Some(Instant::now());
        }
    }

    /// Hides the tooltip until another control is hovered.
    pub(crate) fn dismiss_tooltip(&mut self) {
        self.hover_generation += 1;
        self.tooltip = None;
    }

    fn tooltip_content(&self) -> Option<(ControlHitTarget, String)> {
        let target = self.control_hovered?;
        let size = self
            .slider_preview
            .map_or(self.controller.current_config().size, f64::from);
        let text = tooltip_text(
            target,
            TooltipState {
                drawing_active: self.controller.is_drawing_active(),
                annotations_visible: self.controller.is_visible(),
                size,
            },
        )?;
        Some((target, text))
    }

    fn show_tooltip(&mut self) {
        let (Some((target, text)), Some(home)) = (self.tooltip_content(), self.home()) else {
            return;
        };
        let Some(width) = self
            .chrome_renderer
            .tooltip_width(tooltip_widest_text(target, &text))
        else {
            return;
        };
        let geom = &self.shell_geom;
        let layout = self.control_layout();
        let pill = layout.surface_rect;
        let position = tooltip_origin(
            Rect::new(
                geom.control_x + pill.x,
                geom.control_y + pill.y,
                pill.w,
                pill.h,
            ),
            geom.control_y + layout.target_center_y(target),
            width,
            TOOLTIP_HEIGHT,
            geom.screen_width,
            geom.screen_height,
        );
        let surface = ChromeSurface::new(
            &self.factory,
            &self.qh,
            SurfaceRole::Tooltip,
            "magicscribe-tooltip",
            &ChromePlacement {
                output: &home.output,
                scale: self.control.as_ref().map_or(1.0, |c| c.shell.scale),
                position,
                size: (width as u32, TOOLTIP_HEIGHT as u32),
                input: None,
                keyboard: KeyboardInteractivity::None,
            },
        );
        self.tooltip = Some(Tooltip { surface, text });
    }

    /// Keeps a visible tooltip in line with the state it describes.
    pub(crate) fn refresh_tooltip(&mut self) {
        let Some(shown) = &self.tooltip else {
            return;
        };
        let Some((target, text)) = self.tooltip_content() else {
            self.tooltip = None;
            return;
        };
        if shown.text == text {
            return;
        }
        let width = self
            .chrome_renderer
            .tooltip_width(tooltip_widest_text(target, &text))
            .map(|width| width as u32);
        if width == Some(shown.surface.size().0) {
            if let Some(tooltip) = &mut self.tooltip {
                tooltip.text = text;
                tooltip.surface.request();
            }
            self.draw_tooltip();
        } else {
            self.show_tooltip();
        }
    }

    // --- Status dot animation (only while drawing is active) ---

    /// Opacity of the status dot, or `None` while drawing is off.
    pub(crate) fn pulse_alpha(&self) -> Option<f32> {
        self.controller.is_drawing_active().then(|| {
            let elapsed = self.pulse_origin.elapsed().as_secs_f64();
            let phase = (elapsed / PULSE_PERIOD_SECS) * std::f64::consts::TAU;
            let norm = 0.5 - 0.5 * phase.cos();
            (0.55 + 0.45 * norm) as f32
        })
    }

    fn arm_pulse_timer(&mut self) {
        if self.pulse_timer_armed {
            return;
        }
        self.pulse_timer_armed = true;
        let _ = self.loop_handle.insert_source(
            Timer::from_duration(PULSE_FRAME),
            |_, _, app: &mut Self| {
                if !app.controller.is_drawing_active() {
                    app.pulse_timer_armed = false;
                    return TimeoutAction::Drop;
                }
                app.animate_chrome();
                TimeoutAction::ToDuration(PULSE_FRAME)
            },
        );
    }
}

fn output_geometry(info: &smithay_client_toolkit::output::OutputInfo) -> OutputGeometry {
    let (x, y) = info.logical_position.unwrap_or(info.location);
    let (width, height) = info.logical_size.unwrap_or_else(|| {
        info.modes
            .iter()
            .find(|mode| mode.current)
            .map_or((1920, 1080), |mode| mode.dimensions)
    });
    OutputGeometry {
        origin: Point::new(f64::from(x), f64::from(y)),
        width: width.max(1) as u32,
        height: height.max(1) as u32,
        scale: f64::from(info.scale_factor.max(1)),
    }
}
