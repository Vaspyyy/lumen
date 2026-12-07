//! Native `ash` Vulkan cell-grid renderer using precompiled SPIR-V shaders,
//! persistent `VkPipelineCache`, persistently mapped per-pane `GpuCell` SSBOs,
//! incremental glyph-atlas uploads, analytical SDF quads/icons/Gaussian shadows,
//! and cached RGBA8 textures for Kitty inline images and background pictures.

use std::collections::HashMap;
use std::ffi::{CStr, c_void};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use ash::khr::{surface as khr_surface, swapchain as khr_swapchain, wayland_surface as khr_wayland};
use ash::vk;
use bytemuck::{Pod, Zeroable};

use crate::fonts::{Atlas, FontSystem};
use crate::graphics::RenderImage;

const GRID_VERT_SPV: &[u8] = include_bytes!("spv/grid.vert.spv");
const GRID_FRAG_SPV: &[u8] = include_bytes!("spv/grid.frag.spv");
const QUAD_VERT_SPV: &[u8] = include_bytes!("spv/quad.vert.spv");
const QUAD_FRAG_SPV: &[u8] = include_bytes!("spv/quad.frag.spv");
const IMAGE_VERT_SPV: &[u8] = include_bytes!("spv/image.vert.spv");
const IMAGE_FRAG_SPV: &[u8] = include_bytes!("spv/image.frag.spv");

const FRAMES_IN_FLIGHT: usize = 2;

/// 32-byte per-cell GPU record read by `grid.vert` / `grid.frag` (1 instanced draw per pass).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct GpuCell {
    pub fg: u32,
    pub bg: u32,
    pub ul: u32,
    /// Bits 0..2: underline kind (0=none,1=single,2=double,3=curl,4=dot,5=dash),
    /// bit 3: strikeout, bit 4: is_color_glyph, bit 5: has_glyph, bit 6: wide_char.
    pub flags: u32,
    /// Packed `u16 x | (u16 y << 16)` in atlas pixels.
    pub uv_xy: u32,
    /// Packed `u16 w | (u16 h << 16)` in atlas pixels.
    pub uv_wh: u32,
    /// Packed `i16 left | (i16 top_from_cell_top << 16)` in physical pixels.
    pub glyph_off: u32,
    pub pad: u32,
}

const _: () = assert!(std::mem::size_of::<GpuCell>() == 32);

/// 64-byte per-instance GPU record for SDF rounded rects, gradients, Gaussian shadows,
/// crisp vector icons, hollow outlines, and overlay/UI glyphs.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct GpuQuad {
    pub rect: [f32; 4],
    pub clip: [f32; 4],
    pub color: u32,
    pub color2: u32,
    pub kind: u32,
    pub flags: u32,
    pub p0: f32,
    pub p1: f32,
    pub p2: f32,
    pub p3: f32,
}

const _: () = assert!(std::mem::size_of::<GpuQuad>() == 64);

pub mod quad_kind {
    pub const RECT: u32 = 0;
    pub const SHADOW: u32 = 1;
    pub const ICON_CLOSE: u32 = 2;
    pub const ICON_PLUS: u32 = 3;
    pub const ICON_MINIMIZE: u32 = 4;
    pub const ICON_MAXIMIZE: u32 = 5;
    pub const ICON_RESTORE: u32 = 6;
    pub const ICON_SEARCH: u32 = 7;
    pub const ICON_PULSE: u32 = 8;
    pub const GLYPH_MONO: u32 = 9;
    pub const GLYPH_COLOR: u32 = 10;
    pub const HOLLOW: u32 = 11;
}

pub mod quad_flag {
    pub const GRADIENT: u32 = 1 << 0;
    pub const WIN_CLIP: u32 = 1 << 1;
    pub const SHADOW_CUTOUT: u32 = 1 << 2;
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct GridPush {
    viewport: [f32; 2],
    origin: [f32; 2],
    cell_size: [f32; 2],
    cols: u32,
    pass_kind: u32,
    underline_y: f32,
    strike_y: f32,
    stroke: f32,
    corner_r: f32,
    win_rect: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct QuadPush {
    viewport: [f32; 2],
    corner_r: f32,
    pad: f32,
    win_rect: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct ImagePush {
    viewport: [f32; 2],
    opacity: f32,
    corner_r: f32,
    rect: [f32; 4],
    clip: [f32; 4],
    uv: [f32; 4],
    win_rect: [f32; 4],
}

/// Textured image quad draw command submitted during a frame.
#[derive(Clone)]
pub struct ImageDraw {
    pub image: Arc<RenderImage>,
    /// Full destination rect `[x, y, w, h]` in physical pixels.
    pub rect: [f32; 4],
    /// Clip rect `[x0, y0, x1, y1]` in physical pixels.
    pub clip: [f32; 4],
    /// Normalized UV rect `[u0, v0, u1, v1]`.
    pub uv: [f32; 4],
    pub opacity: f32,
    pub apply_win_clip: bool,
}

/// Ordered draw layer entry so backgrounds, pane grids, Kitty images, block elements,
/// cursors, inactive dims, tab bar, search bar, notices, and tooltips compose accurately.
pub struct PaneDraw {
    pub pane_id: u64,
    pub origin_px: [f32; 2],
    pub cell_size_px: [f32; 2],
    pub cols: u32,
    pub rows: u32,
    pub underline_y_px: f32,
    pub strike_y_px: f32,
    pub stroke_px: f32,
    pub scissor_px: [i32; 4],
    pub ground_quads: std::ops::Range<u32>,
    pub pre_fg_quads: std::ops::Range<u32>,
    pub post_fg_quads: std::ops::Range<u32>,
    pub images: Vec<ImageDraw>,
}

/// Complete scene submitted for one window frame.
pub struct FrameScene {
    pub width_px: u32,
    pub height_px: u32,
    pub opaque: bool,
    pub win_rect_px: [f32; 4],
    pub corner_r_px: f32,
    pub bg_quads: std::ops::Range<u32>,
    pub bg_image: Option<ImageDraw>,
    pub panes: Vec<PaneDraw>,
    pub overlay_quads: std::ops::Range<u32>,
    pub quads: Vec<GpuQuad>,
}

// ---------------------------------------------------------------------------
// Prewarm slot so Vulkan instance + device init overlaps config & font load.
// ---------------------------------------------------------------------------

type PrewarmSlot = Mutex<Option<std::thread::JoinHandle<Result<Arc<VkShared>, String>>>>;
static PREWARM: OnceLock<PrewarmSlot> = OnceLock::new();

pub fn prewarm() {
    let slot = PREWARM.get_or_init(|| Mutex::new(None));
    let mut guard = slot.lock().unwrap();
    if guard.is_none() {
        *guard = std::thread::Builder::new().name("vk-prewarm".into()).spawn(VkShared::create).ok();
    }
}

pub fn finish_prewarm() {
    if let Some(slot) = PREWARM.get()
        && let Some(handle) = slot.lock().unwrap().take()
    {
        let _ = handle.join();
    }
}

fn take_or_create_shared() -> Result<Arc<VkShared>, String> {
    if let Some(slot) = PREWARM.get()
        && let Some(handle) = slot.lock().unwrap().take()
        && let Ok(res) = handle.join()
    {
        return res;
    }
    VkShared::create()
}

/// Shared Vulkan instance, physical device, logical device, graphics queue, and pipeline cache.
pub struct VkShared {
    _entry: ash::Entry,
    instance: ash::Instance,
    surface_fn: khr_surface::Instance,
    wayland_fn: khr_wayland::Instance,
    phys: vk::PhysicalDevice,
    mem_props: vk::PhysicalDeviceMemoryProperties,
    queue_family: u32,
    device: ash::Device,
    swapchain_fn: khr_swapchain::Device,
    queue: vk::Queue,
    pipeline_cache: vk::PipelineCache,
    cache_path: Option<PathBuf>,
    cache_initial_len: usize,
    grid_vert: vk::ShaderModule,
    grid_frag: vk::ShaderModule,
    quad_vert: vk::ShaderModule,
    quad_frag: vk::ShaderModule,
    image_vert: vk::ShaderModule,
    image_frag: vk::ShaderModule,
    sampler_nearest: vk::Sampler,
    sampler_linear: vk::Sampler,
    grid_set_layout: vk::DescriptorSetLayout,
    image_set_layout: vk::DescriptorSetLayout,
    grid_pipe_layout: vk::PipelineLayout,
    quad_pipe_layout: vk::PipelineLayout,
    image_pipe_layout: vk::PipelineLayout,
}

// SAFETY: `VkShared` is created on a worker thread and handed to the single-threaded UI loop;
// `ash::Device` and handles are safe to send across threads.
unsafe impl Send for VkShared {}
unsafe impl Sync for VkShared {}

impl VkShared {
    fn create() -> Result<Arc<Self>, String> {
        // SAFETY: Loads system `libvulkan.so.1` via `dlopen`.
        let entry = unsafe { ash::Entry::load() }.map_err(|e| format!("can't load Vulkan loader: {e}"))?;

        let major: u32 = env!("CARGO_PKG_VERSION_MAJOR").parse().unwrap_or(0);
        let minor: u32 = env!("CARGO_PKG_VERSION_MINOR").parse().unwrap_or(0);
        let patch: u32 = env!("CARGO_PKG_VERSION_PATCH").parse().unwrap_or(0);
        let app_info = vk::ApplicationInfo::default()
            .application_name(c"lumen")
            .application_version(vk::make_api_version(0, major, minor, patch))
            .engine_name(c"lumen-vk")
            .api_version(vk::API_VERSION_1_2);

        let exts = [khr_surface::NAME.as_ptr(), khr_wayland::NAME.as_ptr()];
        let create_info = vk::InstanceCreateInfo::default().application_info(&app_info).enabled_extension_names(&exts);

        let instance = unsafe { entry.create_instance(&create_info, None) }
            .map_err(|e| format!("vkCreateInstance failed: {e}"))?;
        let surface_fn = khr_surface::Instance::new(&entry, &instance);
        let wayland_fn = khr_wayland::Instance::new(&entry, &instance);

        let devices = unsafe { instance.enumerate_physical_devices() }
            .map_err(|e| format!("vkEnumeratePhysicalDevices failed: {e}"))?;
        if devices.is_empty() {
            return Err("no Vulkan GPU found".into());
        }

        // Prefer integrated or discrete GPUs over software rasterizers, with discrete ranked highest.
        let mut best: Option<(i32, vk::PhysicalDevice, u32, vk::PhysicalDeviceProperties)> = None;
        for dev in devices {
            let props = unsafe { instance.get_physical_device_properties(dev) };
            let qprops = unsafe { instance.get_physical_device_queue_family_properties(dev) };
            let Some(qf) = qprops.iter().position(|q| q.queue_flags.contains(vk::QueueFlags::GRAPHICS)) else {
                continue;
            };
            let ext_ok = unsafe { instance.enumerate_device_extension_properties(dev) }
                .map(|list| {
                    list.iter().any(|e| {
                        let name = unsafe { CStr::from_ptr(e.extension_name.as_ptr()) };
                        name == khr_swapchain::NAME
                    })
                })
                .unwrap_or(false);
            if !ext_ok {
                continue;
            }
            let score = match props.device_type {
                vk::PhysicalDeviceType::DISCRETE_GPU => 300,
                vk::PhysicalDeviceType::INTEGRATED_GPU => 200,
                vk::PhysicalDeviceType::VIRTUAL_GPU => 100,
                vk::PhysicalDeviceType::CPU => 50,
                _ => 10,
            };
            if best.as_ref().is_none_or(|b| score > b.0) {
                best = Some((score, dev, qf as u32, props));
            }
        }
        let (_, phys, queue_family, props) = best.ok_or_else(|| "no suitable Vulkan graphics device".to_string())?;
        let mem_props = unsafe { instance.get_physical_device_memory_properties(phys) };

        let prio = [1.0f32];
        let q_info = [vk::DeviceQueueCreateInfo::default().queue_family_index(queue_family).queue_priorities(&prio)];
        let dev_exts = [khr_swapchain::NAME.as_ptr()];
        let dev_info = vk::DeviceCreateInfo::default().queue_create_infos(&q_info).enabled_extension_names(&dev_exts);
        let device = unsafe { instance.create_device(phys, &dev_info, None) }
            .map_err(|e| format!("vkCreateDevice failed: {e}"))?;
        let swapchain_fn = khr_swapchain::Device::new(&instance, &device);
        let queue = unsafe { device.get_device_queue(queue_family, 0) };

        // Load persistent VkPipelineCache from `$XDG_CACHE_HOME/lumen/`.
        let cache_path = pipeline_cache_path(&props);
        let initial_bytes = cache_path.as_deref().and_then(|p| std::fs::read(p).ok()).unwrap_or_default();
        let cache_initial_len = initial_bytes.len();
        let pc_info = vk::PipelineCacheCreateInfo::default().initial_data(&initial_bytes);
        let pipeline_cache =
            unsafe { device.create_pipeline_cache(&pc_info, None) }.unwrap_or(vk::PipelineCache::null());

        let grid_vert = load_shader(&device, GRID_VERT_SPV)?;
        let grid_frag = load_shader(&device, GRID_FRAG_SPV)?;
        let quad_vert = load_shader(&device, QUAD_VERT_SPV)?;
        let quad_frag = load_shader(&device, QUAD_FRAG_SPV)?;
        let image_vert = load_shader(&device, IMAGE_VERT_SPV)?;
        let image_frag = load_shader(&device, IMAGE_FRAG_SPV)?;

        let sampler_nearest = unsafe {
            device.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::NEAREST)
                    .min_filter(vk::Filter::NEAREST)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                None,
            )
        }
        .map_err(|e| format!("create_sampler failed: {e}"))?;

        let sampler_linear = unsafe {
            device.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::LINEAR)
                    .min_filter(vk::Filter::LINEAR)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                None,
            )
        }
        .map_err(|e| format!("create_sampler failed: {e}"))?;

