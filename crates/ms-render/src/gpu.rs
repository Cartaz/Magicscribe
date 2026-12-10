//! GPU-accelerated stroke rasterizer and per-monitor canvas cache powered by `wgpu` (Vulkan).
//!
//! Renders all six MagicScribe tools (`Pen`, `Smooth`, `Eraser`, `Line`, `Rect`, `Circle`) in
//! 1× analytical SDF anti-aliasing with per-stroke monotonic depth bands (`CompareFunction::Greater`)
//! so overlapping segments within a stroke blend once where they are fully covered (only the
//! anti-aliased fringe where two segments meet can blend twice, about 0.3/255 on average),
//! scissored in-place updates (`LoadOp::Load`) without MSAA or scratch textures, single-submit
//! `sync_and_present`, and full texture release on clear/drop.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bytemuck::{Pod, Zeroable};
use ms_core::smooth::build_smooth_geometry;
use ms_core::{Point, Stroke, ToolType, UNDO_MAX_DEPTH};
use raw_window_handle::{
    RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle,
};
use tracing::{error, info, warn};

use crate::pixels::PxRect;
use crate::stroke_renderer::{LogicalRect, parse_hex_color, stroke_bounds};

const CANVAS_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;
const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth16Unorm;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Uniforms {
    inv_viewport: [f32; 2],
    scale: f32,
    _pad0: f32,
    origin: [f32; 2],
    _pad1: [f32; 2],
}

/// Compact 32-byte GPU primitive instance in global logical coordinates.
/// - `radius >= 0.0`: round-cap capsule from `(ax, ay)` to `(bx, by)` with logical half-width `radius`.
/// - `radius < 0.0`: sharp axis-aligned mitered bar `[ax..bx] x [ay..by]` (for `ToolType::Rect`).
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct PrimInstance {
    ax: f32,
    ay: f32,
    bx: f32,
    by: f32,
    radius: f32,
    z_base: f32,
    z_span: f32,
    /// Packed straight RGBA8 (`r | (g << 8) | (b << 16) | (a << 24)`).
    color_rgba8: u32,
}

const STROKE_SHADER: &str = r#"
struct Uniforms {
    inv_viewport: vec2<f32>,
    scale: f32,
    _pad0: f32,
    origin: vec2<f32>,
    _pad1: vec2<f32>,
};

@group(0) @binding(0) var<uniform> u: Uniforms;

struct VsIn {
    @location(0) ax: f32,
    @location(1) ay: f32,
    @location(2) bx: f32,
    @location(3) by: f32,
    @location(4) radius: f32,
    @location(5) z_base: f32,
    @location(6) z_span: f32,
    @location(7) color_rgba8: u32,
};

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) @interpolate(flat) a: vec2<f32>,
    @location(1) @interpolate(flat) b: vec2<f32>,
    @location(2) @interpolate(flat) color: vec4<f32>,
    @location(3) @interpolate(flat) params: vec3<f32>,
};

struct FsOut {
    @location(0) color: vec4<f32>,
    @builtin(frag_depth) depth: f32,
};

@vertex
fn vs_main(@builtin(vertex_index) vi: u32, inst: VsIn) -> VsOut {
    let corners = array<vec2<f32>, 6>(
        vec2<f32>(-1.0, -1.0), vec2<f32>(1.0, -1.0), vec2<f32>(-1.0, 1.0),
        vec2<f32>(1.0, -1.0), vec2<f32>(1.0, 1.0), vec2<f32>(-1.0, 1.0),
    );
    let c = corners[vi];
    let a = (vec2<f32>(inst.ax, inst.ay) - u.origin) * u.scale;
    let b = (vec2<f32>(inst.bx, inst.by) - u.origin) * u.scale;

    var p: vec2<f32>;
    var r_out: f32;
    if inst.radius >= 0.0 {
        let r = max(inst.radius * u.scale, 0.25);
        let pad = r + 1.0;
        let d = b - a;
        let len = length(d);
        let dir = select(vec2<f32>(1.0, 0.0), d / max(len, 1e-6), len > 1e-5);
        let perp = vec2<f32>(-dir.y, dir.x);
        let mid = 0.5 * (a + b);
        let half_len = 0.5 * len + pad;
        p = mid + dir * (c.x * half_len) + perp * (c.y * pad);
        r_out = r;
    } else {
        // Exact mitered axis-aligned bar [a .. b] expanded by 1px for fractional-scale AA
        let uv = c * 0.5 + vec2<f32>(0.5, 0.5);
        p = mix(a - vec2<f32>(1.0, 1.0), b + vec2<f32>(1.0, 1.0), uv);
        r_out = -1.0;
    }

    let ndc = vec2<f32>(p.x * u.inv_viewport.x - 1.0, 1.0 - p.y * u.inv_viewport.y);
    var out: VsOut;
    out.pos = vec4<f32>(ndc, inst.z_base, 1.0);
    out.a = a;
    out.b = b;
    out.color = unpack4x8unorm(inst.color_rgba8);
    out.params = vec3<f32>(r_out, inst.z_base, inst.z_span);
    return out;
}

@fragment
fn fs_main(in: VsOut) -> FsOut {
    let p = in.pos.xy;
    var cov: f32;
    if in.params.x >= 0.0 {
        let pa = p - in.a;
        let ba = in.b - in.a;
        let denom = dot(ba, ba);
        let h = select(0.0, clamp(dot(pa, ba) / denom, 0.0, 1.0), denom > 1e-8);
        let v = pa - ba * h;
        let d2 = dot(v, v);
        let r = in.params.x;
        let r_out = r + 0.5;
        if d2 >= r_out * r_out {
            discard;
        }
        let r_in = max(r - 0.5, 0.0);
        if d2 <= r_in * r_in {
            cov = 1.0;
        } else {
            cov = clamp(r_out - sqrt(d2), 0.0, 1.0);
        }
    } else {
        let d_vec = max(in.a - p, p - in.b);
        let dist = max(d_vec.x, d_vec.y);
        cov = clamp(0.5 - dist, 0.0, 1.0);
        if cov <= 0.001 {
            discard;
        }
    }

    var out: FsOut;
    out.color = vec4<f32>(in.color.rgb * cov, in.color.a * cov);
    out.depth = in.params.y + cov * in.params.z;
    return out;
}
"#;

const BLIT_SHADER: &str = r#"
@group(0) @binding(0) var src_tex: texture_2d<f32>;

