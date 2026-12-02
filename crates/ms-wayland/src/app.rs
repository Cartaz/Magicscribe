//! SCTK Wayland multi-output overlay, control panel, and floating palette runtime.

use std::time::{Duration, Instant};

use calloop::LoopHandle;
use calloop::timer::{TimeoutAction, Timer};
use ms_core::{
    AppController, ControlHitTarget, ControlPanelLayout, FLOATING_SIZE, PANEL_WIDTH, Point,
    ShellGeometry, Stroke, ToolType,
};
use ms_infra::{SettingsStore, ShortcutAction, TrayAction};
use ms_render::{
    CanvasLayer, ChromeRenderer, ControlRenderState, FloatingRenderState, create_eraser_cursor,
    stroke_bounds,
};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, FrameCallbackData, Region},
    delegate_registry,
    output::{OutputHandler, OutputInfo, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers},
        pointer::{
            BTN_LEFT, PointerEvent, PointerEventKind, PointerHandler,
            cursor_shape::CursorShapeManager,
        },
    },
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
    },
    shm::{Shm, ShmHandler, slot::SlotPool},
};
use tiny_skia::Pixmap;
use tracing::{debug, info, warn};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    globals::GlobalList,
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
};
use wayland_protocols::wp::{
    cursor_shape::v1::client::wp_cursor_shape_device_v1::{
        Shape as CursorShape, WpCursorShapeDeviceV1,
    },
    fractional_scale::v1::client::{
        wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
        wp_fractional_scale_v1::{self, WpFractionalScaleV1},
    },
    viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
};

use crate::wayland_ext::write_pixmap_to_shm;

const DRAG_THRESHOLD_PX: f64 = 4.0;
const PULSE_PERIOD_SECS: f64 = 1.5;

/// External events delivered into the `calloop` main loop from D-Bus workers.
#[derive(Debug, Clone)]
pub enum ExternalEvent {
    Shortcut(ShortcutAction),
    Tray(TrayAction),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SurfaceRole {
    Overlay(u32),
    Control,
    Floating,
}

#[derive(Debug, Clone, PartialEq)]
enum CursorKey {
    Shape(CursorShape),
    Eraser { size_tenths: u32, scale_int: u32 },
}

#[derive(Debug, Clone, Copy)]
struct DragSession {
    press_x: f64,
    press_y: f64,
    dragging: bool,
    frame_pending: bool,
    pending_delta: (f64, f64),
}

struct OverlayView {
    output_id: u32,
    output: wl_output::WlOutput,
    layer: LayerSurface,
    viewport: Option<WpViewport>,
    fractional_scale: Option<WpFractionalScaleV1>,
    scale: f64,
    logical_origin: Point,
    logical_width: u32,
    logical_height: u32,
    configured: bool,
    canvas: CanvasLayer,
    /// Full-resolution shm pool, lazily allocated ONLY while strokes are visible.
    pool: Option<SlotPool>,
    /// Minimal 1x1 transparent shm pool used when overlay is empty/hidden (4 bytes!).
    tiny_pool: Option<SlotPool>,
    /// Reusable offscreen render target matching physical size (only while visible strokes exist).
    frame_pixmap: Option<Pixmap>,
    last_live_bounds: Option<ms_render::LogicalRect>,
    /// Tracks whether the full buffer has been uploaded since last clear/visibility toggle.
    has_full_buffer: bool,
}

impl OverlayView {
    fn surface(&self) -> &wl_surface::WlSurface {
        self.layer.wl_surface()
    }

    fn physical_size(&self) -> (u32, u32) {
        let w = (f64::from(self.logical_width) * self.scale).ceil().max(1.0) as u32;
        let h = (f64::from(self.logical_height) * self.scale)
            .ceil()
            .max(1.0) as u32;
        (w, h)
    }

    fn release_heavy_buffers(&mut self) {
        self.pool = None;
        self.frame_pixmap = None;
        self.has_full_buffer = false;
    }
}

struct ControlSurface {
    layer: LayerSurface,
    viewport: Option<WpViewport>,
    fractional_scale: Option<WpFractionalScaleV1>,
    scale: f64,
    width: u32,
    height: u32,
    configured: bool,
    pool: SlotPool,
    pixmap: Option<Pixmap>,
}

impl ControlSurface {
    fn surface(&self) -> &wl_surface::WlSurface {
        self.layer.wl_surface()
    }
}

struct FloatingSurface {
    layer: LayerSurface,
    viewport: Option<WpViewport>,
    fractional_scale: Option<WpFractionalScaleV1>,
    scale: f64,
    configured: bool,
    pool: SlotPool,
    pixmap: Option<Pixmap>,
}

impl FloatingSurface {
    fn surface(&self) -> &wl_surface::WlSurface {
        self.layer.wl_surface()
    }
}

pub struct WaylandApp {
    pub exit: bool,
    pub started_logged: bool,

    registry_state: RegistryState,
    output_state: OutputState,
    compositor_state: CompositorState,
    shm: Shm,
    layer_shell: LayerShell,
    seat_state: SeatState,
    cursor_shape_manager: Option<CursorShapeManager>,
    fractional_scale_manager: Option<WpFractionalScaleManagerV1>,
    viewporter: Option<WpViewporter>,

    qh: QueueHandle<Self>,
    loop_handle: LoopHandle<'static, Self>,

    controller: AppController,
    settings_store: SettingsStore,
    chrome_renderer: ChromeRenderer,
    shell_geom: ShellGeometry,
    global_shortcuts_active: bool,
    show_control_on_start: bool,
    initial_shell_shown: bool,

    overlays: Vec<OverlayView>,
    control: Option<ControlSurface>,
    floating: Option<FloatingSurface>,

    // Active stroke across overlays (global coordinates!)
    current_stroke: Option<Stroke>,
    active_stroke_output: Option<u32>,

    // Pointer & keyboard state
    pointer: Option<wl_pointer::WlPointer>,
    cursor_shape_device: Option<WpCursorShapeDeviceV1>,
    cursor_surface: wl_surface::WlSurface,
    cursor_pool: Option<SlotPool>,
    last_pointer_enter_serial: Option<u32>,
    pointer_surface: Option<wl_surface::WlSurface>,
    pointer_pos: (f64, f64),
    last_cursor_key: Option<CursorKey>,

    keyboard: Option<wl_keyboard::WlKeyboard>,
    modifiers: Modifiers,