        let grid_bindings = [
            vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::VERTEX),
            vk::DescriptorSetLayoutBinding::default()
                .binding(1)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default()
                .binding(2)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT),
        ];
        let grid_set_layout = unsafe {
            device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&grid_bindings),
                None,
            )
        }
        .map_err(|e| format!("create_descriptor_set_layout failed: {e}"))?;

        let image_bindings = [vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
        let image_set_layout = unsafe {
            device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&image_bindings),
                None,
            )
        }
        .map_err(|e| format!("create_descriptor_set_layout failed: {e}"))?;

        let grid_pc = [vk::PushConstantRange::default()
            .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT)
            .offset(0)
            .size(std::mem::size_of::<GridPush>() as u32)];
        let grid_pipe_layout = unsafe {
            device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default().set_layouts(&[grid_set_layout]).push_constant_ranges(&grid_pc),
                None,
            )
        }
        .map_err(|e| format!("create_pipeline_layout failed: {e}"))?;

        let quad_pc = [vk::PushConstantRange::default()
            .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT)
            .offset(0)
            .size(std::mem::size_of::<QuadPush>() as u32)];
        let quad_pipe_layout = unsafe {
            device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default().set_layouts(&[grid_set_layout]).push_constant_ranges(&quad_pc),
                None,
            )
        }
        .map_err(|e| format!("create_pipeline_layout failed: {e}"))?;

        let image_pc = [vk::PushConstantRange::default()
            .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT)
            .offset(0)
            .size(std::mem::size_of::<ImagePush>() as u32)];
        let image_pipe_layout = unsafe {
            device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&[image_set_layout])
                    .push_constant_ranges(&image_pc),
                None,
            )
        }
        .map_err(|e| format!("create_pipeline_layout failed: {e}"))?;

        Ok(Arc::new(Self {
            _entry: entry,
            instance,
            surface_fn,
            wayland_fn,
            phys,
            mem_props,
            queue_family,
            device,
            swapchain_fn,
            queue,
            pipeline_cache,
            cache_path,
            cache_initial_len,
            grid_vert,
            grid_frag,
            quad_vert,
            quad_frag,
            image_vert,
            image_frag,
            sampler_nearest,
            sampler_linear,
            grid_set_layout,
            image_set_layout,
            grid_pipe_layout,
            quad_pipe_layout,
            image_pipe_layout,
        }))
    }

    fn save_pipeline_cache(&self) {
        let Some(ref path) = self.cache_path else { return };
        if self.pipeline_cache == vk::PipelineCache::null() {
            return;
        }
        let Ok(data) = (unsafe { self.device.get_pipeline_cache_data(self.pipeline_cache) }) else {
            return;
        };
        if data.is_empty() || data.len() == self.cache_initial_len {
            return;
        }
        let path = path.clone();
        let _ = std::thread::Builder::new().name("vk-cache-save".into()).spawn(move || {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
            if std::fs::write(&tmp, &data).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        });
    }

    fn find_memory_type(&self, type_bits: u32, flags: vk::MemoryPropertyFlags) -> Result<u32, String> {
        for i in 0..self.mem_props.memory_type_count {
            if (type_bits & (1 << i)) != 0 && self.mem_props.memory_types[i as usize].property_flags.contains(flags) {
                return Ok(i);
            }
        }
        Err(format!("no Vulkan memory type matching {:#x}", flags.as_raw()))
    }

    fn create_host_buffer(&self, size: u64, usage: vk::BufferUsageFlags) -> Result<HostBuffer, String> {
        let size = size.max(256);
        let info = vk::BufferCreateInfo::default().size(size).usage(usage).sharing_mode(vk::SharingMode::EXCLUSIVE);
        let buffer = unsafe { self.device.create_buffer(&info, None) }.map_err(|e| format!("create_buffer: {e}"))?;
        let req = unsafe { self.device.get_buffer_memory_requirements(buffer) };
        let mt = self.find_memory_type(
            req.memory_type_bits,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        )?;
        let alloc = vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(mt);
        let memory = unsafe { self.device.allocate_memory(&alloc, None) }.map_err(|e| format!("alloc_mem: {e}"))?;
        unsafe { self.device.bind_buffer_memory(buffer, memory, 0) }.map_err(|e| format!("bind_buf: {e}"))?;
        let mapped = unsafe { self.device.map_memory(memory, 0, size, vk::MemoryMapFlags::empty()) }
            .map_err(|e| format!("map_memory: {e}"))? as *mut u8;
        Ok(HostBuffer { buffer, memory, size, mapped })
    }

    fn destroy_host_buffer(&self, buf: HostBuffer) {
        unsafe {
            self.device.unmap_memory(buf.memory);
            self.device.destroy_buffer(buf.buffer, None);
            self.device.free_memory(buf.memory, None);
        }
    }

    fn create_texture_2d(&self, width: u32, height: u32, format: vk::Format) -> Result<GpuTexture, String> {
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D { width: width.max(1), height: height.max(1), depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        let image = unsafe { self.device.create_image(&info, None) }.map_err(|e| format!("create_image: {e}"))?;
        let req = unsafe { self.device.get_image_memory_requirements(image) };
        let mt = self
            .find_memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
            .or_else(|_| self.find_memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::empty()))?;
        let alloc = vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(mt);
        let memory = unsafe { self.device.allocate_memory(&alloc, None) }.map_err(|e| format!("alloc_img: {e}"))?;
        unsafe { self.device.bind_image_memory(image, memory, 0) }.map_err(|e| format!("bind_img: {e}"))?;
        let view_info = vk::ImageViewCreateInfo::default()
            .image(image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(format)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            });
        let view =
            unsafe { self.device.create_image_view(&view_info, None) }.map_err(|e| format!("create_view: {e}"))?;
        Ok(GpuTexture { image, memory, view, width: width.max(1), height: height.max(1), layout_ready: false })
    }

    fn destroy_texture(&self, tex: GpuTexture) {
        unsafe {
            self.device.destroy_image_view(tex.view, None);
            self.device.destroy_image(tex.image, None);
            self.device.free_memory(tex.memory, None);
        }
    }
}

