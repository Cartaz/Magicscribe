//! GPU-accelerated stroke rasterizer and per-monitor canvas cache powered by `wgpu` (Vulkan).
//!
//! Renders all six MagicScribe tools (`Pen`, `Smooth`, `Eraser`, `Line`, `Rect`, `Circle`) in
//! 1× analytical SDF anti-aliasing with per-stroke monotonic depth bands (`CompareFunction::Greater`)
//! so overlapping segments within a stroke union seamlessly with zero double-blending artifacts,
//! scissored in-place updates (`LoadOp::Load`) without MSAA or scratch textures, single-submit
//! `sync_and_present`, and full texture release on clear/drop.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::rc::Rc;

use bytemuck::{Pod, Zeroable};
use ms_core::smooth::build_smooth_geometry;
use ms_core::{Point, Stroke, ToolType, UNDO_MAX_DEPTH};
use raw_window_handle::{
    RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle,
};
use tracing::{info, warn};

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
}

impl GpuContext {
    /// Initializes a Vulkan `wgpu` context. Returns `None` if disabled via
    /// `MAGICSCRIBE_RENDERER=cpu` or if no hardware Vulkan adapter is available.
    pub fn new() -> Option<Self> {
        if std::env::var("MAGICSCRIBE_RENDERER")
            .is_ok_and(|v| v.eq_ignore_ascii_case("cpu"))
        {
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

        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("magicscribe-gpu"),
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            ..Default::default()
        }))
        .inspect_err(|err| warn!("Inizializzazione device Vulkan fallita, fallback CPU: {err}"))
        .ok()?;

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
    /// Logical-coordinate primitives cached once per stroke (dropped on clear or freeze).
    instances: Vec<PrimInstance>,
}

/// Per-monitor GPU raster cache of committed strokes.
pub struct GpuCanvas {
    origin: Point,
    logical_width: f64,
    logical_height: f64,
    scale: f64,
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
    batches: Vec<(bool, u32, u32)>,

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
        Self {
            origin,
            logical_width,
            logical_height,
            scale: scale.max(1.0 / 120.0),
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

    pub fn to_px(&self, rect: LogicalRect) -> Option<PxRect> {
        let (w, h) = self.physical_size();
        let x = (rect.x - self.origin.x) * self.scale;
        let y = (rect.y - self.origin.y) * self.scale;
        PxRect::clipped(x, y, x + rect.w * self.scale, y + rect.h * self.scale, w, h)
    }

    /// Updates monitor geometry; returns `true` if changed. Keeps cached logical stroke meshes
    /// so scale changes re-rasterize on GPU with zero CPU re-tessellation.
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
        self.staging.clear();
        self.staging.shrink_to_fit();
        self.batches.clear();
    }