    // Control panel interaction state
    control_hovered: Option<ControlHitTarget>,
    control_pressed: Option<ControlHitTarget>,
    slider_dragging: bool,
    slider_preview_size: Option<u32>,
    control_drag: Option<DragSession>,
    floating_drag: Option<DragSession>,

    // Pulse animation for active drawing status dot (only runs while active -> 0% idle CPU)
    pulse_origin: Instant,
    pulse_timer_armed: bool,
}

impl WaylandApp {
    pub fn new(
        globals: &GlobalList,
        qh: QueueHandle<Self>,
        loop_handle: LoopHandle<'static, Self>,
        settings_store: SettingsStore,
    ) -> Result<Self, String> {
        let registry_state = RegistryState::new(globals);
        let output_state = OutputState::new(globals, &qh);
        let compositor_state =
            CompositorState::bind(globals, &qh).map_err(|e| format!("wl_compositor: {e}"))?;
        let shm = Shm::bind(globals, &qh).map_err(|e| format!("wl_shm: {e}"))?;
        let layer_shell = LayerShell::bind(globals, &qh)
            .map_err(|e| format!("zwlr_layer_shell_v1 non disponibile: {e}"))?;
        let seat_state = SeatState::new(globals, &qh);
        let cursor_shape_manager = CursorShapeManager::bind(globals, &qh).ok();
        let fractional_scale_manager: Option<WpFractionalScaleManagerV1> =
            globals.bind(&qh, 1..=1, ()).ok();
        let viewporter: Option<WpViewporter> = globals.bind(&qh, 1..=1, ()).ok();

        let cursor_surface = compositor_state.create_surface(&qh);
        let settings_data = settings_store.data().clone();
        let show_control_on_start = settings_data.show_control_on_start;
        let controller = AppController::new(settings_data);

        Ok(Self {
            exit: false,
            started_logged: false,
            registry_state,
            output_state,
            compositor_state,
            shm,
            layer_shell,
            seat_state,
            cursor_shape_manager,
            fractional_scale_manager,
            viewporter,
            qh,
            loop_handle,
            controller,
            settings_store,
            chrome_renderer: ChromeRenderer::new(),
            shell_geom: ShellGeometry::new(1920.0, 1080.0),
            global_shortcuts_active: false,
            show_control_on_start,
            initial_shell_shown: false,
            overlays: Vec::new(),
            control: None,
            floating: None,
            current_stroke: None,
            active_stroke_output: None,
            pointer: None,
            cursor_shape_device: None,
            cursor_surface,
            cursor_pool: None,
            last_pointer_enter_serial: None,
            pointer_surface: None,
            pointer_pos: (0.0, 0.0),
            last_cursor_key: None,
            keyboard: None,
            modifiers: Modifiers::default(),
            control_hovered: None,
            control_pressed: None,
            slider_dragging: false,
            slider_preview_size: None,
            control_drag: None,
            floating_drag: None,
            pulse_origin: Instant::now(),
            pulse_timer_armed: false,
        })
    }

    pub fn shutdown(&mut self) {
        self.control = None;
        self.floating = None;
        self.overlays.clear();
        self.settings_store.close();
    }