impl Drop for VkShared {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_pipeline_layout(self.grid_pipe_layout, None);
            self.device.destroy_pipeline_layout(self.quad_pipe_layout, None);
            self.device.destroy_pipeline_layout(self.image_pipe_layout, None);
            self.device.destroy_descriptor_set_layout(self.grid_set_layout, None);
            self.device.destroy_descriptor_set_layout(self.image_set_layout, None);
            self.device.destroy_sampler(self.sampler_nearest, None);
            self.device.destroy_sampler(self.sampler_linear, None);
            self.device.destroy_shader_module(self.grid_vert, None);
            self.device.destroy_shader_module(self.grid_frag, None);
            self.device.destroy_shader_module(self.quad_vert, None);
            self.device.destroy_shader_module(self.quad_frag, None);
            self.device.destroy_shader_module(self.image_vert, None);
            self.device.destroy_shader_module(self.image_frag, None);
            if self.pipeline_cache != vk::PipelineCache::null() {
                self.device.destroy_pipeline_cache(self.pipeline_cache, None);
            }
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

struct HostBuffer {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    size: u64,
    mapped: *mut u8,
}

impl HostBuffer {
    #[inline]
    fn as_mut_slice<T: Pod>(&mut self, count: usize) -> &mut [T] {
        let bytes = count * std::mem::size_of::<T>();
        assert!(bytes as u64 <= self.size);
        // SAFETY: `mapped` is valid persistently mapped coherent host memory of length `self.size`.
        unsafe { std::slice::from_raw_parts_mut(self.mapped.cast::<T>(), count) }
    }
}

struct GpuTexture {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    width: u32,
    height: u32,
    layout_ready: bool,
}

struct CachedImageTex {
    tex: GpuTexture,
    set: vk::DescriptorSet,
}

struct PaneBuffer {
    buf: HostBuffer,
    capacity: usize,
    set: vk::DescriptorSet,
    atlas_gen_mono: u64,
    atlas_gen_color: u64,
}

struct FrameSync {
    cmd: vk::CommandBuffer,
    img_avail: vk::Semaphore,
    render_done: vk::Semaphore,
    in_flight: vk::Fence,
    quad_buf: HostBuffer,
    quad_set: vk::DescriptorSet,
    quad_atlas_mono: u64,
    quad_atlas_color: u64,
    staging: Option<HostBuffer>,
    retired_bufs: Vec<HostBuffer>,
    retired_texs: Vec<GpuTexture>,
}

/// Shared Vulkan renderer owning atlas textures, cached Kitty images, per-pane cell SSBOs,
/// and per-window swapchains.
pub struct Renderer {
    shared: Arc<VkShared>,
    cmd_pool: vk::CommandPool,
    desc_pool: vk::DescriptorPool,
    img_desc_pool: vk::DescriptorPool,
    mono_tex: GpuTexture,
    mono_gen: u64,
    color_tex: GpuTexture,
    color_gen: u64,
    panes: HashMap<u64, PaneBuffer>,
    images: HashMap<u64, CachedImageTex>,
    /// RenderPass + Graphics pipelines cached by swapchain format.
    pipelines: HashMap<vk::Format, FormatPipelines>,
    cache_saved: bool,
    screenshot_req: Option<ScreenshotReq>,
    frame_counter: u64,
    started_at: std::time::Instant,
}

struct ScreenshotReq {
    path: PathBuf,
    min_frame: u64,
    min_delay: std::time::Duration,
    exit_after: bool,
    taken: bool,
}

struct FormatPipelines {
    render_pass: vk::RenderPass,
    grid: vk::Pipeline,
    quad: vk::Pipeline,
    image: vk::Pipeline,
}

/// Per-window Vulkan surface & swapchain.
pub struct WindowTarget {
    surface: vk::SurfaceKHR,
    swapchain: vk::SwapchainKHR,
    format: vk::Format,
    extent: vk::Extent2D,
    opaque: bool,
    images: Vec<vk::Image>,
    views: Vec<vk::ImageView>,
    framebuffers: Vec<vk::Framebuffer>,
    sync: Vec<FrameSync>,
    frame_idx: usize,
    transfer_src: bool,
}

impl Renderer {
    pub fn new() -> Result<Self, String> {
        let shared = take_or_create_shared()?;
        let pool_info = vk::CommandPoolCreateInfo::default()
            .queue_family_index(shared.queue_family)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        let cmd_pool = unsafe { shared.device.create_command_pool(&pool_info, None) }
            .map_err(|e| format!("create_command_pool: {e}"))?;

        let pool_sizes = [
            vk::DescriptorPoolSize::default().ty(vk::DescriptorType::STORAGE_BUFFER).descriptor_count(512),
            vk::DescriptorPoolSize::default().ty(vk::DescriptorType::COMBINED_IMAGE_SAMPLER).descriptor_count(1024),
        ];
        let desc_pool = unsafe {
            shared.device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET)
                    .max_sets(512)
                    .pool_sizes(&pool_sizes),
                None,
            )
        }
        .map_err(|e| format!("create_descriptor_pool: {e}"))?;