@vertex
fn vs_full(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4<f32> {
    // Fullscreen triangle covering NDC [-1..1] at z = 0.0
    let x = f32((vi & 1u) << 2u) - 1.0;
    let y = f32((vi & 2u) << 1u) - 1.0;
    return vec4<f32>(x, y, 0.0, 1.0);
}

@fragment
fn fs_blit(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let dims = vec2<i32>(textureDimensions(src_tex));
    let coord = clamp(vec2<i32>(pos.xy), vec2<i32>(0, 0), dims - vec2<i32>(1, 1));
    return textureLoad(src_tex, coord, 0);
}

@fragment
fn fs_clear() -> @location(0) vec4<f32> {
    return vec4<f32>(0.0, 0.0, 0.0, 0.0);
}
"#;

/// Shared Vulkan GPU device and precompiled pipelines reused across all monitor overlays.
pub struct GpuContext {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    uniform_bgl: wgpu::BindGroupLayout,
    tex_bgl: wgpu::BindGroupLayout,
    pipe_over: wgpu::RenderPipeline,
    pipe_clear: wgpu::RenderPipeline,
    pipe_blit_depth: wgpu::RenderPipeline,
    pipe_clear_scissor: wgpu::RenderPipeline,
    pipe_blit_1x: wgpu::RenderPipeline,
    adapter_name: String,
    lost: Arc<AtomicBool>,
}

impl GpuContext {
    /// Initializes a Vulkan `wgpu` context. Returns `None` if disabled via
    /// `MAGICSCRIBE_RENDERER=cpu` or if no hardware Vulkan adapter is available.
    pub fn new() -> Option<Self> {
        if std::env::var("MAGICSCRIBE_RENDERER").is_ok_and(|v| v.eq_ignore_ascii_case("cpu")) {
            info!("Renderer CPU forzato tramite MAGICSCRIBE_RENDERER=cpu");
            return None;
        }

        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: wgpu::Backends::VULKAN,
            ..Default::default()
        });
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: None,
            force_fallback_adapter: false,
        }))
        .inspect_err(|err| warn!("Nessun adapter Vulkan disponibile, fallback CPU: {err}"))
        .ok()?;

        let info = adapter.get_info();
        if info.device_type == wgpu::DeviceType::Cpu {
            warn!(
                "Adapter Vulkan software ({}) rilevato, uso renderer CPU nativo",
                info.name
            );
            return None;
        }

        // The defaults cap textures at 8192 px; ask for what the hardware really supports.
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("magicscribe-gpu"),
            required_limits: adapter.limits(),
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            ..Default::default()
        }))
        .inspect_err(|err| warn!("Inizializzazione device Vulkan fallita, fallback CPU: {err}"))
        .ok()?;
        // wgpu panics on uncaptured errors by default, which would abort the whole app.
        device.on_uncaptured_error(Arc::new(|err| error!("Errore wgpu: {err}")));
        let lost = Arc::new(AtomicBool::new(false));
        let lost_flag = Arc::clone(&lost);
        device.set_device_lost_callback(move |reason, msg| {
            if reason != wgpu::DeviceLostReason::Destroyed {
                error!("Device Vulkan perso ({reason:?}): {msg}");
            }
            lost_flag.store(true, Ordering::Relaxed);
        });

        let stroke_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("ms-stroke"),
            source: wgpu::ShaderSource::Wgsl(STROKE_SHADER.into()),
        });
        let blit_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("ms-blit"),
            source: wgpu::ShaderSource::Wgsl(BLIT_SHADER.into()),
        });

        let uniform_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("ms-uniform-bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let tex_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("ms-tex-bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });

        let stroke_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("ms-stroke-pl"),
            bind_group_layouts: &[&uniform_bgl],
            push_constant_ranges: &[],
        });
        let blit_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("ms-blit-pl"),
            bind_group_layouts: &[&tex_bgl],
            push_constant_ranges: &[],
        });
        let empty_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("ms-empty-pl"),
            bind_group_layouts: &[],
            push_constant_ranges: &[],
        });

        let instance_layout = wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<PrimInstance>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &wgpu::vertex_attr_array![
                0 => Float32,
                1 => Float32,
                2 => Float32,
                3 => Float32,
                4 => Float32,
                5 => Float32,
                6 => Float32,
                7 => Uint32
            ],
        };

        let make_stroke_pipe = |label: &str, blend: wgpu::BlendState| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(&stroke_pl),
                vertex: wgpu::VertexState {
                    module: &stroke_shader,
                    entry_point: Some("vs_main"),
                    buffers: std::slice::from_ref(&instance_layout),
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &stroke_shader,
                    entry_point: Some("fs_main"),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: CANVAS_FORMAT,
                        blend: Some(blend),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: Default::default(),
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: DEPTH_FORMAT,
                    depth_write_enabled: true,
                    depth_compare: wgpu::CompareFunction::Greater,
                    stencil: Default::default(),
                    bias: Default::default(),
                }),
                multisample: wgpu::MultisampleState::default(),
                multiview: None,
                cache: None,
            })
        };

        let pipe_over = make_stroke_pipe("ms-over", wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING);
        let pipe_clear = make_stroke_pipe(
            "ms-clear",
            wgpu::BlendState {
                color: wgpu::BlendComponent {
                    src_factor: wgpu::BlendFactor::Zero,
                    dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                    operation: wgpu::BlendOperation::Add,
                },
                alpha: wgpu::BlendComponent {
                    src_factor: wgpu::BlendFactor::Zero,
                    dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                    operation: wgpu::BlendOperation::Add,
                },
            },
        );

        let pipe_blit_depth = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("ms-blit-depth"),
            layout: Some(&blit_pl),
            vertex: wgpu::VertexState {
                module: &blit_shader,
                entry_point: Some("vs_full"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &blit_shader,
                entry_point: Some("fs_blit"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: CANVAS_FORMAT,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: Some(wgpu::DepthStencilState {
                format: DEPTH_FORMAT,
                depth_write_enabled: false,
                depth_compare: wgpu::CompareFunction::Always,
                stencil: Default::default(),
                bias: Default::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        let pipe_clear_scissor = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("ms-clear-scissor"),
            layout: Some(&empty_pl),
            vertex: wgpu::VertexState {
                module: &blit_shader,
                entry_point: Some("vs_full"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &blit_shader,
                entry_point: Some("fs_clear"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: CANVAS_FORMAT,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: Some(wgpu::DepthStencilState {
                format: DEPTH_FORMAT,
                depth_write_enabled: false,
                depth_compare: wgpu::CompareFunction::Always,
                stencil: Default::default(),
                bias: Default::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        let pipe_blit_1x = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("ms-blit-1x"),
            layout: Some(&blit_pl),
            vertex: wgpu::VertexState {
                module: &blit_shader,
                entry_point: Some("vs_full"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &blit_shader,
                entry_point: Some("fs_blit"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: CANVAS_FORMAT,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        let adapter_name = info.name;
        info!("Renderer GPU wgpu/Vulkan attivo (1x SDF AA): {adapter_name}");

        Some(Self {
            instance,
            adapter,
            device,
            queue,
            uniform_bgl,
            tex_bgl,
            pipe_over,
            pipe_clear,
            pipe_blit_depth,
            pipe_clear_scissor,
            pipe_blit_1x,
            adapter_name,
            lost,
        })
    }

    pub fn adapter_name(&self) -> &str {
        &self.adapter_name
    }

    pub fn device(&self) -> &wgpu::Device {
        &self.device
    }

    pub fn queue(&self) -> &wgpu::Queue {
        &self.queue
    }

    pub fn format(&self) -> wgpu::TextureFormat {
        CANVAS_FORMAT
    }

    /// Whether the device is gone (GPU reset, driver crash). wgpu aborts on presenting or
    /// discarding a frame of a lost device, so callers must stop using it.
    pub fn is_lost(&self) -> bool {
        self.lost.load(Ordering::Relaxed)
    }

    /// Whether a `width`×`height` canvas fits in this device's textures.
    pub fn fits(&self, width: u32, height: u32) -> bool {
        let max = self.device.limits().max_texture_dimension_2d;
        width <= max && height <= max
    }

    /// Creates and configures a transparent premultiplied Wayland `wgpu::Surface` for a
    /// `wl_surface` on `display_ptr`.
    ///
    /// # Safety
    /// Both `display_ptr` and `surface_ptr` must remain valid for the entire lifetime of the
    /// returned `wgpu::Surface<'static>`.
    pub unsafe fn create_wayland_surface(
        &self,
        display_ptr: NonNull<c_void>,
        surface_ptr: NonNull<c_void>,
        width: u32,
        height: u32,
    ) -> Option<(wgpu::Surface<'static>, wgpu::SurfaceConfiguration)> {
        let raw_display = RawDisplayHandle::Wayland(WaylandDisplayHandle::new(display_ptr));
        let raw_window = RawWindowHandle::Wayland(WaylandWindowHandle::new(surface_ptr));
        // SAFETY: Caller guarantees `display_ptr` and `surface_ptr` outlive the returned surface.
        let surface = unsafe {
            self.instance
                .create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
                    raw_display_handle: raw_display,
                    raw_window_handle: raw_window,
                })
        }
        .inspect_err(|err| warn!("Creazione wgpu::Surface Wayland fallita: {err}"))
        .ok()?;

        let caps = surface.get_capabilities(&self.adapter);
        if !caps.formats.contains(&CANVAS_FORMAT)
            || !caps
                .alpha_modes
                .contains(&wgpu::CompositeAlphaMode::PreMultiplied)
        {
            warn!(
                "Surface Wayland non supporta Bgra8Unorm + PreMultiplied (formats={:?}, alpha={:?})",
                caps.formats, caps.alpha_modes
            );
            return None;
        }

        let present_mode = if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            wgpu::PresentMode::Mailbox
        } else if caps.present_modes.contains(&wgpu::PresentMode::Immediate) {
            wgpu::PresentMode::Immediate
        } else {
            wgpu::PresentMode::Fifo
        };

        let mut usage = wgpu::TextureUsages::RENDER_ATTACHMENT;
        if caps.usages.contains(wgpu::TextureUsages::COPY_DST) {
            usage |= wgpu::TextureUsages::COPY_DST;
        }

        let config = wgpu::SurfaceConfiguration {
            usage,
            format: CANVAS_FORMAT,
            width: width.max(1),
            height: height.max(1),
            present_mode,
            desired_maximum_frame_latency: 2,
            alpha_mode: wgpu::CompositeAlphaMode::PreMultiplied,
            view_formats: Vec::new(),
        };
        surface.configure(&self.device, &config);
        Some((surface, config))
    }

    /// Creates a standalone 1× `Bgra8Unorm` render target texture (for offscreen benchmarking/tests).
    pub fn create_offscreen_target(
        &self,
        width: u32,
        height: u32,
    ) -> (wgpu::Texture, wgpu::TextureView) {
        let tex = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("ms-offscreen-target"),
            size: wgpu::Extent3d {
                width: width.max(1),
                height: height.max(1),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: CANVAS_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = tex.create_view(&Default::default());
        (tex, view)
    }
}

struct TextureBundle {
    tex: wgpu::Texture,
    view: wgpu::TextureView,
    bg: wgpu::BindGroup,
}

impl TextureBundle {
    fn new(ctx: &GpuContext, label: &str, width: u32, height: u32) -> Self {
        let tex = ctx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: CANVAS_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = tex.create_view(&Default::default());
        let bg = ctx.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(label),
            layout: &ctx.tex_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&view),
            }],
        });
        Self { tex, view, bg }
    }
}

struct GpuLayers {
    width: u32,
    height: u32,
    committed: TextureBundle,
    base: Option<TextureBundle>,
    depth_view: wgpu::TextureView,
    _depth_tex: wgpu::Texture,
    _uniform_buf: wgpu::Buffer,
    uniform_bg: wgpu::BindGroup,
}

impl GpuLayers {
    fn new(ctx: &GpuContext, width: u32, height: u32, origin: Point, scale: f64) -> Self {
        let committed = TextureBundle::new(ctx, "ms-committed", width, height);
        let depth_tex = ctx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("ms-depth"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: DEPTH_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let depth_view = depth_tex.create_view(&Default::default());

        let uniform_buf = ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("ms-uniforms"),
            size: std::mem::size_of::<Uniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let uniform_bg = ctx.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("ms-uniform-bg"),
            layout: &ctx.uniform_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buf.as_entire_binding(),
            }],
        });

        let uniforms = Uniforms {
            inv_viewport: [2.0 / width as f32, 2.0 / height as f32],
            scale: scale as f32,
            _pad0: 0.0,
            origin: [origin.x as f32, origin.y as f32],
            _pad1: [0.0, 0.0],
        };
        ctx.queue
            .write_buffer(&uniform_buf, 0, bytemuck::bytes_of(&uniforms));

        Self {
            width,
            height,
            committed,
            base: None,
            depth_view,
            _depth_tex: depth_tex,
            _uniform_buf: uniform_buf,
            uniform_bg,
        }
    }

    fn ensure_base(&mut self, ctx: &GpuContext) {
        if self.base.is_none() {
            self.base = Some(TextureBundle::new(ctx, "ms-base", self.width, self.height));
        }
    }
}

struct StrokeEntry {
    id: u64,
    is_eraser: bool,
    bounds: Option<LogicalRect>,
    /// Logical-coordinate primitives, built lazily for strokes on this monitor and dropped on
    /// clear or freeze.
    instances: Vec<PrimInstance>,
}

/// Strokes drawn in one depth pass. Each stroke gets its own depth band, and `Depth16Unorm`
/// only has 65536 levels: 1024 strokes leave ~64 levels per stroke, enough to order strokes
/// and to keep a coverage ramp inside each one.
const STROKES_PER_DEPTH_PASS: usize = 1024;

/// Run of consecutive staged instances drawn with one pipeline.
#[derive(Clone, Copy)]
struct Batch {
    eraser: bool,
    start: u32,
    count: u32,
    /// Depth pass the run belongs to (see [`STROKES_PER_DEPTH_PASS`]).
    pass: u32,
}

/// What a staged draw puts under the strokes, inside the scissor, before drawing them.
enum Underlay<'a> {
    Nothing,
    /// Copies the given texture (the frozen `base`).
    Blit(&'a wgpu::BindGroup),
    /// Clears to transparent.
    Clear,
}

/// Per-monitor GPU raster cache of committed strokes.
pub struct GpuCanvas {
    origin: Point,
    logical_width: f64,
    logical_height: f64,
    scale: f64,
    /// Highest scale the cached meshes were built for; finer meshes stay valid at lower scales.
    tess_scale: f64,
    undo_reach: usize,

    painted: Vec<StrokeEntry>,
    base_len: usize,
    needs_full_rebuild: bool,
    layers: Option<GpuLayers>,

    /// Reusable GPU instance buffer (`(buffer, capacity_instances)`), dropped on clear.
    instance_buf: Option<(wgpu::Buffer, usize)>,
    /// Non-overlapping instance cursor within the current CommandEncoder; reset after submit.
    upload_cursor: usize,
    staging: Vec<PrimInstance>,
    batches: Vec<Batch>,

    pub strokes_rasterized: usize,
}

impl GpuCanvas {
    pub fn new(origin: Point, logical_width: f64, logical_height: f64, scale: f64) -> Self {
        Self::with_undo_reach(origin, logical_width, logical_height, scale, UNDO_MAX_DEPTH)
    }

    pub fn with_undo_reach(
        origin: Point,
        logical_width: f64,
        logical_height: f64,
        scale: f64,
        undo_reach: usize,
    ) -> Self {
        let scale = scale.max(1.0 / 120.0);
        Self {
            origin,
            logical_width,
            logical_height,
            scale,
            tess_scale: scale,
            undo_reach,
            painted: Vec::new(),
            base_len: 0,
            needs_full_rebuild: false,
            layers: None,
            instance_buf: None,
            upload_cursor: 0,
            staging: Vec::new(),
            batches: Vec::new(),
            strokes_rasterized: 0,
        }
    }

    pub fn physical_size(&self) -> (u32, u32) {
        let w = (self.logical_width * self.scale).round().max(1.0) as u32;
        let h = (self.logical_height * self.scale).round().max(1.0) as u32;
        (w, h)
    }

    pub fn logical_size(&self) -> (f64, f64) {
        (self.logical_width, self.logical_height)
    }

    pub fn holds_pixels(&self) -> bool {
        self.layers.is_some()
    }

    /// Whether any synced stroke reaches this monitor.
    pub fn has_ink(&self) -> bool {
        let clip = self.monitor_clip();
        self.painted
            .iter()
            .any(|p| p.bounds.is_some_and(|b| b.intersects(&clip)))
    }

    pub fn to_px(&self, rect: LogicalRect) -> Option<PxRect> {
        let (w, h) = self.physical_size();
        let x = (rect.x - self.origin.x) * self.scale;
        let y = (rect.y - self.origin.y) * self.scale;
        PxRect::clipped(x, y, x + rect.w * self.scale, y + rect.h * self.scale, w, h)
    }

    /// Updates monitor geometry; returns `true` if changed. Cached logical meshes are kept
    /// unless the scale grows past the one they were built for.
    pub fn set_geometry(&mut self, origin: Point, width: f64, height: f64, scale: f64) -> bool {
        let scale = scale.max(1.0 / 120.0);
        let same = |a: f64, b: f64| (a - b).abs() <= 1e-6;
        if same(self.origin.x, origin.x)
            && same(self.origin.y, origin.y)
            && same(self.logical_width, width)
            && same(self.logical_height, height)
            && same(self.scale, scale)
        {
            return false;
        }
        self.origin = origin;
        self.logical_width = width;
        self.logical_height = height;
        self.scale = scale;
        if scale > self.tess_scale + 1e-6 {
            self.tess_scale = scale;
            for entry in &mut self.painted {
                entry.instances = Vec::new();
            }
        }
        self.layers = None;
        self.base_len = 0;
        self.needs_full_rebuild = !self.painted.is_empty();
        true
    }

    /// Releases all GPU textures and scratch buffers (called on ClearAll).
    pub fn release_layers(&mut self) {
        self.layers = None;
        self.base_len = 0;
        self.needs_full_rebuild = false;
        self.instance_buf = None;
        self.upload_cursor = 0;
        self.staging = Vec::new();
        self.batches = Vec::new();
    }

    /// Synchronizes the GPU committed texture with `strokes`. Returns changed pixel bounds.
    pub fn sync(&mut self, ctx: &GpuContext, strokes: &[Rc<Stroke>]) -> Option<PxRect> {
        let mut enc = ctx.device.create_command_encoder(&Default::default());
        let (dirty, recorded) = self.sync_into(ctx, strokes, &mut enc);
        if recorded {
            self.submit(ctx, enc, false);
        }
        dirty
    }

    /// Records the work that brings the committed texture in line with `strokes` into `enc`.
    /// Submit it with [`Self::submit`]. Returns the changed pixel bounds.
    pub fn record_sync(
        &mut self,
        ctx: &GpuContext,
        strokes: &[Rc<Stroke>],
        enc: &mut wgpu::CommandEncoder,
    ) -> Option<PxRect> {
        self.sync_into(ctx, strokes, enc).0
    }

    /// Records the frame shown on screen into `enc`: the committed canvas plus the optional
    /// `live` stroke, or a transparent frame when there is nothing to show.
    pub fn record_frame(
        &mut self,
        ctx: &GpuContext,
        visible: bool,
        target_tex: Option<&wgpu::Texture>,
        target_view: &wgpu::TextureView,
        live: Option<&Stroke>,
        enc: &mut wgpu::CommandEncoder,
    ) {
        if live.is_none() && !(visible && self.layers.is_some()) {
            record_clear_view(enc, target_view);
        } else {
            self.record_present(ctx, target_tex, target_view, live, enc);
        }
    }

    /// Submits work recorded with [`Self::record_sync`] / [`Self::record_frame`]. When
    /// `wait_gpu` is true, blocks until the GPU has executed it.
    pub fn submit(&mut self, ctx: &GpuContext, enc: wgpu::CommandEncoder, wait_gpu: bool) {
        ctx.queue.submit(Some(enc.finish()));
        self.upload_cursor = 0;
        if wait_gpu {
            let _ = ctx.device.poll(wgpu::PollType::wait_indefinitely());
        }
    }

    /// Synchronizes `strokes` into the committed layer AND presents the result (with optional
    /// `live` stroke) into `target_view` in a **single** Vulkan queue submission.
    #[allow(clippy::too_many_arguments)]
    pub fn sync_and_present(
        &mut self,
        ctx: &GpuContext,
        strokes: &[Rc<Stroke>],
        visible: bool,
        target_tex: Option<&wgpu::Texture>,
        target_view: &wgpu::TextureView,
        live: Option<&Stroke>,
        wait_gpu: bool,
    ) -> Option<PxRect> {
        let mut enc = ctx.device.create_command_encoder(&Default::default());
        let dirty = self.record_sync(ctx, strokes, &mut enc);
        self.record_frame(ctx, visible, target_tex, target_view, live, &mut enc);
        self.submit(ctx, enc, wait_gpu);
        dirty
    }

    /// Presents the committed canvas plus optional live stroke into `target_view` (1× `Bgra8Unorm`).
    /// When `wait_gpu` is true, blocks until the GPU finishes executing all commands.
    pub fn present_to_view(
        &mut self,
        ctx: &GpuContext,
        target_view: &wgpu::TextureView,
        live: Option<&Stroke>,
        wait_gpu: bool,
    ) {
        self.present_to_target(ctx, None, target_view, live, wait_gpu);
    }

    /// Presents into `target_view`, optionally using fast hardware `copy_texture_to_texture`
    /// onto `target_tex` when `target_tex` supports `COPY_DST`.
    pub fn present_to_target(
        &mut self,
        ctx: &GpuContext,
        target_tex: Option<&wgpu::Texture>,
        target_view: &wgpu::TextureView,
        live: Option<&Stroke>,
        wait_gpu: bool,
    ) {
        let mut enc = ctx.device.create_command_encoder(&Default::default());
        self.record_present(ctx, target_tex, target_view, live, &mut enc);
        self.submit(ctx, enc, wait_gpu);
    }

    /// Presents a fully transparent frame into `target_view` (used on ClearAll / Hide).
    pub fn present_clear(ctx: &GpuContext, target_view: &wgpu::TextureView, wait_gpu: bool) {
        let mut enc = ctx.device.create_command_encoder(&Default::default());
        record_clear_view(&mut enc, target_view);
        ctx.queue.submit(Some(enc.finish()));
        if wait_gpu {
            let _ = ctx.device.poll(wgpu::PollType::wait_indefinitely());
        }
    }

    /// Reads back the committed GPU texture into CPU premultiplied BGRA (`ARGB8888` on LE).
    /// Intended for automated visual-correctness tests against CPU `CanvasLayer`.
    pub fn readback_committed_argb8888(&self, ctx: &GpuContext) -> Option<Vec<u8>> {
        let layers = self.layers.as_ref()?;
        readback_texture_bgra(ctx, &layers.committed.tex, layers.width, layers.height)
    }

    fn monitor_clip(&self) -> LogicalRect {
        let (pw, ph) = self.physical_size();
        self.to_logical(PxRect::full(pw, ph))
    }

    /// Builds the missing meshes of strokes that reach `clip`.
    fn tessellate_missing(&mut self, strokes: &[Rc<Stroke>], clip: LogicalRect) {
        let scale = self.tess_scale;
        for (entry, stroke) in self.painted.iter_mut().zip(strokes) {
            if entry.instances.is_empty() && entry.bounds.is_some_and(|b| b.intersects(&clip)) {
                entry.instances = tessellate_stroke(stroke, scale);
            }
        }
    }

    fn sync_into(
        &mut self,
        ctx: &GpuContext,
        strokes: &[Rc<Stroke>],
        enc: &mut wgpu::CommandEncoder,
    ) -> (Option<PxRect>, bool) {
        let common = self
            .painted
            .iter()
            .zip(strokes)
            .take_while(|(p, s)| p.id == s.id)
            .count();

        if !self.needs_full_rebuild && common == self.painted.len() && common == strokes.len() {
            return (None, false);
        }

        let removed_any = common < self.painted.len();
        let removed = self.painted.split_off(common);
        let clip = self.monitor_clip();
        for stroke in &strokes[common..] {
            let bounds = stroke_bounds(stroke);
            // Strokes on other monitors get a mesh only if a geometry change brings them here.
            let instances = if bounds.is_some_and(|b| b.intersects(&clip)) {
                tessellate_stroke(stroke, self.tess_scale)
            } else {
                Vec::new()
            };
            self.painted.push(StrokeEntry {
                id: stroke.id,
                is_eraser: stroke.tool_type == ToolType::Eraser,
                bounds,
                instances,
            });
        }

        if strokes.is_empty() {
            let dirty = removed
                .iter()
                .filter_map(|p| p.bounds)
                .reduce(LogicalRect::union)
                .and_then(|b| self.to_px(b));
            self.release_layers();
            return (dirty, false);
        }

        let (pw, ph) = self.physical_size();
        let full = PxRect::full(pw, ph);

        if self.needs_full_rebuild {
            self.needs_full_rebuild = false;
            if !self.has_ink() {
                self.layers = None;
                self.base_len = 0;
                return (None, false);
            }
            self.rebuild_from_scratch(ctx, strokes, enc);
            return (Some(full), true);
        }

        let dirty = removed
            .iter()
            .chain(&self.painted[common..])
            .filter_map(|p| p.bounds)
            .reduce(LogicalRect::union)
            .and_then(|b| self.to_px(b));

        if self.base_len > common {
            // Undo reached into the frozen base: rebuild it from the meshes.
            if let Some(layers) = &mut self.layers {
                layers.base = None;
            }
            self.base_len = 0;
            self.tessellate_missing(strokes, clip);
        }

        let Some(dirty) = dirty else {
            return (None, false);
        };

        if removed_any {
            self.repaint(ctx, dirty, enc);
        } else if self.layers.is_none() {
            self.rebuild_from_scratch(ctx, strokes, enc);
        } else {
            self.append_range(ctx, common..self.painted.len(), dirty, enc);
        }

        self.advance_base(ctx, enc);
        (Some(dirty), true)
    }

    fn record_present(
        &mut self,
        ctx: &GpuContext,
        target_tex: Option<&wgpu::Texture>,
        target_view: &wgpu::TextureView,
        live: Option<&Stroke>,
        enc: &mut wgpu::CommandEncoder,
    ) {
        let (pw, ph) = self.physical_size();
        let copy_size = wgpu::Extent3d {
            width: pw,
            height: ph,
            depth_or_array_layers: 1,
        };

        match live {
            None => {
                if let Some(layers) = &self.layers {
                    if let Some(dst) = target_tex
                        && layers.width == pw
                        && layers.height == ph
                    {
                        enc.copy_texture_to_texture(
                            layers.committed.tex.as_image_copy(),
                            dst.as_image_copy(),
                            copy_size,
                        );
                    } else {
                        let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: Some("ms-present-blit"),
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view: target_view,
                                depth_slice: None,
                                resolve_target: None,
                                ops: wgpu::Operations {
                                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                                    store: wgpu::StoreOp::Store,
                                },
                            })],
                            ..Default::default()
                        });
                        rp.set_pipeline(&ctx.pipe_blit_1x);
                        rp.set_bind_group(0, &layers.committed.bg, &[]);
                        rp.draw(0..3, 0..1);
                    }
                } else {
                    record_clear_view(enc, target_view);
                }
            }
            Some(live_stroke) => {
                let had_committed = self.layers.is_some();
                if self.layers.is_none() {
                    self.layers = Some(GpuLayers::new(ctx, pw, ph, self.origin, self.scale));
                }
                self.staging.clear();
                tessellate_stroke_into(live_stroke, self.tess_scale, 0.5, 0.4, &mut self.staging);
                let is_eraser = live_stroke.tool_type == ToolType::Eraser;
                let count = self.staging.len() as u32;
                let slice_bytes = if count > 0 {
                    Some(self.upload_staging(ctx))
                } else {
                    None
                };

                let layers = self.layers.as_ref().expect("layers initialized");
                let used_copy = if had_committed
                    && let Some(dst) = target_tex
                    && layers.width == pw
                    && layers.height == ph
                {
                    enc.copy_texture_to_texture(
                        layers.committed.tex.as_image_copy(),
                        dst.as_image_copy(),
                        copy_size,
                    );
                    true
                } else {
                    false
                };

                let color_load = if used_copy {
                    wgpu::LoadOp::Load
                } else {
                    wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
                };

                let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("ms-present-live"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: target_view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: color_load,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                        view: &layers.depth_view,
                        depth_ops: Some(wgpu::Operations {
                            load: wgpu::LoadOp::Clear(0.0),
                            store: wgpu::StoreOp::Discard,
                        }),
                        stencil_ops: None,
                    }),
                    ..Default::default()
                });

                if had_committed && !used_copy {
                    rp.set_pipeline(&ctx.pipe_blit_depth);
                    rp.set_bind_group(0, &layers.committed.bg, &[]);
                    rp.draw(0..3, 0..1);
                }
                if let Some((byte_start, byte_end)) = slice_bytes
                    && let Some((ibuf, _)) = &self.instance_buf
                {
                    if used_copy
                        && let Some(b) = stroke_bounds(live_stroke)
                        && let Some(px) = self.to_px(b)
                    {
                        rp.set_scissor_rect(px.x, px.y, px.w, px.h);
                    }
                    rp.set_pipeline(if is_eraser {
                        &ctx.pipe_clear
                    } else {
                        &ctx.pipe_over
                    });
                    rp.set_bind_group(0, &layers.uniform_bg, &[]);
                    rp.set_vertex_buffer(0, ibuf.slice(byte_start..byte_end));
                    rp.draw(0..6, 0..count);
                }
            }
        }
    }

    fn to_logical(&self, rect: PxRect) -> LogicalRect {
        LogicalRect {
            x: f64::from(rect.x) / self.scale + self.origin.x,
            y: f64::from(rect.y) / self.scale + self.origin.y,
            w: f64::from(rect.w) / self.scale,
            h: f64::from(rect.h) / self.scale,
        }
    }

    /// Stages the meshes of the strokes in `range` that reach `clip`, each in its own depth
    /// band, and uploads them. Returns the uploaded byte range, or `None` if nothing reaches
    /// `clip`.
    fn stage_strokes(
        &mut self,
        ctx: &GpuContext,
        range: std::ops::Range<usize>,
        clip: LogicalRect,
    ) -> Option<(u64, u64)> {
        self.staging.clear();
        self.batches.clear();
        let selected: Vec<usize> = range
            .filter(|&i| {
                let entry = &self.painted[i];
                entry.bounds.is_some_and(|b| b.intersects(&clip)) && !entry.instances.is_empty()
            })
            .collect();
        if selected.is_empty() {
            return None;
        }
        self.strokes_rasterized += selected.len();
        let step = 1.0 / (selected.len().min(STROKES_PER_DEPTH_PASS) as f32 + 2.0);
        let z_span = 0.8 * step;
        for (ord, &idx) in selected.iter().enumerate() {
            let pass = (ord / STROKES_PER_DEPTH_PASS) as u32;
            let z_base = ((ord % STROKES_PER_DEPTH_PASS) as f32 + 1.0) * step;
            let entry = &self.painted[idx];
            let start = self.staging.len() as u32;
            self.staging
                .extend(entry.instances.iter().map(|&inst| PrimInstance {
                    z_base,
                    z_span,
                    ..inst
                }));
            let count = self.staging.len() as u32 - start;
            if let Some(last) = self.batches.last_mut()
                && last.eraser == entry.is_eraser
                && last.pass == pass
                && last.start + last.count == start
            {
                last.count += count;
            } else {
                self.batches.push(Batch {
                    eraser: entry.is_eraser,
                    start,
                    count,
                    pass,
                });
            }
        }
        Some(self.upload_staging(ctx))
    }

    /// Uploads `self.staging` into a non-overlapping slice of `self.instance_buf` and returns
    /// `(byte_start, byte_end)` for binding in a render pass.
    fn upload_staging(&mut self, ctx: &GpuContext) -> (u64, u64) {
        let needed = self.staging.len();
        debug_assert!(needed > 0);
        let stride = std::mem::size_of::<PrimInstance>();
        let end_inst = self.upload_cursor + needed;
        let realloc = self
            .instance_buf
            .as_ref()
            .is_none_or(|(_, cap)| *cap < end_inst);
        if realloc {
            let cap = end_inst.next_power_of_two().max(256);
            let buf = ctx.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("ms-instances"),
                size: (cap * stride) as u64,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.instance_buf = Some((buf, cap));
            self.upload_cursor = 0;
        }
        let start_inst = self.upload_cursor;
        let byte_start = (start_inst * stride) as u64;
        let byte_end = ((start_inst + needed) * stride) as u64;
        self.upload_cursor = start_inst + needed;
        if let Some((buf, _)) = &self.instance_buf {
            ctx.queue
                .write_buffer(buf, byte_start, bytemuck::cast_slice(&self.staging));
        }
        (byte_start, byte_end)
    }

    /// Draws the staged strokes (`slice` from [`Self::stage_strokes`]) into `view`. The first
    /// pass starts with `load` and `underlay`; each further depth pass keeps the color.
    #[allow(clippy::too_many_arguments)]
    fn draw_staged(
        &self,
        ctx: &GpuContext,
        enc: &mut wgpu::CommandEncoder,
        label: &str,
        view: &wgpu::TextureView,
        load: wgpu::LoadOp<wgpu::Color>,
        scissor: Option<PxRect>,
        underlay: Underlay<'_>,
        slice: Option<(u64, u64)>,
    ) {
        let layers = self.layers.as_ref().expect("layers");
        let passes = match slice {
            Some(_) => self.batches.last().map_or(1, |b| b.pass + 1),
            None => 1,
        };
        for pass in 0..passes {
            let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some(label),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: if pass == 0 { load } else { wgpu::LoadOp::Load },
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &layers.depth_view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(0.0),
                        store: wgpu::StoreOp::Discard,
                    }),
                    stencil_ops: None,
                }),
                ..Default::default()
            });
            if let Some(s) = scissor {
                rp.set_scissor_rect(s.x, s.y, s.w, s.h);
            }
            if pass == 0 {
                match underlay {
                    Underlay::Nothing => {}
                    Underlay::Blit(bg) => {
                        rp.set_pipeline(&ctx.pipe_blit_depth);
                        rp.set_bind_group(0, bg, &[]);
                        rp.draw(0..3, 0..1);
                    }
                    Underlay::Clear => {
                        rp.set_pipeline(&ctx.pipe_clear_scissor);
                        rp.draw(0..3, 0..1);
                    }
                }
            }
            let (Some((byte_start, byte_end)), Some((ibuf, _))) = (slice, &self.instance_buf)
            else {
                continue;
            };
            rp.set_bind_group(0, &layers.uniform_bg, &[]);
            rp.set_vertex_buffer(0, ibuf.slice(byte_start..byte_end));
            for batch in self.batches.iter().filter(|b| b.pass == pass) {
                rp.set_pipeline(if batch.eraser {
                    &ctx.pipe_clear
                } else {
                    &ctx.pipe_over
                });
                rp.draw(0..6, batch.start..(batch.start + batch.count));
            }
        }
    }

    fn rebuild_from_scratch(
        &mut self,
        ctx: &GpuContext,
        strokes: &[Rc<Stroke>],
        enc: &mut wgpu::CommandEncoder,
    ) {
        let (pw, ph) = self.physical_size();
        let clip = self.monitor_clip();
        self.tessellate_missing(strokes, clip);
        self.layers = Some(GpuLayers::new(ctx, pw, ph, self.origin, self.scale));
        self.base_len = 0;

        let mut copied_base = false;
        let mut first = 0;
        if strokes.len() > self.undo_reach {
            first = strokes.len() - self.undo_reach;
            self.freeze_base(ctx, first, false, enc);
            let layers = self.layers.as_ref().expect("layers");
            if let Some(base) = &layers.base {
                enc.copy_texture_to_texture(
                    base.tex.as_image_copy(),
                    layers.committed.tex.as_image_copy(),
                    wgpu::Extent3d {
                        width: pw,
                        height: ph,
                        depth_or_array_layers: 1,
                    },
                );
                copied_base = true;
            }
        }

        let slice = self.stage_strokes(ctx, first..self.painted.len(), clip);
        if slice.is_none() && copied_base {
            return;
        }
        let layers = self.layers.as_ref().expect("layers");
        let load = if copied_base {
            wgpu::LoadOp::Load
        } else {
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
        };
        self.draw_staged(
            ctx,
            enc,
            "ms-rebuild",
            &layers.committed.view,
            load,
            None,
            Underlay::Nothing,
            slice,
        );
    }

    fn append_range(
        &mut self,
        ctx: &GpuContext,
        range: std::ops::Range<usize>,
        dirty: PxRect,
        enc: &mut wgpu::CommandEncoder,
    ) {
        let clip = self.to_logical(dirty);
        let Some(slice) = self.stage_strokes(ctx, range, clip) else {
            return;
        };
        // Direct scissored in-place append onto `committed` (`LoadOp::Load`, zero full-screen blit).
        let layers = self.layers.as_ref().expect("layers");
        self.draw_staged(
            ctx,
            enc,
            "ms-append",
            &layers.committed.view,
            wgpu::LoadOp::Load,
            Some(dirty),
            Underlay::Nothing,
            Some(slice),
        );
    }

    fn repaint(&mut self, ctx: &GpuContext, dirty: PxRect, enc: &mut wgpu::CommandEncoder) {
        let (pw, ph) = self.physical_size();
        let is_full = dirty.x == 0 && dirty.y == 0 && dirty.w == pw && dirty.h == ph;
        let clip = self.to_logical(dirty);
        let slice = self.stage_strokes(ctx, self.base_len..self.painted.len(), clip);

        let had_layers = self.layers.is_some();
        if !had_layers {
            self.layers = Some(GpuLayers::new(ctx, pw, ph, self.origin, self.scale));
        }
        let layers = self.layers.as_ref().expect("layers");
        let base = layers.base.as_ref().map(|b| &b.bg);

        let (load, scissor, underlay) = if had_layers && !is_full {
            let underlay = base.map_or(Underlay::Clear, Underlay::Blit);
            (wgpu::LoadOp::Load, Some(dirty), underlay)
        } else {
            let underlay = base.map_or(Underlay::Nothing, Underlay::Blit);
            (
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                None,
                underlay,
            )
        };
        self.draw_staged(
            ctx,
            enc,
            "ms-repaint",
            &layers.committed.view,
            load,
            scissor,
            underlay,
            slice,
        );
    }

    fn advance_base(&mut self, ctx: &GpuContext, enc: &mut wgpu::CommandEncoder) {
        if self.painted.len() <= self.base_len + self.undo_reach {
            return;
        }
        let target = self.painted.len() - self.undo_reach;
        self.freeze_base(ctx, target, true, enc);
    }

    /// Draws strokes `base_len..target` into `base` (on top of it when `keep` is set,
    /// otherwise from transparent), then drops their meshes.
    fn freeze_base(
        &mut self,
        ctx: &GpuContext,
        target: usize,
        keep: bool,
        enc: &mut wgpu::CommandEncoder,
    ) {
        let clip = self.monitor_clip();
        if let Some(slice) = self.stage_strokes(ctx, self.base_len..target, clip) {
            let layers = self.layers.as_mut().expect("layers");
            let had_base = layers.base.is_some();
            layers.ensure_base(ctx);
            let layers = self.layers.as_ref().expect("layers");
            let load = if keep && had_base {
                wgpu::LoadOp::Load
            } else {
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
            };
            self.draw_staged(
                ctx,
                enc,
                "ms-freeze-base",
                &layers.base.as_ref().expect("base").view,
                load,
                None,
                Underlay::Nothing,
                Some(slice),
            );
        }
        for entry in &mut self.painted[self.base_len..target] {
            entry.instances = Vec::new();
        }
        self.base_len = target;
    }
}