    /// Called once after initial roundtrips discover outputs.
    pub fn bootstrap_surfaces(&mut self) {
        let outputs: Vec<wl_output::WlOutput> = self.output_state.outputs().collect();
        for output in outputs {
            self.ensure_overlay_for_output(output);
        }
        self.sync_primary_screen_size();
        if self.show_control_on_start && !self.initial_shell_shown {
            self.initial_shell_shown = true;
            self.show_control_panel();
        }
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
                TrayAction::Quit => {
                    self.exit = true;
                }
            },
        }
    }

    fn sync_settings_if_dirty(&mut self, dirty: bool) {
        if dirty {
            self.settings_store
                .persist_snapshot(self.controller.settings().clone());
        }
    }

    fn toggle_drawing(&mut self) {
        let changes = self.controller.toggle_drawing();
        if !changes.drawing {
            return;
        }
        let active = self.controller.is_drawing_active();
        if !active {
            // Cancel in-progress stroke immediately when disabling drawing (§5.3 invariant 4)
            if self.current_stroke.take().is_some() {
                self.active_stroke_output = None;
                self.redraw_all_overlays(true);
            }
        } else {
            self.pulse_origin = Instant::now();
            self.arm_pulse_timer();
        }
        self.sync_all_overlay_input_regions();
        self.redraw_control();
        self.redraw_floating();
        self.sync_cursor();
    }

    fn toggle_visibility(&mut self) {
        self.controller.toggle_visibility();
        if !self.controller.is_visible() {
            for ov in &mut self.overlays {
                ov.release_heavy_buffers();
            }
        }
        self.redraw_all_overlays(true);
        self.redraw_control();
    }

    fn clear_screen(&mut self) {
        let changes = self.controller.clear_screen();
        if changes.history {
            for ov in &mut self.overlays {
                ov.canvas.mark_history_changed();
                ov.release_heavy_buffers();
            }
            self.redraw_all_overlays(true);
            self.redraw_control();
        }
    }

    fn undo(&mut self) {
        let changes = self.controller.undo();
        if changes.history {
            for ov in &mut self.overlays {
                ov.canvas.mark_history_changed();
                if self.controller.stroke_count() == 0 {
                    ov.release_heavy_buffers();
                }
            }
            self.redraw_all_overlays(true);
            self.redraw_control();
        }
    }

    fn redo(&mut self) {
        let changes = self.controller.redo();
        if changes.history {
            for ov in &mut self.overlays {
                ov.canvas.mark_history_changed();
            }
            self.redraw_all_overlays(true);
            self.redraw_control();
        }
    }

    fn select_tool(&mut self, tool: ToolType) {
        let changes = self.controller.set_tool(tool);
        self.sync_settings_if_dirty(changes.settings_dirty);
        if changes.tool || changes.tool_config {
            self.slider_preview_size = None;
            self.redraw_control();
            self.sync_cursor();
        }
    }

    fn select_color(&mut self, color: &str) {
        let changes = self.controller.set_tool_color(color);
        self.sync_settings_if_dirty(changes.settings_dirty);
        if changes.tool_config {
            self.redraw_control();
        }
    }

    fn set_tool_size(&mut self, size: f64) {
        let changes = self.controller.set_tool_size(size);
        self.sync_settings_if_dirty(changes.settings_dirty);
        if changes.tool_config {
            self.redraw_control();
            self.sync_cursor();
        }
    }

    fn show_control_panel(&mut self) {
        self.destroy_floating();
        self.shell_geom.show_control_panel();
        self.ensure_control_surface();
    }

    fn minimize_to_floating(&mut self) {
        self.shell_geom.minimize_to_floating();
        self.destroy_control();
        self.ensure_floating_surface();
    }

    fn restore_control_panel(&mut self) {
        self.shell_geom.restore_control_panel();
        self.destroy_floating();
        self.ensure_control_surface();
    }

    fn destroy_control(&mut self) {
        if let Some(ctrl) = self.control.take() {
            if let Some(vp) = ctrl.viewport {
                vp.destroy();
            }
            if let Some(fs) = ctrl.fractional_scale {
                fs.destroy();
            }
            drop(ctrl.layer);
        }
        self.control_hovered = None;
        self.control_pressed = None;
        self.control_drag = None;
        self.slider_dragging = false;
        self.slider_preview_size = None;
    }

    fn destroy_floating(&mut self) {
        if let Some(fl) = self.floating.take() {
            if let Some(vp) = fl.viewport {
                vp.destroy();
            }
            if let Some(fs) = fl.fractional_scale {
                fs.destroy();
            }
            drop(fl.layer);
        }
        self.floating_drag = None;
    }

    fn ensure_control_surface(&mut self) {
        if let Some(ctrl) = &self.control {
            ctrl.layer.set_margin(
                self.shell_geom.control_y.round() as i32,
                0,
                0,
                self.shell_geom.control_x.round() as i32,
            );
            ctrl.surface().commit();
            self.redraw_control();
            return;
        }

        let primary_output = self.overlays.first().map(|o| &o.output);
        let scale = self.overlays.first().map_or(1.0, |o| o.scale);
        let layout = ControlPanelLayout::compute(
            self.shell_geom.screen_height,
            self.shell_geom.scroll_offset,
        );
        let width = layout.panel_width.round() as u32;
        let height = layout.panel_height.round() as u32;

        let wl_surface = self.compositor_state.create_surface(&self.qh);
        let viewport = self
            .viewporter
            .as_ref()
            .map(|vp| vp.get_viewport(&wl_surface, &self.qh, ()));
        let fractional_scale = self
            .fractional_scale_manager
            .as_ref()
            .map(|fsm| fsm.get_fractional_scale(&wl_surface, &self.qh, SurfaceRole::Control));

        let layer = self.layer_shell.create_layer_surface(
            &self.qh,
            wl_surface,
            Layer::Overlay,
            Some("magicscribe-control"),
            primary_output,
        );
        layer.set_anchor(Anchor::TOP | Anchor::LEFT);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::OnDemand);
        layer.set_size(width, height);
        layer.set_margin(
            self.shell_geom.control_y.round() as i32,
            0,
            0,
            self.shell_geom.control_x.round() as i32,
        );

        // Input region strictly covers the dark pill (excluding outer 12px transparent margin).
        if let Ok(region) = Region::new(&self.compositor_state) {
            region.add(
                layout.surface_rect.x.round() as i32,
                layout.surface_rect.y.round() as i32,
                layout.surface_rect.w.round().max(1.0) as i32,
                layout.surface_rect.h.round().max(1.0) as i32,
            );
            layer
                .wl_surface()
                .set_input_region(Some(region.wl_region()));
        }
        layer.commit();

        let phys_w = (f64::from(width) * scale).ceil().max(1.0) as usize;
        let phys_h = (f64::from(height) * scale).ceil().max(1.0) as usize;
        let Ok(pool) = SlotPool::new(phys_w * phys_h * 4 * 2, &self.shm) else {
            warn!("Impossibile allocare SlotPool per ControlPanel");
            return;
        };

        self.control = Some(ControlSurface {
            layer,
            viewport,
            fractional_scale,
            scale,
            width,
            height,
            configured: false,
            pool,
            pixmap: None,
        });
    }

    fn ensure_floating_surface(&mut self) {
        if let Some(fl) = &self.floating {
            fl.layer.set_margin(
                self.shell_geom.floating_y.round() as i32,
                0,
                0,
                self.shell_geom.floating_x.round() as i32,
            );
            fl.surface().commit();
            self.redraw_floating();
            return;
        }

        let primary_output = self.overlays.first().map(|o| &o.output);
        let scale = self.overlays.first().map_or(1.0, |o| o.scale);
        let side = FLOATING_SIZE.round() as u32;

        let wl_surface = self.compositor_state.create_surface(&self.qh);
        let viewport = self
            .viewporter
            .as_ref()
            .map(|vp| vp.get_viewport(&wl_surface, &self.qh, ()));
        let fractional_scale = self
            .fractional_scale_manager
            .as_ref()
            .map(|fsm| fsm.get_fractional_scale(&wl_surface, &self.qh, SurfaceRole::Floating));

        let layer = self.layer_shell.create_layer_surface(
            &self.qh,
            wl_surface,
            Layer::Overlay,
            Some("magicscribe-floating"),
            primary_output,
        );
        layer.set_anchor(Anchor::TOP | Anchor::LEFT);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.set_size(side, side);
        layer.set_margin(
            self.shell_geom.floating_y.round() as i32,
            0,
            0,
            self.shell_geom.floating_x.round() as i32,
        );
        layer.commit();

        let phys = (f64::from(side) * scale).ceil().max(1.0) as usize;
        let Ok(pool) = SlotPool::new(phys * phys * 4 * 2, &self.shm) else {
            warn!("Impossibile allocare SlotPool per FloatingPalette");
            return;
        };

        self.floating = Some(FloatingSurface {
            layer,
            viewport,
            fractional_scale,
            scale,
            configured: false,
            pool,
            pixmap: None,
        });
    }

    fn ensure_overlay_for_output(&mut self, output: wl_output::WlOutput) {
        let Some(info) = self.output_state.info(&output) else {
            return;
        };
        let output_id = info.id;
        let (origin, width, height, scale) = extract_output_geometry(&info);

        if let Some(existing) = self.overlays.iter_mut().find(|o| o.output_id == output_id) {
            existing.logical_origin = origin;
            if width > 0 && height > 0 {
                existing.logical_width = width;
                existing.logical_height = height;
            }
            if existing.fractional_scale.is_none() {
                existing.scale = scale;
            }
            existing.canvas.set_geometry(
                existing.logical_origin,
                f64::from(existing.logical_width),
                f64::from(existing.logical_height),
                existing.scale,
            );
            if existing.configured {
                self.redraw_overlay_by_id(output_id, true);
            }
            return;
        }

        let wl_surface = self.compositor_state.create_surface(&self.qh);
        let viewport = self
            .viewporter
            .as_ref()
            .map(|vp| vp.get_viewport(&wl_surface, &self.qh, ()));
        let fractional_scale = self.fractional_scale_manager.as_ref().map(|fsm| {
            fsm.get_fractional_scale(&wl_surface, &self.qh, SurfaceRole::Overlay(output_id))
        });

        let layer = self.layer_shell.create_layer_surface(
            &self.qh,
            wl_surface,
            Layer::Top,
            Some("magicscribe-overlay"),
            Some(&output),
        );
        layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.set_size(0, 0);

        if !self.controller.is_drawing_active()
            && let Ok(empty) = Region::new(&self.compositor_state)
        {
            layer.wl_surface().set_input_region(Some(empty.wl_region()));
        }
        layer.commit();

        let lw = width.max(1);
        let lh = height.max(1);
        let canvas = CanvasLayer::new(origin, f64::from(lw), f64::from(lh), scale);

        self.overlays.push(OverlayView {
            output_id,
            output,
            layer,
            viewport,
            fractional_scale,
            scale,
            logical_origin: origin,
            logical_width: lw,
            logical_height: lh,
            configured: false,
            canvas,
            pool: None,
            tiny_pool: None,
            frame_pixmap: None,
            last_live_bounds: None,
            has_full_buffer: false,
        });
    }

    fn sync_primary_screen_size(&mut self) {
        if let Some(first) = self.overlays.first() {
            let w = f64::from(first.logical_width.max(PANEL_WIDTH as u32));
            let h = f64::from(first.logical_height.max(160));
            self.shell_geom.set_screen_size(w, h);
        }
    }

    fn sync_all_overlay_input_regions(&self) {
        let active = self.controller.is_drawing_active();
        for ov in &self.overlays {
            if active {
                ov.surface().set_input_region(None);
            } else if let Ok(empty) = Region::new(&self.compositor_state) {
                ov.surface().set_input_region(Some(empty.wl_region()));
            }
            ov.surface().commit();
        }
    }

    fn redraw_all_overlays(&mut self, full_damage: bool) {
        let ids: Vec<u32> = self.overlays.iter().map(|o| o.output_id).collect();
        for id in ids {
            self.redraw_overlay_by_id(id, full_damage);
        }
    }

    fn redraw_overlay_by_id(&mut self, output_id: u32, full_damage: bool) {
        let Some(ov) = self.overlays.iter_mut().find(|o| o.output_id == output_id) else {
            return;
        };
        if !ov.configured {
            return;
        }

        let has_visible_content = self.controller.is_visible()
            && (!self.controller.strokes().is_empty() || self.current_stroke.is_some());

        if !has_visible_content {
            // Attach a tiny 1x1 transparent buffer stretched via wp_viewport: ~4 bytes shm!
            ov.release_heavy_buffers();
            let pool = match ov.tiny_pool.as_mut() {
                Some(p) => p,
                None => match SlotPool::new(64, &self.shm) {
                    Ok(p) => ov.tiny_pool.insert(p),
                    Err(_) => return,
                },
            };
            let Ok((buffer, canvas)) = pool.create_buffer(1, 1, 4, wl_shm::Format::Argb8888) else {
                return;
            };
            canvas.fill(0);
            if let Some(vp) = &ov.viewport {
                vp.set_destination(ov.logical_width as i32, ov.logical_height as i32);
            } else {
                ov.surface().set_buffer_scale(1);
            }
            let _ = buffer.attach_to(ov.surface());
            ov.surface().damage_buffer(0, 0, 1, 1);
            ov.surface().commit();
            ov.last_live_bounds = None;
            return;
        }

        let (phys_w, phys_h) = ov.physical_size();
        let byte_size = (phys_w as usize) * (phys_h as usize) * 4;
        let pool = match ov.pool.as_mut() {
            Some(p) => p,
            None => match SlotPool::new(byte_size * 2, &self.shm) {
                Ok(p) => ov.pool.insert(p),
                Err(err) => {
                    warn!("Impossibile allocare SlotPool overlay {phys_w}x{phys_h}: {err}");
                    return;
                }
            },
        };
        let Ok((buffer, shm_bytes)) = pool.create_buffer(
            phys_w as i32,
            phys_h as i32,
            (phys_w * 4) as i32,
            wl_shm::Format::Argb8888,
        ) else {
            return;
        };

        let needs_new_pm = ov
            .frame_pixmap
            .as_ref()
            .is_none_or(|pm| pm.width() != phys_w || pm.height() != phys_h);
        if needs_new_pm {
            ov.frame_pixmap = Pixmap::new(phys_w, phys_h);
        }
        let Some(pixmap) = ov.frame_pixmap.as_mut() else {
            return;
        };

        ov.canvas.compose_frame(
            &mut pixmap.as_mut(),
            self.controller.strokes(),
            self.current_stroke.as_ref(),
            self.controller.is_visible(),
        );
        write_pixmap_to_shm(pixmap, shm_bytes);

        if let Some(vp) = &ov.viewport {
            ov.surface().set_buffer_scale(1);
            vp.set_destination(ov.logical_width as i32, ov.logical_height as i32);
        } else {
            ov.surface()
                .set_buffer_scale(ov.scale.round().max(1.0) as i32);
        }

        let _ = buffer.attach_to(ov.surface());

        // Partial buffer damage during live drawing!
        let live_bounds = self.current_stroke.as_ref().and_then(stroke_bounds);
        if !full_damage
            && ov.has_full_buffer
            && let Some(cur_b) = live_bounds
        {
            let dirty = match ov.last_live_bounds {
                Some(prev) => prev.union(cur_b),
                None => cur_b,
            };
            let local_x = ((dirty.x - ov.logical_origin.x) * ov.scale).floor() as i32;
            let local_y = ((dirty.y - ov.logical_origin.y) * ov.scale).floor() as i32;
            let local_x2 = ((dirty.x + dirty.w - ov.logical_origin.x) * ov.scale).ceil() as i32;
            let local_y2 = ((dirty.y + dirty.h - ov.logical_origin.y) * ov.scale).ceil() as i32;
            let dx = local_x.clamp(0, phys_w as i32);
            let dy = local_y.clamp(0, phys_h as i32);
            let dw = (local_x2.clamp(0, phys_w as i32) - dx).max(1);
            let dh = (local_y2.clamp(0, phys_h as i32) - dy).max(1);
            ov.surface().damage_buffer(dx, dy, dw, dh);
        } else {
            ov.surface()
                .damage_buffer(0, 0, phys_w as i32, phys_h as i32);
        }

        ov.has_full_buffer = true;
        ov.last_live_bounds = live_bounds;
        ov.surface().commit();
    }

    fn current_pulse_alpha(&self) -> f32 {
        if !self.controller.is_drawing_active() {
            return 1.0;
        }
        let elapsed = self.pulse_origin.elapsed().as_secs_f64();
        let phase = (elapsed / PULSE_PERIOD_SECS) * std::f64::consts::TAU;
        // Smooth sine between 0.55 and 1.0 (matching StatusIndicator.qml)
        let norm = 0.5 - 0.5 * phase.cos();
        (0.55 + 0.45 * norm) as f32
    }

    fn arm_pulse_timer(&mut self) {
        if self.pulse_timer_armed || !self.controller.is_drawing_active() {
            return;
        }
        self.pulse_timer_armed = true;
        let _ = self.loop_handle.insert_source(
            Timer::from_duration(Duration::from_millis(33)),
            |_, _, app: &mut WaylandApp| {
                if !app.controller.is_drawing_active() || app.exit {
                    app.pulse_timer_armed = false;
                    return TimeoutAction::Drop;
                }
                app.redraw_control();
                app.redraw_floating();
                TimeoutAction::ToDuration(Duration::from_millis(33))
            },
        );
    }

    fn redraw_control(&mut self) {
        let pulse_alpha = self.current_pulse_alpha();
        let Some(ctrl) = self.control.as_mut() else {
            return;
        };
        if !ctrl.configured {
            return;
        }

        let layout = ControlPanelLayout::compute(
            self.shell_geom.screen_height,
            self.shell_geom.scroll_offset,
        );
        let scale = ctrl.scale;
        let phys_w = (f64::from(ctrl.width) * scale).ceil().max(1.0) as u32;
        let phys_h = (f64::from(ctrl.height) * scale).ceil().max(1.0) as u32;

        let Ok((buffer, shm_bytes)) = ctrl.pool.create_buffer(
            phys_w as i32,
            phys_h as i32,
            (phys_w * 4) as i32,
            wl_shm::Format::Argb8888,
        ) else {
            return;
        };

        let needs_new_pm = ctrl
            .pixmap
            .as_ref()
            .is_none_or(|pm| pm.width() != phys_w || pm.height() != phys_h);
        if needs_new_pm {
            ctrl.pixmap = Pixmap::new(phys_w, phys_h);
        }
        let Some(pixmap) = ctrl.pixmap.as_mut() else {
            return;
        };

        let cfg = self.controller.current_config();
        let display_size = self.slider_preview_size.map(f64::from).unwrap_or(cfg.size);
        let state = ControlRenderState {
            drawing_active: self.controller.is_drawing_active(),
            annotations_visible: self.controller.is_visible(),
            can_undo: self.controller.can_undo(),
            can_redo: self.controller.can_redo(),
            current_tool: cfg.tool_type,
            current_color: &cfg.color,
            current_size: display_size,
            color_available: cfg.tool_type.spec().supports_color(),
            hovered: self.control_hovered,
            pressed: self.control_pressed,
            pulse_alpha,
        };

        self.chrome_renderer.render_control_panel(
            &mut pixmap.as_mut(),
            &layout,
            &state,
            scale as f32,
        );
        write_pixmap_to_shm(pixmap, shm_bytes);

        if let Some(vp) = &ctrl.viewport {
            ctrl.surface().set_buffer_scale(1);
            vp.set_destination(ctrl.width as i32, ctrl.height as i32);
        } else {
            ctrl.surface()
                .set_buffer_scale(scale.round().max(1.0) as i32);
        }

        let _ = buffer.attach_to(ctrl.surface());
        ctrl.surface()
            .damage_buffer(0, 0, phys_w as i32, phys_h as i32);
        ctrl.surface().commit();

        if !self.started_logged {
            self.started_logged = true;
            info!("Applicazione avviata con shell e overlay Wayland SCTK");
        }
    }

    fn redraw_floating(&mut self) {
        let pulse_alpha = self.current_pulse_alpha();
        let Some(fl) = self.floating.as_mut() else {
            return;
        };
        if !fl.configured {
            return;
        }
        let side = FLOATING_SIZE.round() as u32;
        let scale = fl.scale;
        let phys = (f64::from(side) * scale).ceil().max(1.0) as u32;

        let Ok((buffer, shm_bytes)) = fl.pool.create_buffer(
            phys as i32,
            phys as i32,
            (phys * 4) as i32,
            wl_shm::Format::Argb8888,
        ) else {
            return;
        };

        let needs_new_pm = fl
            .pixmap
            .as_ref()
            .is_none_or(|pm| pm.width() != phys || pm.height() != phys);
        if needs_new_pm {
            fl.pixmap = Pixmap::new(phys, phys);
        }
        let Some(pixmap) = fl.pixmap.as_mut() else {
            return;
        };

        let state = FloatingRenderState {
            drawing_active: self.controller.is_drawing_active(),
            pulse_alpha,
        };
        self.chrome_renderer
            .render_floating_palette(&mut pixmap.as_mut(), state, scale as f32);
        write_pixmap_to_shm(pixmap, shm_bytes);

        if let Some(vp) = &fl.viewport {
            fl.surface().set_buffer_scale(1);
            vp.set_destination(side as i32, side as i32);
        } else {
            fl.surface().set_buffer_scale(scale.round().max(1.0) as i32);
        }

        let _ = buffer.attach_to(fl.surface());
        fl.surface().damage_buffer(0, 0, phys as i32, phys as i32);
        fl.surface().commit();
    }

    fn surface_role(&self, surface: &wl_surface::WlSurface) -> Option<SurfaceRole> {
        if let Some(ctrl) = &self.control
            && ctrl.surface() == surface
        {
            return Some(SurfaceRole::Control);
        }
        if let Some(fl) = &self.floating
            && fl.surface() == surface
        {
            return Some(SurfaceRole::Floating);
        }
        for ov in &self.overlays {
            if ov.surface() == surface {
                return Some(SurfaceRole::Overlay(ov.output_id));
            }
        }
        None
    }

    fn sync_cursor(&mut self) {
        let (Some(pointer), Some(serial), Some(surface)) = (
            self.pointer.as_ref(),
            self.last_pointer_enter_serial,
            self.pointer_surface.clone(),
        ) else {
            return;
        };

        let desired = match self.surface_role(&surface) {
            Some(SurfaceRole::Overlay(output_id)) => {
                if !self.controller.is_drawing_active() {
                    CursorKey::Shape(CursorShape::Default)
                } else if self.controller.current_tool() == ToolType::Eraser {
                    let scale = self
                        .overlays
                        .iter()
                        .find(|o| o.output_id == output_id)
                        .map_or(1.0, |o| o.scale);
                    let size = self.controller.current_config().size;
                    CursorKey::Eraser {
                        size_tenths: (size * 10.0).round() as u32,
                        scale_int: scale.ceil().max(1.0) as u32,
                    }
                } else {
                    CursorKey::Shape(CursorShape::Crosshair)
                }
            }
            Some(SurfaceRole::Floating) => CursorKey::Shape(CursorShape::Pointer),
            Some(SurfaceRole::Control) => match self.control_hovered {
                Some(ControlHitTarget::SurfaceBackground) | None => {
                    CursorKey::Shape(CursorShape::Default)
                }
                Some(_) => CursorKey::Shape(CursorShape::Pointer),
            },
            None => return,
        };

        if self.last_cursor_key.as_ref() == Some(&desired) {
            return;
        }
        self.last_cursor_key = Some(desired.clone());

        match desired {
            CursorKey::Shape(shape) => {
                if let Some(dev) = &self.cursor_shape_device {
                    dev.set_shape(serial, shape);
                }
            }
            CursorKey::Eraser {
                size_tenths,
                scale_int,
            } => {
                let img = create_eraser_cursor(f64::from(size_tenths) / 10.0, f64::from(scale_int));
                let w = img.pixmap.width();
                let h = img.pixmap.height();
                let bytes = (w as usize) * (h as usize) * 4;
                let pool = match self.cursor_pool.as_mut() {
                    Some(p) => p,
                    None => match SlotPool::new(bytes.max(16384), &self.shm) {
                        Ok(p) => self.cursor_pool.insert(p),
                        Err(_) => return,
                    },
                };
                if let Ok((buffer, shm_bytes)) =
                    pool.create_buffer(w as i32, h as i32, (w * 4) as i32, wl_shm::Format::Argb8888)
                {
                    write_pixmap_to_shm(&img.pixmap, shm_bytes);
                    self.cursor_surface
                        .set_buffer_scale(img.buffer_scale as i32);
                    let _ = buffer.attach_to(&self.cursor_surface);
                    self.cursor_surface.damage_buffer(0, 0, w as i32, h as i32);
                    self.cursor_surface.commit();
                    pointer.set_cursor(
                        serial,
                        Some(&self.cursor_surface),
                        img.hotspot_x,
                        img.hotspot_y,
                    );
                }
            }
        }
    }

    fn apply_control_drag_step(&mut self) {
        let Some(drag) = self.control_drag.as_mut() else {
            return;
        };
        let (dx, dy) = drag.pending_delta;
        if dx.abs() < 0.5 && dy.abs() < 0.5 {
            return;
        }
        drag.pending_delta = (0.0, 0.0);
        drag.frame_pending = true;
        let nx = self.shell_geom.control_x + dx.round();
        let ny = self.shell_geom.control_y + dy.round();
        self.shell_geom.move_control_to(nx, ny);
        if let Some(ctrl) = &self.control {
            ctrl.layer.set_margin(
                self.shell_geom.control_y.round() as i32,
                0,
                0,
                self.shell_geom.control_x.round() as i32,
            );
            ctrl.surface()
                .frame(&self.qh, FrameCallbackData(ctrl.surface().clone()));
            ctrl.surface().commit();
        }
    }

    fn apply_floating_drag_step(&mut self) {
        let Some(drag) = self.floating_drag.as_mut() else {
            return;
        };
        let (dx, dy) = drag.pending_delta;
        if dx.abs() < 0.5 && dy.abs() < 0.5 {
            return;
        }
        drag.pending_delta = (0.0, 0.0);
        drag.frame_pending = true;
        let nx = self.shell_geom.floating_x + dx.round();
        let ny = self.shell_geom.floating_y + dy.round();
        self.shell_geom.move_floating_to(nx, ny);
        if let Some(fl) = &self.floating {
            fl.layer.set_margin(
                self.shell_geom.floating_y.round() as i32,
                0,
                0,
                self.shell_geom.floating_x.round() as i32,
            );
            fl.surface()
                .frame(&self.qh, FrameCallbackData(fl.surface().clone()));
            fl.surface().commit();
        }
    }

    fn handle_control_pointer(&mut self, event: &PointerEvent) {
        let layout = ControlPanelLayout::compute(
            self.shell_geom.screen_height,
            self.shell_geom.scroll_offset,
        );
        let (x, y) = event.position;
        match event.kind {
            PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                if self.slider_dragging {
                    let val = layout.slider_value_for_x(x);
                    if self.slider_preview_size != Some(val) {
                        self.slider_preview_size = Some(val);
                        self.redraw_control();
                    }
                    return;
                }
                if let Some(drag) = self.control_drag.as_mut() {
                    let dx = x - drag.press_x;
                    let dy = y - drag.press_y;
                    if !drag.dragging && dx.hypot(dy) >= DRAG_THRESHOLD_PX {
                        drag.dragging = true;
                    }
                    if drag.dragging {
                        drag.pending_delta = (dx, dy);
                        if !drag.frame_pending {
                            self.apply_control_drag_step();
                        }
                    }
                    return;
                }
                let hit = layout.hit_test(x, y);
                if hit != self.control_hovered {
                    self.control_hovered = hit;
                    self.redraw_control();
                    self.sync_cursor();
                }
            }
            PointerEventKind::Leave { .. } => {
                if !self.slider_dragging && self.control_drag.is_none() {
                    self.control_hovered = None;
                    self.control_pressed = None;
                    self.redraw_control();
                }
            }
            PointerEventKind::Press {
                button: BTN_LEFT, ..
            } => {
                let hit = layout.hit_test(x, y);
                self.control_pressed = hit;
                match hit {
                    Some(ControlHitTarget::Logo) => {
                        self.control_drag = Some(DragSession {
                            press_x: x,
                            press_y: y,
                            dragging: false,
                            frame_pending: false,
                            pending_delta: (0.0, 0.0),
                        });
                    }
                    Some(ControlHitTarget::SizeSlider) => {
                        self.slider_dragging = true;
                        let val = layout.slider_value_for_x(x);
                        self.slider_preview_size = Some(val);
                    }
                    _ => {}
                }
                self.redraw_control();
            }
            PointerEventKind::Release {
                button: BTN_LEFT, ..
            } => {
                if self.slider_dragging {
                    self.slider_dragging = false;
                    self.control_pressed = None;
                    let final_val = self
                        .slider_preview_size
                        .take()
                        .unwrap_or_else(|| layout.slider_value_for_x(x));
                    self.set_tool_size(f64::from(final_val));
                    return;
                }
                if let Some(drag) = self.control_drag.take() {
                    self.control_pressed = None;
                    if !drag.dragging {
                        self.minimize_to_floating();
                    } else {
                        self.redraw_control();
                    }
                    return;
                }
                let pressed = self.control_pressed.take();
                let released_on = layout.hit_test(x, y);
                if let Some(target) = pressed
                    && Some(target) == released_on
                {
                    match target {
                        ControlHitTarget::DrawingToggle => self.toggle_drawing(),
                        ControlHitTarget::Tool(tool) => self.select_tool(tool),
                        ControlHitTarget::VisibilityToggle => self.toggle_visibility(),
                        ControlHitTarget::Undo => self.undo(),
                        ControlHitTarget::Redo => self.redo(),
                        ControlHitTarget::Clear => self.clear_screen(),
                        ControlHitTarget::ColorSwatch(idx) => {
                            if self.controller.current_tool().spec().supports_color()
                                && let Some(hex) = ControlPanelLayout::color_preset(idx)
                            {
                                self.select_color(hex);
                            }
                        }
                        ControlHitTarget::Logo
                        | ControlHitTarget::SizeSlider
                        | ControlHitTarget::SurfaceBackground => {}
                    }
                } else {
                    self.redraw_control();
                }
            }
            PointerEventKind::Axis { vertical, .. }
                if layout.max_scroll > 0.0 && vertical.absolute.abs() > 0.01 =>
            {
                self.shell_geom.scroll_offset = (self.shell_geom.scroll_offset + vertical.absolute)
                    .clamp(0.0, layout.max_scroll);
                self.redraw_control();
            }
            _ => {}
        }
    }

    fn handle_floating_pointer(&mut self, event: &PointerEvent) {
        let (x, y) = event.position;
        match event.kind {
            PointerEventKind::Motion { .. } => {
                if let Some(drag) = self.floating_drag.as_mut() {
                    let dx = x - drag.press_x;
                    let dy = y - drag.press_y;
                    if !drag.dragging && dx.hypot(dy) >= DRAG_THRESHOLD_PX {
                        drag.dragging = true;
                    }
                    if drag.dragging {
                        drag.pending_delta = (dx, dy);
                        if !drag.frame_pending {
                            self.apply_floating_drag_step();
                        }
                    }
                }
            }
            PointerEventKind::Press {
                button: BTN_LEFT, ..
            } => {
                self.floating_drag = Some(DragSession {
                    press_x: x,
                    press_y: y,
                    dragging: false,
                    frame_pending: false,
                    pending_delta: (0.0, 0.0),
                });
            }
            PointerEventKind::Release {
                button: BTN_LEFT, ..
            } => {
                if let Some(drag) = self.floating_drag.take()
                    && !drag.dragging
                {
                    self.restore_control_panel();
                }
            }
            _ => {}
        }
    }

    fn handle_overlay_pointer(&mut self, output_id: u32, event: &PointerEvent) {
        let origin = self
            .overlays
            .iter()
            .find(|o| o.output_id == output_id)
            .map(|o| o.logical_origin)
            .unwrap_or(Point::new(0.0, 0.0));
        let global_pt = Point::new(event.position.0 + origin.x, event.position.1 + origin.y);

        match event.kind {
            PointerEventKind::Press {
                button: BTN_LEFT, ..
            } => {
                if !self.controller.is_drawing_active() {
                    return;
                }
                let mut stroke = self.controller.create_current_stroke();
                stroke.points.push(global_pt);
                if stroke.is_shape() {
                    stroke.points.push(global_pt);
                }
                self.current_stroke = Some(stroke);
                self.active_stroke_output = Some(output_id);
                self.redraw_all_overlays(false);
            }
            PointerEventKind::Motion { .. } => {
                let Some(stroke) = self.current_stroke.as_mut() else {
                    return;
                };
                if stroke.is_shape() {
                    if let Some(last) = stroke.points.last_mut() {
                        *last = global_pt;
                    }
                } else {
                    stroke.points.push(global_pt);
                }
                self.redraw_all_overlays(false);
            }
            PointerEventKind::Release {
                button: BTN_LEFT, ..
            } => {
                let Some(mut stroke) = self.current_stroke.take() else {
                    return;
                };
                self.active_stroke_output = None;
                if stroke.is_shape() {
                    if let Some(last) = stroke.points.last_mut() {
                        *last = global_pt;
                    }
                } else {
                    stroke.points.push(global_pt);
                }
                let changes = self.controller.finalize_stroke(stroke);
                if changes.history {
                    for ov in &mut self.overlays {
                        ov.canvas.mark_history_changed();
                    }
                    self.redraw_all_overlays(true);
                    self.redraw_control();
                }
            }
            _ => {}
        }
    }
}