    /// Synchronizes the GPU committed texture with `strokes`. Returns changed pixel bounds.
    pub fn sync(&mut self, ctx: &GpuContext, strokes: &[Rc<Stroke>]) -> Option<PxRect> {
        let mut enc = ctx.device.create_command_encoder(&Default::default());
        let (dirty, recorded) = self.sync_into(ctx, strokes, &mut enc);
        if recorded {
            ctx.queue.submit(Some(enc.finish()));
            self.upload_cursor = 0;
        }
        dirty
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
        let (dirty, _) = self.sync_into(ctx, strokes, &mut enc);

        if live.is_none() && (!visible || strokes.is_empty()) {
            record_clear_view(&mut enc, target_view);
        } else {
            self.record_present(ctx, target_tex, target_view, live, &mut enc);
        }

        ctx.queue.submit(Some(enc.finish()));
        self.upload_cursor = 0;
        if wait_gpu {
            let _ = ctx.device.poll(wgpu::PollType::wait_indefinitely());
        }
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
        ctx.queue.submit(Some(enc.finish()));
        self.upload_cursor = 0;
        if wait_gpu {
            let _ = ctx.device.poll(wgpu::PollType::wait_indefinitely());
        }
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
        for stroke in &strokes[common..] {
            self.painted.push(StrokeEntry {
                id: stroke.id,
                is_eraser: stroke.tool_type == ToolType::Eraser,
                bounds: stroke_bounds(stroke),
                instances: tessellate_stroke(stroke),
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
            let clip = self.to_logical(full);
            let any_on_monitor = self
                .painted
                .iter()
                .any(|p| p.bounds.is_some_and(|b| b.intersects(&clip)));
            if !any_on_monitor {
                self.layers = None;
                self.base_len = 0;
                return (None, false);
            }
            for (i, entry) in self.painted.iter_mut().enumerate() {
                if entry.instances.is_empty() {
                    entry.instances = tessellate_stroke(&strokes[i]);
                }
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
            if let Some(layers) = &mut self.layers {
                layers.base = None;
            }
            self.base_len = 0;
            for (i, entry) in self.painted.iter_mut().enumerate() {
                if entry.instances.is_empty() {
                    entry.instances = tessellate_stroke(&strokes[i]);
                }
            }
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
                tessellate_stroke_into(live_stroke, 0.5, 0.4, &mut self.staging);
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

    fn stage_strokes(&mut self, range: std::ops::Range<usize>, clip: LogicalRect) -> usize {
        self.staging.clear();
        self.batches.clear();
        let mut selected: Vec<usize> = Vec::new();
        for i in range {
            if let Some(b) = self.painted[i].bounds
                && b.intersects(&clip)
                && !self.painted[i].instances.is_empty()
            {
                selected.push(i);
            }
        }
        let count = selected.len();
        if count == 0 {
            return 0;
        }
        self.strokes_rasterized += count;
        let step = 1.0 / (count as f32 + 2.0);
        let z_span = 0.8 * step;
        for (ord, &idx) in selected.iter().enumerate() {
            let z_base = (ord as f32 + 1.0) * step;
            let entry = &self.painted[idx];
            let start = self.staging.len() as u32;
            for &inst in &entry.instances {
                let mut patched = inst;
                patched.z_base = z_base;
                patched.z_span = z_span;
                self.staging.push(patched);
            }
            let n = self.staging.len() as u32 - start;
            if n > 0 {
                if let Some(last) = self.batches.last_mut()
                    && last.0 == entry.is_eraser
                    && last.1 + last.2 == start
                {
                    last.2 += n;
                } else {
                    self.batches.push((entry.is_eraser, start, n));
                }
            }
        }
        count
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

    fn rebuild_from_scratch(
        &mut self,
        ctx: &GpuContext,
        strokes: &[Rc<Stroke>],
        enc: &mut wgpu::CommandEncoder,
    ) {
        let (pw, ph) = self.physical_size();
        let full = PxRect::full(pw, ph);
        let clip = self.to_logical(full);
        self.layers = Some(GpuLayers::new(ctx, pw, ph, self.origin, self.scale));
        self.base_len = 0;

        if strokes.len() > self.undo_reach {
            let target = strokes.len() - self.undo_reach;
            self.freeze_base_from_scratch(ctx, target, clip, enc);

            let tail_count = self.stage_strokes(target..self.painted.len(), clip);
            let slice_bytes = if tail_count > 0 {
                Some(self.upload_staging(ctx))
            } else {
                None
            };
            let layers = self.layers.as_ref().expect("layers");
            let copy_size = wgpu::Extent3d {
                width: pw,
                height: ph,
                depth_or_array_layers: 1,
            };
            let copied_base = if let Some(base) = &layers.base {
                enc.copy_texture_to_texture(
                    base.tex.as_image_copy(),
                    layers.committed.tex.as_image_copy(),
                    copy_size,
                );
                true
            } else {
                false
            };

            if tail_count > 0 || !copied_base {
                let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("ms-rebuild-tail"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &layers.committed.view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: if copied_base {
                                wgpu::LoadOp::Load
                            } else {
                                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
                            },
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
                if let Some((byte_start, byte_end)) = slice_bytes
                    && let Some((ibuf, _)) = &self.instance_buf
                {
                    rp.set_bind_group(0, &layers.uniform_bg, &[]);
                    rp.set_vertex_buffer(0, ibuf.slice(byte_start..byte_end));
                    for &(is_eraser, start, count) in &self.batches {
                        rp.set_pipeline(if is_eraser {
                            &ctx.pipe_clear
                        } else {
                            &ctx.pipe_over
                        });
                        rp.draw(0..6, start..(start + count));
                    }
                }
            }
            return;
        }

        let drawn = self.stage_strokes(0..self.painted.len(), clip);
        let slice_bytes = if drawn > 0 {
            Some(self.upload_staging(ctx))
        } else {
            None
        };
        let layers = self.layers.as_ref().expect("layers");
        let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("ms-rebuild"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &layers.committed.view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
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
        if let Some((byte_start, byte_end)) = slice_bytes
            && let Some((ibuf, _)) = &self.instance_buf
        {
            rp.set_bind_group(0, &layers.uniform_bg, &[]);
            rp.set_vertex_buffer(0, ibuf.slice(byte_start..byte_end));
            for &(is_eraser, start, count) in &self.batches {
                rp.set_pipeline(if is_eraser {
                    &ctx.pipe_clear
                } else {
                    &ctx.pipe_over
                });
                rp.draw(0..6, start..(start + count));
            }
        }
    }

    fn append_range(
        &mut self,
        ctx: &GpuContext,
        range: std::ops::Range<usize>,
        dirty: PxRect,
        enc: &mut wgpu::CommandEncoder,
    ) {
        let clip = self.to_logical(dirty);
        let drawn = self.stage_strokes(range, clip);
        if drawn == 0 {
            return;
        }
        let (byte_start, byte_end) = self.upload_staging(ctx);
        let layers = self.layers.as_ref().expect("layers");

        // Direct scissored in-place append onto `committed` (`LoadOp::Load`, zero full-screen blit).
        let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("ms-append"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &layers.committed.view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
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
        rp.set_scissor_rect(dirty.x, dirty.y, dirty.w, dirty.h);
        if let Some((ibuf, _)) = &self.instance_buf {
            rp.set_bind_group(0, &layers.uniform_bg, &[]);
            rp.set_vertex_buffer(0, ibuf.slice(byte_start..byte_end));
            for &(is_eraser, start, count) in &self.batches {
                rp.set_pipeline(if is_eraser {
                    &ctx.pipe_clear
                } else {
                    &ctx.pipe_over
                });
                rp.draw(0..6, start..(start + count));
            }
        }
    }

    fn repaint(&mut self, ctx: &GpuContext, dirty: PxRect, enc: &mut wgpu::CommandEncoder) {
        let (pw, ph) = self.physical_size();
        let is_full = dirty.x == 0 && dirty.y == 0 && dirty.w == pw && dirty.h == ph;
        let clip = self.to_logical(dirty);
        let drawn = self.stage_strokes(self.base_len..self.painted.len(), clip);
        let slice_bytes = if drawn > 0 {
            Some(self.upload_staging(ctx))
        } else {
            None
        };

        let had_layers = self.layers.is_some();
        if !had_layers {
            self.layers = Some(GpuLayers::new(ctx, pw, ph, self.origin, self.scale));
        }
        let layers = self.layers.as_ref().expect("layers");

        let use_partial = had_layers && !is_full;
        let color_load = if use_partial {
            wgpu::LoadOp::Load
        } else {
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
        };

        let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("ms-repaint"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &layers.committed.view,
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

        if use_partial {
            rp.set_scissor_rect(dirty.x, dirty.y, dirty.w, dirty.h);
            if let Some(base) = &layers.base {
                rp.set_pipeline(&ctx.pipe_blit_depth);
                rp.set_bind_group(0, &base.bg, &[]);
                rp.draw(0..3, 0..1);
            } else {
                rp.set_pipeline(&ctx.pipe_clear_scissor);
                rp.draw(0..3, 0..1);
            }
        } else if let Some(base) = &layers.base {
            rp.set_pipeline(&ctx.pipe_blit_depth);
            rp.set_bind_group(0, &base.bg, &[]);
            rp.draw(0..3, 0..1);
        }

        if let Some((byte_start, byte_end)) = slice_bytes
            && let Some((ibuf, _)) = &self.instance_buf
        {
            rp.set_bind_group(0, &layers.uniform_bg, &[]);
            rp.set_vertex_buffer(0, ibuf.slice(byte_start..byte_end));
            for &(is_eraser, start, count) in &self.batches {
                rp.set_pipeline(if is_eraser {
                    &ctx.pipe_clear
                } else {
                    &ctx.pipe_over
                });
                rp.draw(0..6, start..(start + count));
            }
        }
    }

    fn advance_base(&mut self, ctx: &GpuContext, enc: &mut wgpu::CommandEncoder) {
        if self.painted.len() <= self.base_len + self.undo_reach {
            return;
        }
        let target = self.painted.len() - self.undo_reach;
        let (pw, ph) = self.physical_size();
        let clip = self.to_logical(PxRect::full(pw, ph));
        let drawn = self.stage_strokes(self.base_len..target, clip);
        if drawn == 0 {
            self.release_frozen_meshes(self.base_len..target);
            self.base_len = target;
            return;
        }
        let (byte_start, byte_end) = self.upload_staging(ctx);

        let layers = self.layers.as_mut().expect("layers");
        let had_base = layers.base.is_some();
        layers.ensure_base(ctx);
        let base_view = &layers.base.as_ref().expect("base").view;

        let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("ms-advance-base"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: base_view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: if had_base {
                        wgpu::LoadOp::Load
                    } else {
                        wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
                    },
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
        if let Some((ibuf, _)) = &self.instance_buf {
            rp.set_bind_group(0, &layers.uniform_bg, &[]);
            rp.set_vertex_buffer(0, ibuf.slice(byte_start..byte_end));
            for &(is_eraser, start, count) in &self.batches {
                rp.set_pipeline(if is_eraser {
                    &ctx.pipe_clear
                } else {
                    &ctx.pipe_over
                });
                rp.draw(0..6, start..(start + count));
            }
        }
        drop(rp);
        self.release_frozen_meshes(self.base_len..target);
        self.base_len = target;
    }

    fn freeze_base_from_scratch(
        &mut self,
        ctx: &GpuContext,
        target: usize,
        clip: LogicalRect,
        enc: &mut wgpu::CommandEncoder,
    ) {
        let drawn = self.stage_strokes(0..target, clip);
        if drawn == 0 {
            self.release_frozen_meshes(0..target);
            self.base_len = target;
            return;
        }
        let (byte_start, byte_end) = self.upload_staging(ctx);
        let layers = self.layers.as_mut().expect("layers");
        layers.ensure_base(ctx);
        let base_view = &layers.base.as_ref().expect("base").view;
        let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("ms-freeze-base"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: base_view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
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
        if let Some((ibuf, _)) = &self.instance_buf {
            rp.set_bind_group(0, &layers.uniform_bg, &[]);
            rp.set_vertex_buffer(0, ibuf.slice(byte_start..byte_end));
            for &(is_eraser, start, count) in &self.batches {
                rp.set_pipeline(if is_eraser {
                    &ctx.pipe_clear
                } else {
                    &ctx.pipe_over
                });
                rp.draw(0..6, start..(start + count));
            }
        }
        drop(rp);
        self.release_frozen_meshes(0..target);
        self.base_len = target;
    }

    fn release_frozen_meshes(&mut self, range: std::ops::Range<usize>) {
        for entry in &mut self.painted[range] {
            entry.instances = Vec::new();
        }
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

/// Maximum logical-pixel deviation allowed when simplifying dense polyline capsules for GPU
/// rasterization. Keeps every curve visually identical to `< 0.15 px` while eliminating 6x-20x
/// dense-sample capsule overdraw on wide strokes and 500Hz smooth curves.
const GPU_TESSELLATE_TOL_SQ: f64 = 0.15 * 0.15;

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

fn tessellate_stroke(stroke: &Stroke) -> Vec<PrimInstance> {
    let mut out = Vec::new();
    tessellate_stroke_into(stroke, 0.0, 0.0, &mut out);
    out
}

fn tessellate_stroke_into(stroke: &Stroke, z_base: f32, z_span: f32, out: &mut Vec<PrimInstance>) {
    if stroke.points.is_empty() {
        return;
    }
    let color_rgba8 = stroke_rgba8(stroke);
    let radius = (stroke.size * 0.5) as f32;

    match stroke.tool_type {
        ToolType::Pen | ToolType::Eraser => {
            emit_simplified_capsules(
                &stroke.points,
                GPU_TESSELLATE_TOL_SQ,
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
                out.push(PrimInstance {
                    ax: start_pt.x as f32,
                    ay: start_pt.y as f32,
                    bx: start_pt.x as f32,
                    by: start_pt.y as f32,
                    radius,
                    z_base,
                    z_span,
                    color_rgba8,
                });
                return;
            }
            let mut poly = Vec::with_capacity(segments.len() * 2 + 8);
            poly.push(start_pt);
            for seg in &segments {
                // Wang's flatness bound for cubic Bezier subdivision (error <= 0.15 px, zero sqrt on flat segments)
                let dx1 = seg.b0.x - 2.0 * seg.b1.x + seg.b2.x;
                let dy1 = seg.b0.y - 2.0 * seg.b1.y + seg.b2.y;
                let dx2 = seg.b1.x - 2.0 * seg.b2.x + seg.b3.x;
                let dy2 = seg.b1.y - 2.0 * seg.b2.y + seg.b3.y;
                let err2 = (dx1 * dx1 + dy1 * dy1).max(dx2 * dx2 + dy2 * dy2);
                let steps = if err2 <= 0.04 {
                    1usize
                } else {
                    ((5.0 * err2.sqrt()).sqrt().ceil() as usize).clamp(2, 12)
                };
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
                let err2 = dx * dx + dy * dy;
                let steps = if err2 <= 0.04 {
                    1usize
                } else {
                    ((5.0 * err2.sqrt()).sqrt().ceil() as usize).clamp(2, 12)
                };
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
            emit_simplified_capsules(
                &poly,
                GPU_TESSELLATE_TOL_SQ,
                radius,
                z_base,
                z_span,
                color_rgba8,
                out,
            );
        }
        ToolType::Line => {
            if stroke.points.len() >= 2 {
                let a = stroke.points[0];
                let b = *stroke.points.last().expect("len >= 2");
                out.push(PrimInstance {
                    ax: a.x as f32,
                    ay: a.y as f32,
                    bx: b.x as f32,
                    by: b.y as f32,
                    radius,
                    z_base,
                    z_span,
                    color_rgba8,
                });
            }
        }
        ToolType::Rect => {
            if stroke.points.len() >= 2 {
                let a = stroke.points[0];
                let b = *stroke.points.last().expect("len >= 2");
                let left = a.x.min(b.x) as f32;
                let right = a.x.max(b.x) as f32;
                let top = a.y.min(b.y) as f32;
                let bottom = a.y.max(b.y) as f32;
                if left < right && top < bottom {
                    let h = radius.max(0.25);
                    // Four sharp mitered bars matching `LineJoin::Miter`.
                    let bars = [
                        (left - h, top - h, right + h, top + h),
                        (left - h, bottom - h, right + h, bottom + h),
                        (left - h, top - h, left + h, bottom + h),
                        (right - h, top - h, right + h, bottom + h),
                    ];
                    for (x0, y0, x1, y1) in bars {
                        out.push(PrimInstance {
                            ax: x0,
                            ay: y0,
                            bx: x1,
                            by: y1,
                            radius: -1.0,
                            z_base,
                            z_span,
                            color_rgba8,
                        });
                    }
                }
            }
        }
        ToolType::Circle => {
            if stroke.points.len() >= 2 {
                let a = stroke.points[0];
                let b = *stroke.points.last().expect("len >= 2");
                let left = a.x.min(b.x);
                let right = a.x.max(b.x);
                let top = a.y.min(b.y);
                let bottom = a.y.max(b.y);
                if left < right && top < bottom {
                    let cx = 0.5 * (left + right);
                    let cy = 0.5 * (top + bottom);
                    let rx = 0.5 * (right - left);
                    let ry = 0.5 * (bottom - top);
                    let perim = std::f64::consts::PI
                        * (3.0 * (rx + ry) - ((3.0 * rx + ry) * (rx + 3.0 * ry)).sqrt());
                    let n = ((perim / 4.0).ceil() as usize).clamp(32, 160);
                    out.reserve(n);
                    for k in 0..n {
                        let t0 = (k as f64 / n as f64) * std::f64::consts::TAU;
                        let t1 = ((k + 1) as f64 / n as f64) * std::f64::consts::TAU;
                        out.push(PrimInstance {
                            ax: (cx + rx * t0.cos()) as f32,
                            ay: (cy + ry * t0.sin()) as f32,
                            bx: (cx + rx * t1.cos()) as f32,
                            by: (cy + ry * t1.sin()) as f32,
                            radius,
                            z_base,
                            z_span,
                            color_rgba8,
                        });
                    }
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

    fn assert_matches_cpu(gpu: &[u8], cpu: &[u8], label: &str) {
        assert_eq!(gpu.len(), cpu.len());
        let mut interior_mismatches = 0usize;
        let mut color_edge_diffs = 0usize;
        let mut total_px = 0usize;
        for (g, c) in gpu.as_chunks::<4>().0.iter().zip(cpu.as_chunks::<4>().0) {
            total_px += 1;
            let ga = g[3];
            let ca = c[3];
            if (ga == 255 && ca == 0) || (ga == 0 && ca == 255) {
                interior_mismatches += 1;
            } else if ga == 255
                && ca == 255
                && (g[0].abs_diff(c[0]) > 48
                    || g[1].abs_diff(c[1]) > 48
                    || g[2].abs_diff(c[2]) > 48)
            {
                color_edge_diffs += 1;
            }
        }
        assert!(
            interior_mismatches * 400 <= total_px,
            "{label}: too many alpha interior mismatches ({interior_mismatches}/{total_px})"
        );
        assert!(
            color_edge_diffs * 400 <= total_px,
            "{label}: too many opaque color mismatches ({color_edge_diffs}/{total_px})"
        );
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