        let img_sizes =
            [vk::DescriptorPoolSize::default().ty(vk::DescriptorType::COMBINED_IMAGE_SAMPLER).descriptor_count(1024)];
        let img_desc_pool = unsafe {
            shared.device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET)
                    .max_sets(1024)
                    .pool_sizes(&img_sizes),
                None,
            )
        }
        .map_err(|e| format!("create_descriptor_pool(img): {e}"))?;

        // Initial placeholder 1x1 color atlas so descriptor binding 2 is always valid until first emoji.
        let mono_tex = shared.create_texture_2d(1, 1, vk::Format::R8_UNORM)?;
        let color_tex = shared.create_texture_2d(1, 1, vk::Format::R8G8B8A8_UNORM)?;

        let screenshot_req = std::env::var_os("LUMEN_SCREENSHOT").filter(|s| !s.is_empty()).map(|p| {
            let min_frame = std::env::var("LUMEN_SCREENSHOT_FRAME").ok().and_then(|s| s.parse().ok()).unwrap_or(2);
            let delay_ms = std::env::var("LUMEN_SCREENSHOT_DELAY_MS").ok().and_then(|s| s.parse().ok()).unwrap_or(600);
            let exit_after = std::env::var_os("LUMEN_SCREENSHOT_EXIT").is_some();
            ScreenshotReq {
                path: PathBuf::from(p),
                min_frame,
                min_delay: std::time::Duration::from_millis(delay_ms),
                exit_after,
                taken: false,
            }
        });

        Ok(Self {
            shared,
            cmd_pool,
            desc_pool,
            img_desc_pool,
            mono_tex,
            mono_gen: 0,
            color_tex,
            color_gen: 0,
            panes: HashMap::new(),
            images: HashMap::new(),
            pipelines: HashMap::new(),
            cache_saved: false,
            screenshot_req,
            frame_counter: 0,
            started_at: std::time::Instant::now(),
        })
    }

    pub fn screenshot_wants_exit(&self) -> bool {
        self.screenshot_req.as_ref().is_some_and(|r| r.taken && r.exit_after)
    }

    pub fn screenshot_deadline(&self) -> Option<std::time::Instant> {
        let req = self.screenshot_req.as_ref().filter(|r| !r.taken)?;
        Some(self.started_at + req.min_delay)
    }

    pub fn create_window_target(
        &mut self,
        wl_display: *mut c_void,
        wl_surface: *mut c_void,
        width_px: u32,
        height_px: u32,
        opaque: bool,
    ) -> Result<WindowTarget, String> {
        let info = vk::WaylandSurfaceCreateInfoKHR::default().display(wl_display).surface(wl_surface);
        let surface = unsafe { self.shared.wayland_fn.create_wayland_surface(&info, None) }
            .map_err(|e| format!("vkCreateWaylandSurfaceKHR failed: {e}"))?;

        let supported = unsafe {
            self.shared.surface_fn.get_physical_device_surface_support(
                self.shared.phys,
                self.shared.queue_family,
                surface,
            )
        }
        .unwrap_or(false);
        if !supported {
            unsafe { self.shared.surface_fn.destroy_surface(surface, None) };
            return Err("selected Vulkan queue cannot present to Wayland surface".into());
        }

        let mut target = WindowTarget {
            surface,
            swapchain: vk::SwapchainKHR::null(),
            format: vk::Format::B8G8R8A8_UNORM,
            extent: vk::Extent2D { width: width_px.max(1), height: height_px.max(1) },
            opaque,
            images: Vec::new(),
            views: Vec::new(),
            framebuffers: Vec::new(),
            sync: Vec::with_capacity(FRAMES_IN_FLIGHT),
            frame_idx: 0,
            transfer_src: false,
        };

        let cmds = unsafe {
            self.shared.device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(self.cmd_pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(FRAMES_IN_FLIGHT as u32),
            )
        }
        .map_err(|e| format!("allocate_command_buffers: {e}"))?;

        for cmd in cmds {
            let img_avail = unsafe { self.shared.device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None) }
                .map_err(|e| format!("create_semaphore: {e}"))?;
            let render_done = unsafe { self.shared.device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None) }
                .map_err(|e| format!("create_semaphore: {e}"))?;
            let in_flight = unsafe {
                self.shared
                    .device
                    .create_fence(&vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED), None)
            }
            .map_err(|e| format!("create_fence: {e}"))?;
            let quad_buf = self.shared.create_host_buffer(
                (2048 * std::mem::size_of::<GpuQuad>()) as u64,
                vk::BufferUsageFlags::STORAGE_BUFFER,
            )?;
            let quad_set = self.alloc_grid_set()?;
            self.write_grid_set(quad_set, quad_buf.buffer, quad_buf.size);
            target.sync.push(FrameSync {
                cmd,
                img_avail,
                render_done,
                in_flight,
                quad_buf,
                quad_set,
                quad_atlas_mono: self.mono_gen,
                quad_atlas_color: self.color_gen,
                staging: None,
                retired_bufs: Vec::new(),
                retired_texs: Vec::new(),
            });
        }

        self.rebuild_swapchain(&mut target, width_px, height_px, opaque)?;
        if !self.cache_saved {
            self.cache_saved = true;
            self.shared.save_pipeline_cache();
        }
        Ok(target)
    }

    pub fn destroy_window_target(&mut self, mut target: WindowTarget) {
        unsafe {
            let _ = self.shared.device.device_wait_idle();
            for fb in target.framebuffers.drain(..) {
                self.shared.device.destroy_framebuffer(fb, None);
            }
            for v in target.views.drain(..) {
                self.shared.device.destroy_image_view(v, None);
            }
            if target.swapchain != vk::SwapchainKHR::null() {
                self.shared.swapchain_fn.destroy_swapchain(target.swapchain, None);
            }
            for s in target.sync.drain(..) {
                for b in s.retired_bufs {
                    self.shared.destroy_host_buffer(b);
                }
                for t in s.retired_texs {
                    self.shared.destroy_texture(t);
                }
                if let Some(st) = s.staging {
                    self.shared.destroy_host_buffer(st);
                }
                let _ = self.shared.device.free_descriptor_sets(self.desc_pool, &[s.quad_set]);
                self.shared.destroy_host_buffer(s.quad_buf);
                self.shared.device.destroy_semaphore(s.img_avail, None);
                self.shared.device.destroy_semaphore(s.render_done, None);
                self.shared.device.destroy_fence(s.in_flight, None);
                self.shared.device.free_command_buffers(self.cmd_pool, &[s.cmd]);
            }
            self.shared.surface_fn.destroy_surface(target.surface, None);
        }
    }

    /// Returns a mutable slice directly into the pane's persistently mapped `GpuCell` SSBO.
    /// Callers only overwrite rows where `row.dirty == true` (0 bytes touched on blink/glide!).
    pub fn pane_cells_mut(&mut self, pane_id: u64, needed_cells: usize) -> Result<(&mut [GpuCell], bool), String> {
        let needed = needed_cells.max(1);
        let needs_alloc = self.panes.get(&pane_id).is_none_or(|p| p.capacity < needed);
        let mut reallocated = false;
        if needs_alloc {
            let cap = needed.next_power_of_two().max(256);
            let bytes = (cap * std::mem::size_of::<GpuCell>()) as u64;
            let buf = self.shared.create_host_buffer(bytes, vk::BufferUsageFlags::STORAGE_BUFFER)?;
            let set = if let Some(old) = self.panes.remove(&pane_id) {
                unsafe {
                    let _ = self.shared.device.device_wait_idle();
                }
                self.shared.destroy_host_buffer(old.buf);
                old.set
            } else {
                self.alloc_grid_set()?
            };
            self.write_grid_set(set, buf.buffer, buf.size);
            self.panes.insert(
                pane_id,
                PaneBuffer { buf, capacity: cap, set, atlas_gen_mono: self.mono_gen, atlas_gen_color: self.color_gen },
            );
            reallocated = true;
        }
        let pb = self.panes.get_mut(&pane_id).unwrap();
        Ok((pb.buf.as_mut_slice::<GpuCell>(needed), reallocated))
    }

    pub fn remove_pane(&mut self, pane_id: u64) {
        if let Some(pb) = self.panes.remove(&pane_id) {
            unsafe {
                let _ = self.shared.device.device_wait_idle();
                let _ = self.shared.device.free_descriptor_sets(self.desc_pool, &[pb.set]);
            }
            self.shared.destroy_host_buffer(pb.buf);
        }
    }

    pub fn drop_images(&mut self, dropped: &[Arc<RenderImage>]) {
        if dropped.is_empty() {
            return;
        }
        let any = dropped.iter().any(|img| self.images.contains_key(&img.id));
        if !any {
            return;
        }
        unsafe {
            let _ = self.shared.device.device_wait_idle();
        }
        for img in dropped {
            if let Some(entry) = self.images.remove(&img.id) {
                unsafe {
                    let _ = self.shared.device.free_descriptor_sets(self.img_desc_pool, &[entry.set]);
                }
                self.shared.destroy_texture(entry.tex);
            }
        }
    }

    /// Uploads dirty atlas rows & any new images, records the command buffer, submits, and presents.
    /// Returns `(draw_end_instant, present_end_instant)`.
    pub fn render_frame(
        &mut self,
        target: &mut WindowTarget,
        fonts: &mut FontSystem,
        scene: &FrameScene,
    ) -> Result<(std::time::Instant, std::time::Instant), String> {
        let want_w = scene.width_px.max(1);
        let want_h = scene.height_px.max(1);
        if target.extent.width != want_w || target.extent.height != want_h || target.opaque != scene.opaque {
            self.rebuild_swapchain(target, want_w, want_h, scene.opaque)?;
        }

        let fi = target.frame_idx;
        let fence = target.sync[fi].in_flight;
        unsafe {
            self.shared
                .device
                .wait_for_fences(&[fence], true, u64::MAX)
                .map_err(|e| format!("wait_for_fences: {e}"))?;
        }
        // Release deferred buffers/textures whose frame has completed.
        for b in target.sync[fi].retired_bufs.drain(..) {
            self.shared.destroy_host_buffer(b);
        }
        for t in target.sync[fi].retired_texs.drain(..) {
            self.shared.destroy_texture(t);
        }

        let img_avail = target.sync[fi].img_avail;
        let acquired = unsafe {
            self.shared.swapchain_fn.acquire_next_image(target.swapchain, u64::MAX, img_avail, vk::Fence::null())
        };
        let image_idx = match acquired {
            Ok((idx, _)) => idx,
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                self.rebuild_swapchain(target, want_w, want_h, scene.opaque)?;
                unsafe {
                    self.shared
                        .swapchain_fn
                        .acquire_next_image(target.swapchain, u64::MAX, img_avail, vk::Fence::null())
                        .map_err(|e| format!("acquire_next_image retry: {e}"))?
                        .0
                }
            },
            Err(e) => return Err(format!("acquire_next_image: {e}")),
        };

        unsafe {
            self.shared.device.reset_fences(&[fence]).map_err(|e| format!("reset_fences: {e}"))?;
        }

        // Upload dynamic quad array into this frame's persistently mapped host buffer.
        if !scene.quads.is_empty() {
            let need_bytes = (scene.quads.len() * std::mem::size_of::<GpuQuad>()) as u64;
            if target.sync[fi].quad_buf.size < need_bytes {
                let cap = need_bytes.next_power_of_two().max(64 * 1024);
                let fresh = self.shared.create_host_buffer(cap, vk::BufferUsageFlags::STORAGE_BUFFER)?;
                let old = std::mem::replace(&mut target.sync[fi].quad_buf, fresh);
                target.sync[fi].retired_bufs.push(old);
                let set = target.sync[fi].quad_set;
                let buf = target.sync[fi].quad_buf.buffer;
                let sz = target.sync[fi].quad_buf.size;
                self.write_grid_set(set, buf, sz);
                target.sync[fi].quad_atlas_mono = self.mono_gen;
                target.sync[fi].quad_atlas_color = self.color_gen;
            }
            target.sync[fi].quad_buf.as_mut_slice::<GpuQuad>(scene.quads.len()).copy_from_slice(&scene.quads);
        }

        // Gather atlas uploads and new Kitty / background images to stage in a single command buffer.
        let mut new_images: Vec<Arc<RenderImage>> = Vec::new();
        if let Some(ref bg) = scene.bg_image
            && !self.images.contains_key(&bg.image.id)
        {
            new_images.push(bg.image.clone());
        }
        for p in &scene.panes {
            for draw in &p.images {
                if !self.images.contains_key(&draw.image.id) && !new_images.iter().any(|x| x.id == draw.image.id) {
                    new_images.push(draw.image.clone());
                }
            }
        }

        // Recreate atlas VkImages if CPU atlases grew.
        let mono_recreated = ensure_atlas_tex(
            &self.shared,
            &mut self.mono_tex,
            &mut self.mono_gen,
            &fonts.mono_atlas,
            vk::Format::R8_UNORM,
            &mut target.sync[fi].retired_texs,
        )?;
        let color_recreated = ensure_atlas_tex(
            &self.shared,
            &mut self.color_tex,
            &mut self.color_gen,
            &fonts.color_atlas,
            vk::Format::R8G8B8A8_UNORM,
            &mut target.sync[fi].retired_texs,
        )?;
        let _ = (mono_recreated, color_recreated);

        // Update descriptor sets whose bound atlas generation is stale.
        if target.sync[fi].quad_atlas_mono != self.mono_gen || target.sync[fi].quad_atlas_color != self.color_gen {
            let set = target.sync[fi].quad_set;
            let buf = target.sync[fi].quad_buf.buffer;
            let sz = target.sync[fi].quad_buf.size;
            self.write_grid_set(set, buf, sz);
            target.sync[fi].quad_atlas_mono = self.mono_gen;
            target.sync[fi].quad_atlas_color = self.color_gen;
        }
        for p in &scene.panes {
            if let Some(pb) = self.panes.get_mut(&p.pane_id)
                && (pb.atlas_gen_mono != self.mono_gen || pb.atlas_gen_color != self.color_gen)
            {
                let (set, buf, sz) = (pb.set, pb.buf.buffer, pb.buf.size);
                pb.atlas_gen_mono = self.mono_gen;
                pb.atlas_gen_color = self.color_gen;
                self.write_grid_set(set, buf, sz);
            }
        }

        // Create VkImages + descriptor sets for any newly seen Kitty / background images.
        for img in &new_images {
            let tex = self.shared.create_texture_2d(img.width, img.height, vk::Format::R8G8B8A8_UNORM)?;
            let set = self.alloc_image_set(tex.view)?;
            self.images.insert(img.id, CachedImageTex { tex, set });
        }

        let mono_dirty = if fonts.mono_atlas.width > 0 { fonts.mono_atlas.dirty.take() } else { None };
        let color_dirty = if fonts.color_atlas.width > 0 { fonts.color_atlas.dirty.take() } else { None };

        // Compute staging buffer bytes required for this frame's uploads.
        let mono_bytes = mono_dirty
            .map(|(y0, y1)| ((y1 - y0) * fonts.mono_atlas.width * fonts.mono_atlas.bpp) as usize)
            .unwrap_or(0);
        let color_bytes = color_dirty
            .map(|(y0, y1)| ((y1 - y0) * fonts.color_atlas.width * fonts.color_atlas.bpp) as usize)
            .unwrap_or(0);
        let img_bytes: usize = new_images.iter().map(|i| align4(i.pixels.len())).sum();
        let total_stage = align4(mono_bytes) + align4(color_bytes) + img_bytes + 64;

        let cmd = target.sync[fi].cmd;
        unsafe {
            self.shared
                .device
                .reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())
                .map_err(|e| format!("reset_cmd: {e}"))?;
            self.shared
                .device
                .begin_command_buffer(
                    cmd,
                    &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .map_err(|e| format!("begin_cmd: {e}"))?;
        }

        // Ensure placeholder 1x1 textures are transitioned to SHADER_READ_ONLY_OPTIMAL before sampling.
        if !self.mono_tex.layout_ready && mono_dirty.is_none() {
            transition_image(
                &self.shared.device,
                cmd,
                self.mono_tex.image,
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            );
            self.mono_tex.layout_ready = true;
        }
        if !self.color_tex.layout_ready && color_dirty.is_none() {
            transition_image(
                &self.shared.device,
                cmd,
                self.color_tex.image,
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            );
            self.color_tex.layout_ready = true;
        }

        if mono_bytes > 0 || color_bytes > 0 || !new_images.is_empty() {
            let need_realloc = target.sync[fi].staging.as_ref().is_none_or(|b| b.size < total_stage as u64);
            if need_realloc {
                let fresh = self.shared.create_host_buffer(
                    (total_stage as u64).next_power_of_two().max(64 * 1024),
                    vk::BufferUsageFlags::TRANSFER_SRC,
                )?;
                if let Some(old) = target.sync[fi].staging.replace(fresh) {
                    target.sync[fi].retired_bufs.push(old);
                }
            }
            let staging = target.sync[fi].staging.as_mut().unwrap();
            let mut offset = 0usize;

            if let Some((y0, y1)) = mono_dirty {
                let stride = (fonts.mono_atlas.width * fonts.mono_atlas.bpp) as usize;
                let src = &fonts.mono_atlas.pixels[y0 as usize * stride..y1 as usize * stride];
                unsafe {
                    std::ptr::copy_nonoverlapping(src.as_ptr(), staging.mapped.add(offset), src.len());
                }
                upload_image_region(
                    &self.shared.device,
                    cmd,
                    staging.buffer,
                    offset as u64,
                    &mut self.mono_tex,
                    0,
                    y0,
                    fonts.mono_atlas.width,
                    y1 - y0,
                );
                offset += align4(src.len());
            }

            if let Some((y0, y1)) = color_dirty {
                let stride = (fonts.color_atlas.width * fonts.color_atlas.bpp) as usize;
                let src = &fonts.color_atlas.pixels[y0 as usize * stride..y1 as usize * stride];
                unsafe {
                    std::ptr::copy_nonoverlapping(src.as_ptr(), staging.mapped.add(offset), src.len());
                }
                upload_image_region(
                    &self.shared.device,
                    cmd,
                    staging.buffer,
                    offset as u64,
                    &mut self.color_tex,
                    0,
                    y0,
                    fonts.color_atlas.width,
                    y1 - y0,
                );
                offset += align4(src.len());
            }

            for img in &new_images {
                if let Some(entry) = self.images.get_mut(&img.id) {
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            img.pixels.as_ptr(),
                            staging.mapped.add(offset),
                            img.pixels.len(),
                        );
                    }
                    upload_image_region(
                        &self.shared.device,
                        cmd,
                        staging.buffer,
                        offset as u64,
                        &mut entry.tex,
                        0,
                        0,
                        img.width,
                        img.height,
                    );
                    offset += align4(img.pixels.len());
                }
            }
        }

        let pipes = self.pipelines.get(&target.format).ok_or_else(|| "missing Vulkan pipeline".to_string())?;
        let clear = [vk::ClearValue { color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 0.0] } }];
        let rp_begin = vk::RenderPassBeginInfo::default()
            .render_pass(pipes.render_pass)
            .framebuffer(target.framebuffers[image_idx as usize])
            .render_area(vk::Rect2D { offset: vk::Offset2D { x: 0, y: 0 }, extent: target.extent })
            .clear_values(&clear);

        let vp_f = [target.extent.width as f32, target.extent.height as f32];
        let full_scissor = vk::Rect2D { offset: vk::Offset2D { x: 0, y: 0 }, extent: target.extent };
        let viewport = vk::Viewport { x: 0.0, y: 0.0, width: vp_f[0], height: vp_f[1], min_depth: 0.0, max_depth: 1.0 };
        let quad_push = QuadPush { viewport: vp_f, corner_r: scene.corner_r_px, pad: 0.0, win_rect: scene.win_rect_px };
        let quad_set = target.sync[fi].quad_set;

        unsafe {
            let dev = &self.shared.device;
            dev.cmd_begin_render_pass(cmd, &rp_begin, vk::SubpassContents::INLINE);
            dev.cmd_set_viewport(cmd, 0, &[viewport]);
            dev.cmd_set_scissor(cmd, 0, &[full_scissor]);

            // 1) Window background (CSD shadow, base fill / gradient).
            if !scene.bg_quads.is_empty() {
                draw_quad_range(
                    dev,
                    cmd,
                    pipes.quad,
                    self.shared.quad_pipe_layout,
                    quad_set,
                    &quad_push,
                    &scene.bg_quads,
                );
            }

            // 2) Optional window background image.
            if let Some(ref bg) = scene.bg_image
                && let Some(tex) = self.images.get(&bg.image.id)
            {
                draw_image(
                    dev,
                    cmd,
                    pipes.image,
                    self.shared.image_pipe_layout,
                    tex.set,
                    bg,
                    vp_f,
                    scene.corner_r_px,
                    scene.win_rect_px,
                );
            }

            // 3) Per-pane layered drawing: ground -> cell bg pass -> Kitty images -> block elements/pills/selection/search -> cell fg pass -> ligatures/cursor/dim.
            for pane in &scene.panes {
                let sc = clamp_scissor(pane.scissor_px, target.extent);
                if sc.extent.width == 0 || sc.extent.height == 0 {
                    continue;
                }
                dev.cmd_set_scissor(cmd, 0, &[sc]);

                if !pane.ground_quads.is_empty() {
                    draw_quad_range(
                        dev,
                        cmd,
                        pipes.quad,
                        self.shared.quad_pipe_layout,
                        quad_set,
                        &quad_push,
                        &pane.ground_quads,
                    );
                }

                let cell_count = pane.cols * pane.rows;
                let mut gpush = GridPush {
                    viewport: vp_f,
                    origin: pane.origin_px,
                    cell_size: pane.cell_size_px,
                    cols: pane.cols,
                    pass_kind: 0,
                    underline_y: pane.underline_y_px,
                    strike_y: pane.strike_y_px,
                    stroke: pane.stroke_px,
                    corner_r: scene.corner_r_px,
                    win_rect: scene.win_rect_px,
                };
                if let Some(pb) = self.panes.get(&pane.pane_id)
                    && cell_count > 0
                {
                    dev.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, pipes.grid);
                    dev.cmd_bind_descriptor_sets(
                        cmd,
                        vk::PipelineBindPoint::GRAPHICS,
                        self.shared.grid_pipe_layout,
                        0,
                        &[pb.set],
                        &[],
                    );
                    dev.cmd_push_constants(
                        cmd,
                        self.shared.grid_pipe_layout,
                        vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                        0,
                        bytemuck::bytes_of(&gpush),
                    );
                    dev.cmd_draw(cmd, 6, cell_count, 0, 0);
                }

                if !pane.images.is_empty() {
                    for draw in &pane.images {
                        if let Some(tex) = self.images.get(&draw.image.id) {
                            draw_image(
                                dev,
                                cmd,
                                pipes.image,
                                self.shared.image_pipe_layout,
                                tex.set,
                                draw,
                                vp_f,
                                scene.corner_r_px,
                                scene.win_rect_px,
                            );
                        }
                    }
                }

                if !pane.pre_fg_quads.is_empty() {
                    draw_quad_range(
                        dev,
                        cmd,
                        pipes.quad,
                        self.shared.quad_pipe_layout,
                        quad_set,
                        &quad_push,
                        &pane.pre_fg_quads,
                    );
                }

                if let Some(pb) = self.panes.get(&pane.pane_id)
                    && cell_count > 0
                {
                    gpush.pass_kind = 1;
                    dev.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, pipes.grid);
                    dev.cmd_bind_descriptor_sets(
                        cmd,
                        vk::PipelineBindPoint::GRAPHICS,
                        self.shared.grid_pipe_layout,
                        0,
                        &[pb.set],
                        &[],
                    );
                    dev.cmd_push_constants(
                        cmd,
                        self.shared.grid_pipe_layout,
                        vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                        0,
                        bytemuck::bytes_of(&gpush),
                    );
                    dev.cmd_draw(cmd, 6, cell_count, 0, 0);
                }

                if !pane.post_fg_quads.is_empty() {
                    draw_quad_range(
                        dev,
                        cmd,
                        pipes.quad,
                        self.shared.quad_pipe_layout,
                        quad_set,
                        &quad_push,
                        &pane.post_fg_quads,
                    );
                }
            }

            // 4) Window overlays: split dividers, tab bar, hairline CSD border, search bar, notices, tooltips.
            dev.cmd_set_scissor(cmd, 0, &[full_scissor]);
            if !scene.overlay_quads.is_empty() {
                draw_quad_range(
                    dev,
                    cmd,
                    pipes.quad,
                    self.shared.quad_pipe_layout,
                    quad_set,
                    &quad_push,
                    &scene.overlay_quads,
                );
            }

            dev.cmd_end_render_pass(cmd);
        }

        // Optional headless visual-verification screenshot readback (disabled unless LUMEN_SCREENSHOT is set).
        self.frame_counter += 1;
        let do_shot = target.transfer_src
            && self.screenshot_req.as_ref().is_some_and(|r| {
                !r.taken && self.frame_counter >= r.min_frame && self.started_at.elapsed() >= r.min_delay
            });
        let shot_buf = if do_shot {
            let bytes = (target.extent.width * target.extent.height * 4) as u64;
            let buf = self.shared.create_host_buffer(bytes, vk::BufferUsageFlags::TRANSFER_DST)?;
            let img = target.images[image_idx as usize];
            transition_image(
                &self.shared.device,
                cmd,
                img,
                vk::ImageLayout::PRESENT_SRC_KHR,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            );
            let region = vk::BufferImageCopy::default()
                .image_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .image_extent(vk::Extent3D { width: target.extent.width, height: target.extent.height, depth: 1 });
            unsafe {
                self.shared.device.cmd_copy_image_to_buffer(
                    cmd,
                    img,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    buf.buffer,
                    &[region],
                );
            }
            transition_image(
                &self.shared.device,
                cmd,
                img,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::ImageLayout::PRESENT_SRC_KHR,
            );
            Some(buf)
        } else {
            None
        };

        unsafe {
            self.shared.device.end_command_buffer(cmd).map_err(|e| format!("end_cmd: {e}"))?;
        }
        let draw_end = std::time::Instant::now();

        let render_done = target.sync[fi].render_done;
        let wait_stages = [vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT];
        let submit = vk::SubmitInfo::default()
            .wait_semaphores(std::slice::from_ref(&img_avail))
            .wait_dst_stage_mask(&wait_stages)
            .command_buffers(std::slice::from_ref(&cmd))
            .signal_semaphores(std::slice::from_ref(&render_done));
        unsafe {
            self.shared
                .device
                .queue_submit(self.shared.queue, &[submit], fence)
                .map_err(|e| format!("queue_submit: {e}"))?;
        }

        if let Some(buf) = shot_buf {
            unsafe {
                let _ = self.shared.device.wait_for_fences(&[fence], true, u64::MAX);
            }
            if let Some(ref mut req) = self.screenshot_req {
                save_screenshot(
                    &req.path,
                    buf.mapped,
                    target.extent.width,
                    target.extent.height,
                    target.format,
                    target.opaque,
                );
                req.taken = true;
            }
            self.shared.destroy_host_buffer(buf);
        }

        let present = vk::PresentInfoKHR::default()
            .wait_semaphores(std::slice::from_ref(&render_done))
            .swapchains(std::slice::from_ref(&target.swapchain))
            .image_indices(std::slice::from_ref(&image_idx));
        match unsafe { self.shared.swapchain_fn.queue_present(self.shared.queue, &present) } {
            Ok(_) | Err(vk::Result::SUBOPTIMAL_KHR) => {},
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                self.rebuild_swapchain(target, want_w, want_h, scene.opaque)?;
            },
            Err(e) => return Err(format!("queue_present: {e}")),
        }
        let present_end = std::time::Instant::now();
        target.frame_idx = (fi + 1) % FRAMES_IN_FLIGHT;
        Ok((draw_end, present_end))
    }

    fn rebuild_swapchain(
        &mut self,
        target: &mut WindowTarget,
        width: u32,
        height: u32,
        opaque: bool,
    ) -> Result<(), String> {
        unsafe {
            let _ = self.shared.device.device_wait_idle();
        }
        let caps = unsafe {
            self.shared.surface_fn.get_physical_device_surface_capabilities(self.shared.phys, target.surface)
        }
        .map_err(|e| format!("surface caps: {e}"))?;
        let formats =
            unsafe { self.shared.surface_fn.get_physical_device_surface_formats(self.shared.phys, target.surface) }
                .map_err(|e| format!("surface formats: {e}"))?;
        let modes = unsafe {
            self.shared.surface_fn.get_physical_device_surface_present_modes(self.shared.phys, target.surface)
        }
        .unwrap_or_else(|_| vec![vk::PresentModeKHR::FIFO]);

        let chosen_fmt = formats
            .iter()
            .copied()
            .find(|f| f.format == vk::Format::B8G8R8A8_UNORM && f.color_space == vk::ColorSpaceKHR::SRGB_NONLINEAR)
            .or_else(|| {
                formats.iter().copied().find(|f| {
                    f.format == vk::Format::R8G8B8A8_UNORM && f.color_space == vk::ColorSpaceKHR::SRGB_NONLINEAR
                })
            })
            .or_else(|| formats.first().copied())
            .ok_or_else(|| "no supported swapchain format".to_string())?;

        // Prefer MAILBOX for tear-free zero-stall immediate commits when idle (animations pace on wl_surface.frame).
        let present_mode = if modes.contains(&vk::PresentModeKHR::MAILBOX) {
            vk::PresentModeKHR::MAILBOX
        } else {
            vk::PresentModeKHR::FIFO
        };

        let extent = vk::Extent2D {
            width: width.clamp(caps.min_image_extent.width, caps.max_image_extent.width).max(1),
            height: height.clamp(caps.min_image_extent.height, caps.max_image_extent.height).max(1),
        };

        let mut img_count = caps.min_image_count.max(2);
        if present_mode == vk::PresentModeKHR::MAILBOX {
            img_count = img_count.max(3);
        }
        if caps.max_image_count > 0 {
            img_count = img_count.min(caps.max_image_count);
        }

        let composite_alpha = if opaque && caps.supported_composite_alpha.contains(vk::CompositeAlphaFlagsKHR::OPAQUE) {
            vk::CompositeAlphaFlagsKHR::OPAQUE
        } else if caps.supported_composite_alpha.contains(vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED) {
            vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED
        } else if caps.supported_composite_alpha.contains(vk::CompositeAlphaFlagsKHR::INHERIT) {
            vk::CompositeAlphaFlagsKHR::INHERIT
        } else {
            vk::CompositeAlphaFlagsKHR::OPAQUE
        };

        let want_shot =
            self.screenshot_req.is_some() && caps.supported_usage_flags.contains(vk::ImageUsageFlags::TRANSFER_SRC);
        let usage = if want_shot {
            vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC
        } else {
            vk::ImageUsageFlags::COLOR_ATTACHMENT
        };

        let old_sc = target.swapchain;
        let sc_info = vk::SwapchainCreateInfoKHR::default()
            .surface(target.surface)
            .min_image_count(img_count)
            .image_format(chosen_fmt.format)
            .image_color_space(chosen_fmt.color_space)
            .image_extent(extent)
            .image_array_layers(1)
            .image_usage(usage)
            .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
            .pre_transform(caps.current_transform)
            .composite_alpha(composite_alpha)
            .present_mode(present_mode)
            .clipped(true)
            .old_swapchain(old_sc);

        let swapchain = unsafe { self.shared.swapchain_fn.create_swapchain(&sc_info, None) }
            .map_err(|e| format!("create_swapchain: {e}"))?;

        unsafe {
            for fb in target.framebuffers.drain(..) {
                self.shared.device.destroy_framebuffer(fb, None);
            }
            for v in target.views.drain(..) {
                self.shared.device.destroy_image_view(v, None);
            }
            if old_sc != vk::SwapchainKHR::null() {
                self.shared.swapchain_fn.destroy_swapchain(old_sc, None);
            }
        }

        self.ensure_pipelines(chosen_fmt.format)?;
        let render_pass = self.pipelines[&chosen_fmt.format].render_pass;

        let images = unsafe { self.shared.swapchain_fn.get_swapchain_images(swapchain) }
            .map_err(|e| format!("get_swapchain_images: {e}"))?;
        let mut views = Vec::with_capacity(images.len());
        let mut framebuffers = Vec::with_capacity(images.len());
        for &img in &images {
            let v = unsafe {
                self.shared.device.create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(img)
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .format(chosen_fmt.format)
                        .subresource_range(vk::ImageSubresourceRange {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            base_mip_level: 0,
                            level_count: 1,
                            base_array_layer: 0,
                            layer_count: 1,
                        }),
                    None,
                )
            }
            .map_err(|e| format!("create_image_view: {e}"))?;
            let fb = unsafe {
                self.shared.device.create_framebuffer(
                    &vk::FramebufferCreateInfo::default()
                        .render_pass(render_pass)
                        .attachments(std::slice::from_ref(&v))
                        .width(extent.width)
                        .height(extent.height)
                        .layers(1),
                    None,
                )
            }
            .map_err(|e| format!("create_framebuffer: {e}"))?;
            views.push(v);
            framebuffers.push(fb);
        }

        target.swapchain = swapchain;
        target.format = chosen_fmt.format;
        target.extent = extent;
        target.opaque = opaque;
        target.images = images;
        target.views = views;
        target.framebuffers = framebuffers;
        target.transfer_src = want_shot;
        Ok(())
    }

    fn ensure_pipelines(&mut self, format: vk::Format) -> Result<(), String> {
        if self.pipelines.contains_key(&format) {
            return Ok(());
        }
        let att = [vk::AttachmentDescription::default()
            .format(format)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
            .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .final_layout(vk::ImageLayout::PRESENT_SRC_KHR)];
        let att_ref =
            [vk::AttachmentReference::default().attachment(0).layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
        let subpass = [vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(&att_ref)];
        let dep = [vk::SubpassDependency::default()
            .src_subpass(vk::SUBPASS_EXTERNAL)
            .dst_subpass(0)
            .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
            .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
            .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)];
        let render_pass = unsafe {
            self.shared.device.create_render_pass(
                &vk::RenderPassCreateInfo::default().attachments(&att).subpasses(&subpass).dependencies(&dep),
                None,
            )
        }
        .map_err(|e| format!("create_render_pass: {e}"))?;

        let s = &self.shared;
        let grid = build_pipeline(s, render_pass, s.grid_pipe_layout, s.grid_vert, s.grid_frag)?;
        let quad = build_pipeline(s, render_pass, s.quad_pipe_layout, s.quad_vert, s.quad_frag)?;
        let image = build_pipeline(s, render_pass, s.image_pipe_layout, s.image_vert, s.image_frag)?;
        self.pipelines.insert(format, FormatPipelines { render_pass, grid, quad, image });
        Ok(())
    }

    fn alloc_grid_set(&self) -> Result<vk::DescriptorSet, String> {
        let sets = unsafe {
            self.shared.device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(self.desc_pool)
                    .set_layouts(std::slice::from_ref(&self.shared.grid_set_layout)),
            )
        }
        .map_err(|e| format!("alloc_grid_set: {e}"))?;
        Ok(sets[0])
    }

    fn write_grid_set(&self, set: vk::DescriptorSet, buffer: vk::Buffer, range: u64) {
        let buf_info = [vk::DescriptorBufferInfo::default().buffer(buffer).offset(0).range(range)];
        let mono_info = [vk::DescriptorImageInfo::default()
            .sampler(self.shared.sampler_nearest)
            .image_view(self.mono_tex.view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let color_info = [vk::DescriptorImageInfo::default()
            .sampler(self.shared.sampler_linear)
            .image_view(self.color_tex.view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let writes = [
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&buf_info),
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(1)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&mono_info),
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(2)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&color_info),
        ];
        unsafe {
            self.shared.device.update_descriptor_sets(&writes, &[]);
        }
    }

    fn alloc_image_set(&self, view: vk::ImageView) -> Result<vk::DescriptorSet, String> {
        let sets = unsafe {
            self.shared.device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(self.img_desc_pool)
                    .set_layouts(std::slice::from_ref(&self.shared.image_set_layout)),
            )
        }
        .map_err(|e| format!("alloc_image_set: {e}"))?;
        let info = [vk::DescriptorImageInfo::default()
            .sampler(self.shared.sampler_linear)
            .image_view(view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let write = [vk::WriteDescriptorSet::default()
            .dst_set(sets[0])
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .image_info(&info)];
        unsafe {
            self.shared.device.update_descriptor_sets(&write, &[]);
        }
        Ok(sets[0])
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        unsafe {
            let _ = self.shared.device.device_wait_idle();
            for (_, pb) in self.panes.drain() {
                self.shared.destroy_host_buffer(pb.buf);
            }
            for (_, entry) in self.images.drain() {
                self.shared.destroy_texture(entry.tex);
            }
            let dummy_m = GpuTexture {
                image: vk::Image::null(),
                memory: vk::DeviceMemory::null(),
                view: vk::ImageView::null(),
                width: 0,
                height: 0,
                layout_ready: false,
            };
            let dummy_c = GpuTexture {
                image: vk::Image::null(),
                memory: vk::DeviceMemory::null(),
                view: vk::ImageView::null(),
                width: 0,
                height: 0,
                layout_ready: false,
            };
            let mt = std::mem::replace(&mut self.mono_tex, dummy_m);
            let ct = std::mem::replace(&mut self.color_tex, dummy_c);
            self.shared.destroy_texture(mt);
            self.shared.destroy_texture(ct);
            for (_, fp) in self.pipelines.drain() {
                self.shared.device.destroy_pipeline(fp.grid, None);
                self.shared.device.destroy_pipeline(fp.quad, None);
                self.shared.device.destroy_pipeline(fp.image, None);
                self.shared.device.destroy_render_pass(fp.render_pass, None);
            }
            self.shared.device.destroy_descriptor_pool(self.desc_pool, None);
            self.shared.device.destroy_descriptor_pool(self.img_desc_pool, None);
            self.shared.device.destroy_command_pool(self.cmd_pool, None);
        }
    }
}

fn ensure_atlas_tex(
    shared: &VkShared,
    tex: &mut GpuTexture,
    layout_gen: &mut u64,
    atlas: &Atlas,
    format: vk::Format,
    retired: &mut Vec<GpuTexture>,
) -> Result<bool, String> {
    if atlas.width == 0 || (tex.width == atlas.width && tex.height == atlas.height && *layout_gen == atlas.layout_gen) {
        return Ok(false);
    }
    if tex.width != atlas.width || tex.height != atlas.height {
        let fresh = shared.create_texture_2d(atlas.width, atlas.height, format)?;
        let old = std::mem::replace(tex, fresh);
        retired.push(old);
        *layout_gen = atlas.layout_gen;
        return Ok(true);
    }
    *layout_gen = atlas.layout_gen;
    Ok(false)
}

unsafe fn draw_quad_range(
    dev: &ash::Device,
    cmd: vk::CommandBuffer,
    pipe: vk::Pipeline,
    layout: vk::PipelineLayout,
    set: vk::DescriptorSet,
    push: &QuadPush,
    range: &std::ops::Range<u32>,
) {
    unsafe {
        dev.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, pipe);
        dev.cmd_bind_descriptor_sets(cmd, vk::PipelineBindPoint::GRAPHICS, layout, 0, &[set], &[]);
        dev.cmd_push_constants(
            cmd,
            layout,
            vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
            0,
            bytemuck::bytes_of(push),
        );
        dev.cmd_draw(cmd, 6, range.end - range.start, 0, range.start);
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_image(
    dev: &ash::Device,
    cmd: vk::CommandBuffer,
    pipe: vk::Pipeline,
    layout: vk::PipelineLayout,
    set: vk::DescriptorSet,
    draw: &ImageDraw,
    viewport: [f32; 2],
    corner_r: f32,
    win_rect: [f32; 4],
) {
    let push = ImagePush {
        viewport,
        opacity: draw.opacity,
        corner_r: if draw.apply_win_clip { corner_r } else { 0.0 },
        rect: draw.rect,
        clip: draw.clip,
        uv: draw.uv,
        win_rect: if draw.apply_win_clip { win_rect } else { [0.0, 0.0, viewport[0], viewport[1]] },
    };
    unsafe {
        dev.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, pipe);
        dev.cmd_bind_descriptor_sets(cmd, vk::PipelineBindPoint::GRAPHICS, layout, 0, &[set], &[]);
        dev.cmd_push_constants(
            cmd,
            layout,
            vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
            0,
            bytemuck::bytes_of(&push),
        );
        dev.cmd_draw(cmd, 6, 1, 0, 0);
    }
}

#[allow(clippy::too_many_arguments)]
fn upload_image_region(
    dev: &ash::Device,
    cmd: vk::CommandBuffer,
    src_buf: vk::Buffer,
    src_offset: u64,
    dst: &mut GpuTexture,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
) {
    let old = if dst.layout_ready { vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL } else { vk::ImageLayout::UNDEFINED };
    transition_image(dev, cmd, dst.image, old, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
    let region = vk::BufferImageCopy::default()
        .buffer_offset(src_offset)
        .image_subresource(vk::ImageSubresourceLayers {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            mip_level: 0,
            base_array_layer: 0,
            layer_count: 1,
        })
        .image_offset(vk::Offset3D { x: x as i32, y: y as i32, z: 0 })
        .image_extent(vk::Extent3D { width: w, height: h, depth: 1 });
    unsafe {
        dev.cmd_copy_buffer_to_image(cmd, src_buf, dst.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[region]);
    }
    transition_image(
        dev,
        cmd,
        dst.image,
        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
    );
    dst.layout_ready = true;
}

fn transition_image(
    dev: &ash::Device,
    cmd: vk::CommandBuffer,
    image: vk::Image,
    old_layout: vk::ImageLayout,
    new_layout: vk::ImageLayout,
) {
    let (src_access, src_stage) = match old_layout {
        vk::ImageLayout::UNDEFINED => (vk::AccessFlags::empty(), vk::PipelineStageFlags::TOP_OF_PIPE),
        vk::ImageLayout::TRANSFER_DST_OPTIMAL => (vk::AccessFlags::TRANSFER_WRITE, vk::PipelineStageFlags::TRANSFER),
        vk::ImageLayout::TRANSFER_SRC_OPTIMAL => (vk::AccessFlags::TRANSFER_READ, vk::PipelineStageFlags::TRANSFER),
        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL => {
            (vk::AccessFlags::SHADER_READ, vk::PipelineStageFlags::FRAGMENT_SHADER)
        },
        vk::ImageLayout::PRESENT_SRC_KHR => {
            (vk::AccessFlags::COLOR_ATTACHMENT_WRITE, vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
        },
        _ => (vk::AccessFlags::MEMORY_WRITE, vk::PipelineStageFlags::ALL_COMMANDS),
    };
    let (dst_access, dst_stage) = match new_layout {
        vk::ImageLayout::TRANSFER_DST_OPTIMAL => (vk::AccessFlags::TRANSFER_WRITE, vk::PipelineStageFlags::TRANSFER),
        vk::ImageLayout::TRANSFER_SRC_OPTIMAL => (vk::AccessFlags::TRANSFER_READ, vk::PipelineStageFlags::TRANSFER),
        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL => {
            (vk::AccessFlags::SHADER_READ, vk::PipelineStageFlags::FRAGMENT_SHADER)
        },
        vk::ImageLayout::PRESENT_SRC_KHR => (vk::AccessFlags::MEMORY_READ, vk::PipelineStageFlags::BOTTOM_OF_PIPE),
        _ => (vk::AccessFlags::MEMORY_READ, vk::PipelineStageFlags::ALL_COMMANDS),
    };
    let barrier = vk::ImageMemoryBarrier::default()
        .old_layout(old_layout)
        .new_layout(new_layout)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(image)
        .subresource_range(vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        })
        .src_access_mask(src_access)
        .dst_access_mask(dst_access);
    unsafe {
        dev.cmd_pipeline_barrier(cmd, src_stage, dst_stage, vk::DependencyFlags::empty(), &[], &[], &[barrier]);
    }
}

fn build_pipeline(
    shared: &VkShared,
    render_pass: vk::RenderPass,
    layout: vk::PipelineLayout,
    vert: vk::ShaderModule,
    frag: vk::ShaderModule,
) -> Result<vk::Pipeline, String> {
    let stages = [
        vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vert).name(c"main"),
        vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(frag).name(c"main"),
    ];
    let vi = vk::PipelineVertexInputStateCreateInfo::default();
    let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let vp = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
    let rs = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(vk::CullModeFlags::NONE)
        .front_face(vk::FrontFace::CLOCKWISE)
        .line_width(1.0);
    let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
    // Premultiplied alpha blending (`ONE, ONE_MINUS_SRC_ALPHA`) for both RGB and A.
    let blend_att = [vk::PipelineColorBlendAttachmentState::default()
        .blend_enable(true)
        .src_color_blend_factor(vk::BlendFactor::ONE)
        .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
        .color_blend_op(vk::BlendOp::ADD)
        .src_alpha_blend_factor(vk::BlendFactor::ONE)
        .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
        .alpha_blend_op(vk::BlendOp::ADD)
        .color_write_mask(vk::ColorComponentFlags::RGBA)];
    let cb = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_att);
    let dyn_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
    let ds = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyn_states);
    let info = [vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vi)
        .input_assembly_state(&ia)
        .viewport_state(&vp)
        .rasterization_state(&rs)
        .multisample_state(&ms)
        .color_blend_state(&cb)
        .dynamic_state(&ds)
        .layout(layout)
        .render_pass(render_pass)
        .subpass(0)];
    let pipes = unsafe { shared.device.create_graphics_pipelines(shared.pipeline_cache, &info, None) }
        .map_err(|(_, e)| format!("create_graphics_pipelines: {e}"))?;
    Ok(pipes[0])
}