fn extract_output_geometry(info: &OutputInfo) -> (Point, u32, u32, f64) {
    let (ox, oy) = info.logical_position.unwrap_or(info.location);
    let (w, h) = info.logical_size.unwrap_or_else(|| {
        info.modes
            .iter()
            .find(|m| m.current)
            .map(|m| (m.dimensions.0, m.dimensions.1))
            .unwrap_or((1920, 1080))
    });
    let scale = f64::from(info.scale_factor.max(1));
    (
        Point::new(f64::from(ox), f64::from(oy)),
        w.max(1) as u32,
        h.max(1) as u32,
        scale,
    )
}

// --- SCTK & Wayland protocol trait implementations ---

impl CompositorHandler for WaylandApp {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        let scale = f64::from(new_factor.max(1));
        match self.surface_role(surface) {
            Some(SurfaceRole::Overlay(id)) => {
                if let Some(ov) = self.overlays.iter_mut().find(|o| o.output_id == id)
                    && ov.fractional_scale.is_none()
                {
                    ov.scale = scale;
                    ov.canvas.set_geometry(
                        ov.logical_origin,
                        f64::from(ov.logical_width),
                        f64::from(ov.logical_height),
                        scale,
                    );
                    self.redraw_overlay_by_id(id, true);
                    self.sync_cursor();
                }
            }
            Some(SurfaceRole::Control) => {
                if let Some(ctrl) = self.control.as_mut()
                    && ctrl.fractional_scale.is_none()
                {
                    ctrl.scale = scale;
                    self.redraw_control();
                }
            }
            Some(SurfaceRole::Floating) => {
                if let Some(fl) = self.floating.as_mut()
                    && fl.fractional_scale.is_none()
                {
                    fl.scale = scale;
                    self.redraw_floating();
                }
            }
            None => {}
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
        match self.surface_role(surface) {
            Some(SurfaceRole::Control) => {
                if let Some(drag) = self.control_drag.as_mut() {
                    drag.frame_pending = false;
                }
                self.apply_control_drag_step();
            }
            Some(SurfaceRole::Floating) => {
                if let Some(drag) = self.floating_drag.as_mut() {
                    drag.frame_pending = false;
                }
                self.apply_floating_drag_step();
            }
            _ => {}
        }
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
        self.ensure_overlay_for_output(output);
        self.sync_primary_screen_size();
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        self.ensure_overlay_for_output(output);
        self.sync_primary_screen_size();
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        self.overlays.retain(|ov| ov.output != output);
        self.sync_primary_screen_size();
    }
}