fn record_clear_view(enc: &mut wgpu::CommandEncoder, target_view: &wgpu::TextureView) {
    let _rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("ms-clear-frame"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: target_view,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                store: wgpu::StoreOp::Store,
            },
        })],
        ..Default::default()
    });
}

fn stroke_rgba8(stroke: &Stroke) -> u32 {
    if stroke.tool_type == ToolType::Eraser {
        return 0xFF00_0000;
    }
    let c = parse_hex_color(&stroke.color);
    let r = (c.red() * 255.0).round().clamp(0.0, 255.0) as u32;
    let g = (c.green() * 255.0).round().clamp(0.0, 255.0) as u32;
    let b = (c.blue() * 255.0).round().clamp(0.0, 255.0) as u32;
    r | (g << 8) | (b << 16) | (0xFF << 24)
}

/// Maximum deviation, in physical pixels, allowed when turning strokes into capsules. Keeps
/// every curve visually identical while removing the overdraw of dense 500 Hz samples.
const GPU_TESSELLATE_TOL: f64 = 0.15;

#[inline]
fn dist_to_segment_sq(p: Point, a: Point, b: Point) -> f64 {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let len2 = dx * dx + dy * dy;
    let t = if len2 > 0.0 {
        (((p.x - a.x) * dx + (p.y - a.y) * dy) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let ex = p.x - (a.x + t * dx);
    let ey = p.y - (a.y + t * dy);
    ex * ex + ey * ey
}

/// Emits RDP-simplified capsule instances for `points` (exact `tol_sq` bound, zero `sqrt`).
fn emit_simplified_capsules(
    points: &[Point],
    tol_sq: f64,
    radius: f32,
    z_base: f32,
    z_span: f32,
    color_rgba8: u32,
    out: &mut Vec<PrimInstance>,
) {
    let n = points.len();
    if n == 0 {
        return;
    }
    if n == 1 {
        let p = points[0];
        out.push(PrimInstance {
            ax: p.x as f32,
            ay: p.y as f32,
            bx: p.x as f32,
            by: p.y as f32,
            radius,
            z_base,
            z_span,
            color_rgba8,
        });
        return;
    }
    if n == 2 {
        out.push(PrimInstance {
            ax: points[0].x as f32,
            ay: points[0].y as f32,
            bx: points[1].x as f32,
            by: points[1].y as f32,
            radius,
            z_base,
            z_span,
            color_rgba8,
        });
        return;
    }

    let last = n - 1;
    let mut keep = vec![false; n];
    keep[0] = true;
    keep[last] = true;

    let mut spans = Vec::with_capacity(32);
    spans.push((0usize, last));
    while let Some((start, end)) = spans.pop() {
        let a = points[start];
        let b = points[end];
        let mut farthest = start;
        let mut max_d2 = 0.0;
        for (i, &p) in points.iter().enumerate().take(end).skip(start + 1) {
            let d2 = dist_to_segment_sq(p, a, b);
            if d2 > max_d2 {
                farthest = i;
                max_d2 = d2;
            }
        }
        if max_d2 > tol_sq {
            keep[farthest] = true;
            spans.push((start, farthest));
            spans.push((farthest, end));
        }
    }

    let mut prev = points[0];
    for (&p, &kept) in points.iter().zip(&keep).skip(1) {
        if kept {
            out.push(PrimInstance {
                ax: prev.x as f32,
                ay: prev.y as f32,
                bx: p.x as f32,
                by: p.y as f32,
                radius,
                z_base,
                z_span,
                color_rgba8,
            });
            prev = p;
        }
    }
}

fn tessellate_stroke(stroke: &Stroke, scale: f64) -> Vec<PrimInstance> {
    let mut out = Vec::new();
    tessellate_stroke_into(stroke, scale, 0.0, 0.0, &mut out);
    out
}

/// Number of chords that keep a Bezier with second differences up to `max_diff` (logical px)
/// within [`GPU_TESSELLATE_TOL`] physical px at `scale` (Wang's bound, `n = sqrt(k·M/tol)`).
fn curve_steps(max_diff: f64, k: f64, scale: f64) -> usize {
    let n = (k * max_diff * scale / GPU_TESSELLATE_TOL).sqrt().ceil();
    (n as usize).clamp(1, 64)
}

fn tessellate_stroke_into(
    stroke: &Stroke,
    scale: f64,
    z_base: f32,
    z_span: f32,
    out: &mut Vec<PrimInstance>,
) {
    if stroke.points.is_empty() {
        return;
    }
    let color_rgba8 = stroke_rgba8(stroke);
    let radius = (stroke.size * 0.5) as f32;
    let tol = GPU_TESSELLATE_TOL / scale;
    let capsule = |a: Point, b: Point| PrimInstance {
        ax: a.x as f32,
        ay: a.y as f32,
        bx: b.x as f32,
        by: b.y as f32,
        radius,
        z_base,
        z_span,
        color_rgba8,
    };
    let ends = || (stroke.points[0], *stroke.points.last().expect("not empty"));

    match stroke.tool_type {
        ToolType::Pen | ToolType::Eraser => {
            emit_simplified_capsules(
                &stroke.points,
                tol * tol,
                radius,
                z_base,
                z_span,
                color_rgba8,
                out,
            );
        }
        ToolType::Smooth => {
            let Some((start_pt, segments, tail)) = build_smooth_geometry(&stroke.points) else {
                return;
            };
            if segments.is_empty() && tail.as_ref().is_none_or(|t| t.start == t.end) {
                out.push(capsule(start_pt, start_pt));
                return;
            }
            let mut poly = Vec::with_capacity(segments.len() * 2 + 8);
            poly.push(start_pt);
            for seg in &segments {
                let dx1 = seg.b0.x - 2.0 * seg.b1.x + seg.b2.x;
                let dy1 = seg.b0.y - 2.0 * seg.b1.y + seg.b2.y;
                let dx2 = seg.b1.x - 2.0 * seg.b2.x + seg.b3.x;
                let dy2 = seg.b1.y - 2.0 * seg.b2.y + seg.b3.y;
                let max_diff = dx1.hypot(dy1).max(dx2.hypot(dy2));
                let steps = curve_steps(max_diff, 0.75, scale);
                for k in 1..=steps {
                    let t = k as f64 / steps as f64;
                    let u = 1.0 - t;
                    let x = u * u * u * seg.b0.x
                        + 3.0 * u * u * t * seg.b1.x
                        + 3.0 * u * t * t * seg.b2.x
                        + t * t * t * seg.b3.x;
                    let y = u * u * u * seg.b0.y
                        + 3.0 * u * u * t * seg.b1.y
                        + 3.0 * u * t * t * seg.b2.y
                        + t * t * t * seg.b3.y;
                    poly.push(Point::new(x, y));
                }
            }
            if let Some(tail) = tail {
                let dx = tail.start.x - 2.0 * tail.control.x + tail.end.x;
                let dy = tail.start.y - 2.0 * tail.control.y + tail.end.y;
                let steps = curve_steps(dx.hypot(dy), 0.25, scale);
                for k in 1..=steps {
                    let t = k as f64 / steps as f64;
                    let u = 1.0 - t;
                    let x =
                        u * u * tail.start.x + 2.0 * u * t * tail.control.x + t * t * tail.end.x;
                    let y =
                        u * u * tail.start.y + 2.0 * u * t * tail.control.y + t * t * tail.end.y;
                    poly.push(Point::new(x, y));
                }
            }
            emit_simplified_capsules(&poly, tol * tol, radius, z_base, z_span, color_rgba8, out);
        }
        ToolType::Line => {
            if stroke.points.len() >= 2 {
                let (a, b) = ends();
                out.push(capsule(a, b));
            }
        }
        ToolType::Rect => {
            if stroke.points.len() >= 2 {
                let (a, b) = ends();
                let left = a.x.min(b.x) as f32;
                let right = a.x.max(b.x) as f32;
                let top = a.y.min(b.y) as f32;
                let bottom = a.y.max(b.y) as f32;
                let h = radius.max(0.25);
                let bar = |x0: f32, y0: f32, x1: f32, y1: f32| PrimInstance {
                    ax: x0,
                    ay: y0,
                    bx: x1,
                    by: y1,
                    radius: -1.0,
                    z_base,
                    z_span,
                    color_rgba8,
                };
                if left < right && top < bottom {
                    // Four sharp mitered bars matching `LineJoin::Miter`.
                    out.push(bar(left - h, top - h, right + h, top + h));
                    out.push(bar(left - h, bottom - h, right + h, bottom + h));
                    out.push(bar(left - h, top - h, left + h, bottom + h));
                    out.push(bar(right - h, top - h, right + h, bottom + h));
                } else {
                    // A box without area collapses to one bar, as tiny-skia strokes it: it
                    // only grows across its length, or into a square for a click.
                    let grow_x = if left < right { 0.0 } else { h };
                    let grow_y = if top < bottom { 0.0 } else { h };
                    out.push(bar(
                        left - grow_x,
                        top - grow_y,
                        right + grow_x,
                        bottom + grow_y,
                    ));
                }
            }
        }
        ToolType::Circle => {
            if stroke.points.len() >= 2 {
                let (a, b) = ends();
                let left = a.x.min(b.x);
                let right = a.x.max(b.x);
                let top = a.y.min(b.y);
                let bottom = a.y.max(b.y);
                if !(left < right && top < bottom) {
                    // An ellipse without area would be invisible: draw the line, as the CPU does.
                    out.push(capsule(a, b));
                    return;
                }
                let cx = 0.5 * (left + right);
                let cy = 0.5 * (top + bottom);
                let rx = 0.5 * (right - left);
                let ry = 0.5 * (bottom - top);
                // Uniform angle steps of `dt` deviate from the ellipse by about
                // `dt² · max(rx, ry) / 8`.
                let r_max = rx.max(ry) * scale;
                let n = (std::f64::consts::TAU * (r_max / (8.0 * GPU_TESSELLATE_TOL)).sqrt()).ceil()
                    as usize;
                let n = n.clamp(16, 1024);
                out.reserve(n);
                for k in 0..n {
                    let t0 = (k as f64 / n as f64) * std::f64::consts::TAU;
                    let t1 = ((k + 1) as f64 / n as f64) * std::f64::consts::TAU;
                    out.push(capsule(
                        Point::new(cx + rx * t0.cos(), cy + ry * t0.sin()),
                        Point::new(cx + rx * t1.cos(), cy + ry * t1.sin()),
                    ));
                }
            }
        }
    }
}

pub fn readback_texture_bgra(
    ctx: &GpuContext,
    tex: &wgpu::Texture,
    width: u32,
    height: u32,
) -> Option<Vec<u8>> {
    let row_bytes = width * 4;
    let padded_row = (row_bytes + 255) & !255;
    let read_buf = ctx.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("ms-readback"),
        size: u64::from(padded_row) * u64::from(height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut enc = ctx.device.create_command_encoder(&Default::default());
    enc.copy_texture_to_buffer(
        tex.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &read_buf,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded_row),
                rows_per_image: Some(height),
            },
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    ctx.queue.submit(Some(enc.finish()));
    let slice = read_buf.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |res| {
        let _ = tx.send(res);
    });
    let _ = ctx.device.poll(wgpu::PollType::wait_indefinitely());
    rx.recv().ok()?.ok()?;
    let mapped = slice.get_mapped_range();
    let mut out = vec![0u8; (row_bytes * height) as usize];
    for y in 0..height as usize {
        let src_off = y * padded_row as usize;
        let dst_off = y * row_bytes as usize;
        out[dst_off..dst_off + row_bytes as usize]
            .copy_from_slice(&mapped[src_off..src_off + row_bytes as usize]);
    }
    drop(mapped);
    read_buf.unmap();
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CanvasLayer;
    use ms_core::{AppController, SettingsData};

    /// GPU and CPU anti-alias edges differently, so edges may differ a little; anything else
    /// (a missing or extra stroke, a wrong color, a seam) shows up as a large difference.
    fn assert_matches_cpu(gpu: &[u8], cpu: &[u8], label: &str) {
        assert_eq!(gpu.len(), cpu.len());
        let total_px = gpu.len() / 4;
        let mut large = 0usize;
        let mut sum_alpha_diff = 0u64;
        for (g, c) in gpu.as_chunks::<4>().0.iter().zip(cpu.as_chunks::<4>().0) {
            let diff = (0..4).map(|i| g[i].abs_diff(c[i])).max().unwrap_or(0);
            if diff > 96 {
                large += 1;
            }
            sum_alpha_diff += u64::from(g[3].abs_diff(c[3]));
        }
        let mean_alpha_diff = sum_alpha_diff as f64 / total_px as f64;
        eprintln!("{label}: {large}/{total_px} large diffs, mean alpha diff {mean_alpha_diff:.3}");
        assert!(
            large * 400 <= total_px,
            "{label}: too many pixels differ from the CPU render ({large}/{total_px})"
        );
        assert!(
            mean_alpha_diff < 2.0,
            "{label}: coverage differs from the CPU render (mean alpha diff {mean_alpha_diff:.3})"
        );
    }

    fn cpu_render(strokes: &[Rc<Stroke>], origin: Point, size: (f64, f64), scale: f64) -> Vec<u8> {
        let mut cpu = CanvasLayer::with_undo_reach(origin, size.0, size.1, scale, 3);
        cpu.sync(strokes);
        let (pw, ph) = cpu.physical_size();
        let mut out = vec![0u8; (pw * ph * 4) as usize];
        cpu.paint(None, PxRect::full(pw, ph), &mut out);
        out
    }

    fn alpha_at(argb: &[u8], width: u32, x: u32, y: u32) -> u8 {
        argb[((y * width + x) * 4 + 3) as usize]
    }

    #[test]
    fn depth_passes_keep_strokes_apart() {
        // The gap between two strokes' depth bands must survive `Depth16Unorm` rounding.
        let step = 1.0 / (STROKES_PER_DEPTH_PASS as f64 + 2.0);
        assert!(0.2 * step * 65535.0 >= 8.0);
    }

    #[test]
    fn shapes_without_area_still_draw_something() {
        for tool in [ToolType::Rect, ToolType::Circle] {
            for end in [
                Point::new(50.0, 50.0),
                Point::new(90.0, 50.0),
                Point::new(50.0, 90.0),
            ] {
                let stroke = Stroke::new(tool, vec![Point::new(50.0, 50.0), end], "#ff0000", 6.0);
                assert!(
                    !tessellate_stroke(&stroke, 1.0).is_empty(),
                    "{tool:?} to {end:?}"
                );
            }
        }
    }

    #[test]
    fn curves_get_finer_on_denser_screens() {
        let circle = Stroke::new(
            ToolType::Circle,
            vec![Point::new(0.0, 0.0), Point::new(2000.0, 1200.0)],
            "#ff0000",
            4.0,
        );
        let points: Vec<Point> = (0..400)
            .map(|i| {
                let t = f64::from(i) * 0.05;
                Point::new(t * 40.0, 300.0 + 250.0 * t.sin())
            })
            .collect();
        let smooth = Stroke::new(ToolType::Smooth, points, "#ff0000", 4.0);
        for stroke in [circle, smooth] {
            let at_1x = tessellate_stroke(&stroke, 1.0).len();
            let at_2x = tessellate_stroke(&stroke, 2.0).len();
            assert!(at_2x > at_1x, "{:?}: {at_1x} -> {at_2x}", stroke.tool_type);
        }
    }

    #[test]
    fn gpu_matches_cpu_for_clicks_and_flat_shapes() {
        let Some(ctx) = GpuContext::new() else {
            return;
        };
        let mut ctrl = AppController::new(SettingsData::default());
        let shapes = [
            (ToolType::Rect, (20.0, 20.0), (20.0, 20.0)),
            (ToolType::Rect, (40.0, 20.0), (110.0, 20.0)),
            (ToolType::Rect, (130.0, 20.0), (130.0, 90.0)),
            (ToolType::Circle, (20.0, 60.0), (20.0, 60.0)),
            (ToolType::Circle, (40.0, 100.0), (110.0, 100.0)),
            (ToolType::Circle, (150.0, 20.0), (150.0, 90.0)),
        ];
        for (tool, a, b) in shapes {
            ctrl.finalize_stroke(Stroke::new(
                tool,
                vec![Point::new(a.0, a.1), Point::new(b.0, b.1)],
                "#3366ff",
                8.0,
            ));
        }
        let origin = Point::new(0.0, 0.0);
        let mut gpu = GpuCanvas::new(origin, 180.0, 120.0, 1.5);
        gpu.sync(&ctx, ctrl.strokes());
        let gpu_out = gpu.readback_committed_argb8888(&ctx).unwrap();
        let cpu_out = cpu_render(ctrl.strokes(), origin, (180.0, 120.0), 1.5);
        assert_matches_cpu(&gpu_out, &cpu_out, "flat-shapes");
        let (pw, _) = gpu.physical_size();
        for (_, a, _) in shapes {
            let (x, y) = ((a.0 * 1.5) as u32, (a.1 * 1.5) as u32);
            assert!(alpha_at(&gpu_out, pw, x, y) > 0, "nothing drawn at {a:?}");
        }
    }

    #[test]
    fn gpu_matches_cpu_beyond_one_depth_pass() {
        let Some(ctx) = GpuContext::new() else {
            return;
        };
        // Overlapping strokes in alternating colors: any stroke lost to depth testing
        // shows the color under it.
        let mut ctrl = AppController::new(SettingsData::default());
        let count = 2 * STROKES_PER_DEPTH_PASS + 40;
        for i in 0..count {
            let y = 10.0 + (i % 50) as f64;
            let color = ["#ff0000", "#0000ff", "#00cc00"][i % 3];
            ctrl.finalize_stroke(Stroke::new(
                ToolType::Pen,
                vec![Point::new(5.0, y), Point::new(75.0, 60.0 - y * 0.5)],
                color,
                5.0,
            ));
        }
        let origin = Point::new(0.0, 0.0);
        let mut gpu = GpuCanvas::with_undo_reach(origin, 80.0, 70.0, 1.0, 3);
        // A geometry change rebuilds the whole frozen base in one staged batch.
        gpu.sync(&ctx, ctrl.strokes());
        gpu.set_geometry(origin, 80.0, 70.0, 1.25);
        gpu.sync(&ctx, ctrl.strokes());
        let gpu_out = gpu.readback_committed_argb8888(&ctx).unwrap();
        let cpu_out = cpu_render(ctrl.strokes(), origin, (80.0, 70.0), 1.25);
        let inked = gpu_out
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[3] > 0)
            .count();
        assert!(inked > 1000, "only {inked} pixels drawn");
        assert_matches_cpu(&gpu_out, &cpu_out, "multi-pass");

        // Same strokes, all within reach of undo: one staged batch spanning three passes.
        let mut gpu = GpuCanvas::with_undo_reach(origin, 80.0, 70.0, 1.0, usize::MAX);
        gpu.sync(&ctx, ctrl.strokes());
        assert_eq!(gpu.batches.last().map(|b| b.pass), Some(2));
        let gpu_out = gpu.readback_committed_argb8888(&ctx).unwrap();
        let cpu_out = cpu_render(ctrl.strokes(), origin, (80.0, 70.0), 1.0);
        assert_matches_cpu(&gpu_out, &cpu_out, "multi-pass-unfrozen");
    }

    #[test]
    fn ink_on_other_monitors_does_not_count() {
        let Some(ctx) = GpuContext::new() else {
            return;
        };
        let mut ctrl = AppController::new(SettingsData::default());
        let mut gpu = GpuCanvas::new(Point::new(0.0, 0.0), 100.0, 100.0, 1.0);
        ctrl.finalize_stroke(Stroke::new(
            ToolType::Pen,
            vec![Point::new(300.0, 30.0), Point::new(350.0, 60.0)],
            "#ff0000",
            6.0,
        ));
        gpu.sync(&ctx, ctrl.strokes());
        assert!(!gpu.has_ink());
        assert!(!gpu.holds_pixels());
        ctrl.finalize_stroke(Stroke::new(
            ToolType::Pen,
            vec![Point::new(30.0, 30.0), Point::new(60.0, 60.0)],
            "#ff0000",
            6.0,
        ));
        gpu.sync(&ctx, ctrl.strokes());
        assert!(gpu.has_ink());
        ctrl.undo();
        gpu.sync(&ctx, ctrl.strokes());
        assert!(!gpu.has_ink());
        // Released while empty, the cache still redraws the stroke when it comes back.
        gpu.release_layers();
        ctrl.redo();
        gpu.sync(&ctx, ctrl.strokes());
        let gpu_out = gpu.readback_committed_argb8888(&ctx).unwrap();
        assert!(alpha_at(&gpu_out, 100, 45, 45) > 0);
    }

    #[test]
    fn gpu_canvas_matches_cpu_across_all_tools_undo_redo_and_fractional_scale() {
        let Some(ctx) = GpuContext::new() else {
            return;
        };
        let mut ctrl = AppController::new(SettingsData::default());
        ctrl.finalize_stroke(Stroke::new(
            ToolType::Pen,
            vec![
                Point::new(20.0, 20.0),
                Point::new(140.0, 50.0),
                Point::new(80.0, 140.0),
            ],
            "#ff6600",
            12.0,
        ));
        ctrl.finalize_stroke(Stroke::new(
            ToolType::Rect,
            vec![Point::new(30.0, 30.0), Point::new(150.0, 120.0)],
            "#00aaff",
            6.0,
        ));
        ctrl.finalize_stroke(Stroke::new(
            ToolType::Circle,
            vec![Point::new(40.0, 40.0), Point::new(160.0, 140.0)],
            "#22cc44",
            5.0,
        ));
        ctrl.finalize_stroke(Stroke::new(
            ToolType::Line,
            vec![Point::new(10.0, 150.0), Point::new(170.0, 15.0)],
            "#cc00cc",
            8.0,
        ));
        ctrl.finalize_stroke(Stroke::new(
            ToolType::Smooth,
            vec![
                Point::new(20.0, 90.0),
                Point::new(60.0, 40.0),
                Point::new(120.0, 130.0),
                Point::new(170.0, 80.0),
            ],
            "#ffdd00",
            7.0,
        ));
        ctrl.finalize_stroke(Stroke::new(
            ToolType::Eraser,
            vec![Point::new(60.0, 20.0), Point::new(110.0, 150.0)],
            "#000000",
            18.0,
        ));

        let mut cpu = CanvasLayer::with_undo_reach(Point::new(10.0, 5.0), 180.0, 160.0, 1.5, 3);
        let mut gpu = GpuCanvas::with_undo_reach(Point::new(10.0, 5.0), 180.0, 160.0, 1.5, 3);

        cpu.sync(ctrl.strokes());
        gpu.sync(&ctx, ctrl.strokes());
        let (pw, ph) = cpu.physical_size();
        let mut cpu_out = vec![0u8; (pw * ph * 4) as usize];
        cpu.paint(None, PxRect::full(pw, ph), &mut cpu_out);
        let gpu_out = gpu.readback_committed_argb8888(&ctx).unwrap();
        assert_matches_cpu(&gpu_out, &cpu_out, "all-tools-1.5x");

        // Undo eraser + check scissored partial repaint
        ctrl.undo();
        cpu.sync(ctrl.strokes());
        gpu.sync(&ctx, ctrl.strokes());
        cpu.paint(None, PxRect::full(pw, ph), &mut cpu_out);
        let gpu_out = gpu.readback_committed_argb8888(&ctx).unwrap();
        assert_matches_cpu(&gpu_out, &cpu_out, "after-undo");

        // Redo + check incremental scissored append
        ctrl.redo();
        cpu.sync(ctrl.strokes());
        gpu.sync(&ctx, ctrl.strokes());
        cpu.paint(None, PxRect::full(pw, ph), &mut cpu_out);
        let gpu_out = gpu.readback_committed_argb8888(&ctx).unwrap();
        assert_matches_cpu(&gpu_out, &cpu_out, "after-redo");

        // Single-submit sync_and_present with live stroke + COPY_DST hardware copy
        let live = Stroke::new(
            ToolType::Pen,
            vec![Point::new(25.0, 120.0), Point::new(150.0, 120.0)],
            "#ff0000",
            10.0,
        );
        let (target_tex, target_view) = ctx.create_offscreen_target(pw, ph);
        gpu.sync_and_present(
            &ctx,
            ctrl.strokes(),
            true,
            Some(&target_tex),
            &target_view,
            Some(&live),
            true,
        );
        let gpu_live = readback_texture_bgra(&ctx, &target_tex, pw, ph).unwrap();
        cpu.paint(Some(&live), PxRect::full(pw, ph), &mut cpu_out);
        assert_matches_cpu(&gpu_live, &cpu_out, "with-live-stroke");

        // Clear releases GPU layers
        ctrl.clear_screen();
        gpu.sync(&ctx, ctrl.strokes());
        assert!(!gpu.holds_pixels());
    }
}