fn load_shader(device: &ash::Device, bytes: &[u8]) -> Result<vk::ShaderModule, String> {
    assert!(bytes.len().is_multiple_of(4), "SPIR-V byte length must be 4-byte aligned");
    let mut words = Vec::with_capacity(bytes.len() / 4);
    for chunk in bytes.as_chunks::<4>().0 {
        words.push(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    unsafe { device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None) }
        .map_err(|e| format!("create_shader_module: {e}"))
}

fn pipeline_cache_path(props: &vk::PhysicalDeviceProperties) -> Option<PathBuf> {
    let dir = dirs::cache_dir()?.join("lumen");
    let mut uuid_hex = String::with_capacity(32);
    for b in props.pipeline_cache_uuid {
        use std::fmt::Write;
        let _ = write!(uuid_hex, "{b:02x}");
    }
    Some(dir.join(format!(
        "vk-pipeline-{:04x}-{:04x}-{}-{}.bin",
        props.vendor_id,
        props.device_id,
        uuid_hex,
        env!("CARGO_PKG_VERSION")
    )))
}

#[inline]
fn align4(n: usize) -> usize {
    (n + 3) & !3
}

fn clamp_scissor(rect: [i32; 4], extent: vk::Extent2D) -> vk::Rect2D {
    let max_w = extent.width as i32;
    let max_h = extent.height as i32;
    let x0 = rect[0].clamp(0, max_w);
    let y0 = rect[1].clamp(0, max_h);
    let x1 = (rect[0].saturating_add(rect[2])).clamp(x0, max_w);
    let y1 = (rect[1].saturating_add(rect[3])).clamp(y0, max_h);
    vk::Rect2D {
        offset: vk::Offset2D { x: x0, y: y0 },
        extent: vk::Extent2D { width: (x1 - x0) as u32, height: (y1 - y0) as u32 },
    }
}

fn save_screenshot(path: &std::path::Path, mapped: *const u8, w: u32, h: u32, format: vk::Format, opaque: bool) {
    let len = (w * h * 4) as usize;
    let mut rgba = unsafe { std::slice::from_raw_parts(mapped, len) }.to_vec();
    let is_bgra = matches!(format, vk::Format::B8G8R8A8_UNORM | vk::Format::B8G8R8A8_SRGB);
    for px in rgba.as_chunks_mut::<4>().0 {
        if is_bgra {
            px.swap(0, 2);
        }
        if opaque {
            px[3] = 255;
        } else if px[3] > 0 && px[3] < 255 {
            // Un-premultiply for accurate PNG encoding.
            let a = px[3] as f32 / 255.0;
            px[0] = ((px[0] as f32 / a).min(255.0)) as u8;
            px[1] = ((px[1] as f32 / a).min(255.0)) as u8;
            px[2] = ((px[2] as f32 / a).min(255.0)) as u8;
        }
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Some(img) = image::RgbaImage::from_raw(w, h, rgba) {
        let _ = img.save_with_format(path, image::ImageFormat::Png);
    }
}