impl LayerShellHandler for WaylandApp {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, layer: &LayerSurface) {
        if let Some(ctrl) = &self.control
            && &ctrl.layer == layer
        {
            self.destroy_control();
            self.exit = true;
            return;
        }
        if let Some(fl) = &self.floating
            && &fl.layer == layer
        {
            self.destroy_floating();
            return;
        }
        self.overlays.retain(|ov| &ov.layer != layer);
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        if let Some(ctrl) = self.control.as_mut()
            && &ctrl.layer == layer
        {
            if configure.new_size.0 > 0 {
                ctrl.width = configure.new_size.0;
            }
            if configure.new_size.1 > 0 {
                ctrl.height = configure.new_size.1;
            }
            ctrl.configured = true;
            self.redraw_control();
            return;
        }
        if let Some(fl) = self.floating.as_mut()
            && &fl.layer == layer
        {
            fl.configured = true;
            self.redraw_floating();
            return;
        }
        if let Some(ov) = self.overlays.iter_mut().find(|o| &o.layer == layer) {
            if configure.new_size.0 > 0 && configure.new_size.1 > 0 {
                ov.logical_width = configure.new_size.0;
                ov.logical_height = configure.new_size.1;
            }
            ov.canvas.set_geometry(
                ov.logical_origin,
                f64::from(ov.logical_width),
                f64::from(ov.logical_height),
                ov.scale,
            );
            ov.configured = true;
            let id = ov.output_id;
            self.sync_primary_screen_size();
            self.redraw_overlay_by_id(id, true);
        }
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
            match event.kind {
                PointerEventKind::Enter { serial } => {
                    self.last_pointer_enter_serial = Some(serial);
                    self.pointer_surface = Some(event.surface.clone());
                    self.pointer_pos = event.position;
                    self.last_cursor_key = None;
                }
                PointerEventKind::Leave { .. } => {
                    if self.pointer_surface.as_ref() == Some(&event.surface) {
                        self.pointer_surface = None;
                        self.last_cursor_key = None;
                    }
                }
                PointerEventKind::Motion { .. } => {
                    self.pointer_pos = event.position;
                }
                _ => {}
            }

            match self.surface_role(&event.surface) {
                Some(SurfaceRole::Control) => self.handle_control_pointer(event),
                Some(SurfaceRole::Floating) => self.handle_floating_pointer(event),
                Some(SurfaceRole::Overlay(id)) => self.handle_overlay_pointer(id, event),
                None => {}
            }

            if matches!(event.kind, PointerEventKind::Enter { .. }) {
                self.sync_cursor();
            }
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
        let ctrl = self.modifiers.ctrl;
        let shift = self.modifiers.shift;
        let alt = self.modifiers.alt;

        // Always-active local control panel shortcuts: Ctrl+M (minimize), Ctrl+Q (quit)
        if ctrl && !shift && !alt {
            if matches!(event.keysym, Keysym::m | Keysym::M) {
                self.minimize_to_floating();
                return;
            }
            if matches!(event.keysym, Keysym::q | Keysym::Q) {
                self.exit = true;
                return;
            }
        }

        // Fallback shortcuts when XDG GlobalShortcuts Portal is inactive
        if !self.global_shortcuts_active && !alt {
            match (event.keysym, ctrl, shift) {
                (Keysym::F9, false, false) => self.toggle_drawing(),
                (Keysym::F9, true, true) => self.toggle_visibility(),
                (Keysym::F9, false, true) => self.clear_screen(),
                (Keysym::F8, false, false) => self.undo(),
                (Keysym::F8, false, true) => self.redo(),
                _ => {}
            }
        }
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
        &mut self.shm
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
        let factor = (f64::from(scale) / 120.0).max(1.0 / 120.0);
        match *role {
            SurfaceRole::Overlay(id) => {
                if let Some(ov) = state.overlays.iter_mut().find(|o| o.output_id == id)
                    && (ov.scale - factor).abs() > 1e-4
                {
                    ov.scale = factor;
                    ov.canvas.set_geometry(
                        ov.logical_origin,
                        f64::from(ov.logical_width),
                        f64::from(ov.logical_height),
                        factor,
                    );
                    ov.release_heavy_buffers();
                    state.redraw_overlay_by_id(id, true);
                    state.sync_cursor();
                }
            }
            SurfaceRole::Control => {
                if let Some(ctrl) = state.control.as_mut()
                    && (ctrl.scale - factor).abs() > 1e-4
                {
                    ctrl.scale = factor;
                    state.redraw_control();
                }
            }
            SurfaceRole::Floating => {
                if let Some(fl) = state.floating.as_mut()
                    && (fl.scale - factor).abs() > 1e-4
                {
                    fl.scale = factor;
                    state.redraw_floating();
                }
            }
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
