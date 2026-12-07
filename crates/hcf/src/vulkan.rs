//! Device execution of the HCF cases through `ash`.
//!
//! `ash` is this crate's wrapped C API (the project's `-sys` layer), so the
//! `unsafe` surface lives here and is documented per block. The module is
//! compiled only with the `vulkan` feature: the default workspace build, its
//! tests, and the coverage gate never link a Vulkan loader; the code runs
//! for real through `cargo xtask gpu-stress <case>`, deliberately outside
//! the coverage gate (see the README ideas list).
//!
//! Object lifetimes follow upstream HCF: every case object is a child of
//! the `VkDevice` and is reclaimed by `vkDestroyDevice` in [`Gpu::drop`];
//! like upstream, the never-signaled event is never explicitly destroyed.
//! The crash cases that free their buffers before submitting
//! ([`Recipe::frees_buffers_before_submit`]) destroy them on purpose: the
//! submission then refers to freed memory, as upstream's `crash_*` cases do.

#![allow(unsafe_code)]
// The unsafe blocks below all carry SAFETY comments; the allow only
// silences the workspace's `unsafe_code = warn` lint, matching the `-sys`
// crates' stance.

use std::ffi::CStr;
use std::fmt;
use std::time::Duration;

use ash::vk;
use ash::Entry;

use crate::case::{buffer_init_words, BufferInit, Case, Recipe, ENTRIES};
use crate::spirv::translate;

/// How long the crash check waits on its fence before declaring a hang.
/// Upstream: "30s should be enough waiting to detect hang/crash."
const FENCE_TIMEOUT: Duration = Duration::from_secs(30);

/// Bytes per input/output buffer: 256 entries, 4 bytes each (upstream HCF).
const BUFFER_BYTES: vk::DeviceSize = ENTRIES as vk::DeviceSize * 4;

/// What the GPU (or its driver) did with the workload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Every submission completed and the device stayed alive.
    Completed,
    /// The crash-check fence did not signal in time: the workload is still
    /// wedged in the queue (the watchdog terminates the process next).
    HangDetected,
    /// The driver reported `VK_ERROR_DEVICE_LOST`.
    DeviceLost,
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Outcome::Completed => f.write_str("completed"),
            Outcome::HangDetected => f.write_str("hang detected (fence timed out)"),
            Outcome::DeviceLost => f.write_str("device lost (crash detected by the driver)"),
        }
    }
}

/// Why a case could not run at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// No Vulkan loader library could be loaded.
    Loader(String),
    /// No physical device with a compute queue family was found.
    NoDevice,
    /// No Vulkan 1.1+ compute device exposing timeline semaphore support was found.
    TimelineSemaphoreUnsupported,
    /// No `HOST_VISIBLE | HOST_COHERENT` memory type backs the buffers.
    NoMemoryType,
    /// The case's GLSL could not be translated to SPIR-V.
    Shader(String),
    /// The driver returned an unexpected error.
    Vulkan(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Loader(e) => write!(f, "no Vulkan loader: {e}"),
            Error::NoDevice => f.write_str("no device with a compute queue family"),
            Error::TimelineSemaphoreUnsupported => {
                f.write_str("no Vulkan 1.1+ compute device with timeline semaphore support")
            }
            Error::NoMemoryType => {
                f.write_str("no HOST_VISIBLE|HOST_COHERENT memory type for the buffers")
            }
            Error::Shader(e) => write!(f, "shader translation failed: {e}"),
            Error::Vulkan(e) => write!(f, "Vulkan error: {e}"),
        }
    }
}

impl std::error::Error for Error {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimelineDispatch {
    Core,
    Khr,
}

/// The live Vulkan objects one case runs against.
struct Gpu {
    /// Kept alive: `ash` loads function pointers from the loader this owns.
    _entry: Entry,
    instance: ash::Instance,
    device: ash::Device,
    /// The compute queue family the case submits to.
    family: u32,
    queue: vk::Queue,
    memory_properties: vk::PhysicalDeviceMemoryProperties,
    timeline_dispatch: Option<TimelineDispatch>,
}

impl Gpu {
    /// Creates an instance and picks the first physical device exposing a
    /// compute queue family — upstream's default single-device setup.
    fn new(require_timeline_semaphore: bool) -> Result<Self, Error> {
        // SAFETY: `Entry::load` dlopen's the system Vulkan loader, the
        // documented contract of the `loaded` feature; the `Entry` is owned
        // by this struct, so every function pointer it hands out stays
        // valid for the process lifetime.
        let entry = unsafe { Entry::load() }.map_err(|e| Error::Loader(e.to_string()))?;

        let name = c"vivelite hcf";
        let requested_api = if require_timeline_semaphore {
            // SAFETY: querying the loader's instance API version does not
            // access a device or require any additional Vulkan state.
            let loader_api = unsafe { entry.try_enumerate_instance_version() }
                .map_err(vk_err)?
                .unwrap_or(vk::API_VERSION_1_0);
            if loader_api < vk::API_VERSION_1_1 {
                return Err(Error::TimelineSemaphoreUnsupported);
            }
            loader_api.min(vk::API_VERSION_1_2)
        } else {
            vk::API_VERSION_1_0
        };
        let app_info = vk::ApplicationInfo::default()
            .application_name(name)
            .engine_name(name)
            .api_version(requested_api);
        let create_info = vk::InstanceCreateInfo::default().application_info(&app_info);
        // SAFETY: no layers or extensions are requested, and the instance
        // is destroyed in `drop` while the owning entry is still alive.
        let instance = unsafe { entry.create_instance(&create_info, None) }
            .map_err(|e| Error::Vulkan(e.to_string()))?;

        // SAFETY: standard enumeration on a live instance.
        let physicals = unsafe { instance.enumerate_physical_devices() }
            .map_err(|e| Error::Vulkan(e.to_string()))?;

        let mut chosen = None;
        let mut saw_compute_device = false;
        for physical in physicals {
            // SAFETY: querying properties of a valid physical device.
            let families =
                unsafe { instance.get_physical_device_queue_family_properties(physical) };
            let Some(family) = families
                .iter()
                .position(|f| f.queue_flags.contains(vk::QueueFlags::COMPUTE))
            else {
                continue;
            };
            saw_compute_device = true;
            let timeline_dispatch = if require_timeline_semaphore {
                // SAFETY: the physical device came from this live instance.
                let properties = unsafe { instance.get_physical_device_properties(physical) };
                let device_api = properties.api_version.min(requested_api);
                let extension_available = if device_api < vk::API_VERSION_1_2 {
                    // SAFETY: standard extension enumeration for a valid
                    // physical device on this live instance.
                    let extensions =
                        unsafe { instance.enumerate_device_extension_properties(physical) }
                            .map_err(vk_err)?;
                    extensions.iter().any(|property| {
                        extension_name_matches(property, vk::KHR_TIMELINE_SEMAPHORE_NAME)
                    })
                } else {
                    false
                };
                if timeline_dispatch_for(device_api, extension_available, true).is_none() {
                    continue;
                }
                let mut timeline = vk::PhysicalDeviceTimelineSemaphoreFeatures::default();
                let mut features = vk::PhysicalDeviceFeatures2::default().push_next(&mut timeline);
                // SAFETY: Vulkan 1.1 exposes features2 in core; `timeline`
                // is the KHR feature structure being queried.
                unsafe { instance.get_physical_device_features2(physical, &mut features) };
                timeline_dispatch_for(
                    device_api,
                    extension_available,
                    timeline.timeline_semaphore == vk::TRUE,
                )
            } else {
                None
            };
            if require_timeline_semaphore && timeline_dispatch.is_none() {
                continue;
            }
            chosen = Some((physical, family as u32, timeline_dispatch));
            break;
        }
        let (physical_device, family, timeline_dispatch) = match chosen {
            Some(device) => device,
            None if require_timeline_semaphore && saw_compute_device => {
                return Err(Error::TimelineSemaphoreUnsupported);
            }
            None => return Err(Error::NoDevice),
        };

        let queue_info = vk::DeviceQueueCreateInfo::default()
            .queue_family_index(family)
            .queue_priorities(&[1.0]);
        let queue_infos = [queue_info];
        let timeline_extensions = if timeline_dispatch == Some(TimelineDispatch::Khr) {
            vec![vk::KHR_TIMELINE_SEMAPHORE_NAME.as_ptr()]
        } else {
            Vec::new()
        };
        let device_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queue_infos)
            .enabled_extension_names(&timeline_extensions);
        let mut timeline_features =
            vk::PhysicalDeviceTimelineSemaphoreFeatures::default().timeline_semaphore(true);
        let device_info = if require_timeline_semaphore {
            device_info.push_next(&mut timeline_features)
        } else {
            device_info
        };
        // SAFETY: the queue family index comes from the device's own
        // property list and the device is destroyed in `drop`.
        let device = unsafe { instance.create_device(physical_device, &device_info, None) }
            .map_err(|e| Error::Vulkan(e.to_string()))?;
        // SAFETY: queue index 0 of a family with at least one queue.
        let queue = unsafe { device.get_device_queue(family, 0) };
        // SAFETY: querying properties of a valid physical device.
        let memory_properties =
            unsafe { instance.get_physical_device_memory_properties(physical_device) };

        eprintln!(
            "hcf: running on {} (compute queue family {family})",
            device_name(&instance, physical_device)
        );
        Ok(Self {
            _entry: entry,
            instance,
            device,
            family,
            queue,
            memory_properties,
            timeline_dispatch,
        })
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        // SAFETY: the device and instance are not used after this, and
        // destroying the device reclaims every case object (buffers,
        // descriptor pool, pipeline, command pool, event) exactly like
        // upstream's cleanup.
        unsafe {
            self.device.destroy_device(None);
            // SAFETY: destroyed after the device, before the entry drops.
            self.instance.destroy_instance(None);
        }
    }
}

/// The first `HOST_VISIBLE | HOST_COHERENT` memory type usable with
/// `supported` (a `memoryTypeBits` mask).
fn memory_type(props: &vk::PhysicalDeviceMemoryProperties, supported: u32) -> Option<u32> {
    let wanted = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
    (0..props.memory_type_count).find(|&i| {
        supported & (1 << i) != 0
            && props.memory_types[i as usize]
                .property_flags
                .contains(wanted)
    })
}

/// The physical device's name, for progress output.
fn timeline_dispatch_for(
    api_version: u32,
    khr_extension_available: bool,
    feature_available: bool,
) -> Option<TimelineDispatch> {
    if !feature_available || api_version < vk::API_VERSION_1_1 {
        None
    } else if api_version >= vk::API_VERSION_1_2 {
        Some(TimelineDispatch::Core)
    } else if khr_extension_available {
        Some(TimelineDispatch::Khr)
    } else {
        None
    }
}

fn extension_name_matches(property: &vk::ExtensionProperties, requested: &CStr) -> bool {
    // SAFETY: Vulkan specifies each enumerated extension_name as a
    // null-terminated string within this fixed-size array.
    unsafe { CStr::from_ptr(property.extension_name.as_ptr()) == requested }
}

fn device_name(instance: &ash::Instance, physical: vk::PhysicalDevice) -> String {
    // SAFETY: querying properties of a valid physical device.
    let props = unsafe { instance.get_physical_device_properties(physical) };
    let bytes = &props.device_name;
    let end = bytes.iter().position(|&c| c == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end].iter().map(|&c| c as u8).collect::<Vec<_>>()).into_owned()
}

/// Rounds `value` up to a multiple of `alignment` (a Vulkan requirement
/// alignment, which is always a power of two).
fn align_up(value: vk::DeviceSize, alignment: vk::DeviceSize) -> vk::DeviceSize {
    value.div_ceil(alignment) * alignment
}

/// One case's SSBO pair, carved out of a single allocation exactly like
/// upstream: `bufferIn` bound at offset 0, `bufferOut` at offset
/// `BUFFER_BYTES`, one `HOST_VISIBLE|HOST_COHERENT` mapping for both.
///
/// Cases that do not free their buffers leave them to `vkDestroyDevice`;
/// the freeing recipes destroy them early through [`free_buffers`].
struct Buffers {
    input: vk::Buffer,
    output: vk::Buffer,
    memory: vk::DeviceMemory,
}

/// Creates and initializes the SSBO pair for `case`.
fn create_buffers(gpu: &Gpu, case: &Case) -> Result<Buffers, Error> {
    // Upstream `crash_copy` creates transfer-capable buffers; every other case
    // only needs them as storage buffers.
    let (input_usage, output_usage) = match case.init {
        BufferInit::Transfer => (
            vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC,
            vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
        ),
        BufferInit::Default | BufferInit::K64 | BufferInit::MinusOne => (
            vk::BufferUsageFlags::STORAGE_BUFFER,
            vk::BufferUsageFlags::STORAGE_BUFFER,
        ),
    };
    let input_info = vk::BufferCreateInfo::default()
        .size(BUFFER_BYTES)
        .usage(input_usage)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    let output_info = vk::BufferCreateInfo::default()
        .size(BUFFER_BYTES)
        .usage(output_usage)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    // SAFETY: plain object creation on a live device.
    let input = unsafe { gpu.device.create_buffer(&input_info, None) }.map_err(vk_err)?;
    // SAFETY: plain object creation on a live device.
    let output = unsafe { gpu.device.create_buffer(&output_info, None) }.map_err(vk_err)?;

    // SAFETY: `input` is a valid buffer of this device.
    let input_requirements = unsafe { gpu.device.get_buffer_memory_requirements(input) };
    // SAFETY: `output` is a valid buffer of this device.
    let output_requirements = unsafe { gpu.device.get_buffer_memory_requirements(output) };
    let output_offset = align_up(BUFFER_BYTES, output_requirements.alignment);
    let allocation_size = output_offset + BUFFER_BYTES;
    let ty = memory_type(
        &gpu.memory_properties,
        input_requirements.memory_type_bits & output_requirements.memory_type_bits,
    )
    .ok_or(Error::NoMemoryType)?;
    let memory_info = vk::MemoryAllocateInfo::default()
        .allocation_size(allocation_size)
        .memory_type_index(ty);
    // SAFETY: one allocation for the whole case, large enough for both
    // buffers at their aligned offsets.
    let memory = unsafe { gpu.device.allocate_memory(&memory_info, None) }.map_err(vk_err)?;

    // SAFETY: offsets 0 and `output_offset` are within the allocation and
    // satisfy the buffer alignment requirements.
    unsafe {
        gpu.device
            .bind_buffer_memory(input, memory, 0)
            .map_err(vk_err)?;
        gpu.device
            .bind_buffer_memory(output, memory, output_offset)
            .map_err(vk_err)?;
    }

    let (in_words, out_words) = buffer_init_words(case.init);
    // SAFETY: the memory type is host-visible and coherent, the mapping
    // covers both buffers (allocation is `allocation_size`), and the word
    // slices match the buffer sizes, so the copies stay in bounds.
    unsafe {
        let ptr = gpu
            .device
            .map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
            .map_err(vk_err)?;
        std::ptr::copy_nonoverlapping(
            in_words.as_ptr().cast::<u8>(),
            ptr.cast::<u8>(),
            in_words.len() * 4,
        );
        std::ptr::copy_nonoverlapping(
            out_words.as_ptr().cast::<u8>(),
            ptr.cast::<u8>().add(output_offset as usize),
            out_words.len() * 4,
        );
        gpu.device.unmap_memory(memory);
    }

    Ok(Buffers {
        input,
        output,
        memory,
    })
}

/// The descriptor set, pipeline layout, shader module, and compute
/// pipeline for one case. All children of the device; reclaimed by
/// `vkDestroyDevice`.
struct Program {
    set: vk::DescriptorSet,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
}

/// Builds the SSBO descriptor set and the compute pipeline for `case`, or
/// nothing for a shaderless case (upstream `crash_copy`).
fn create_program(gpu: &Gpu, buffers: &Buffers, case: &Case) -> Result<Option<Program>, Error> {
    if case.shader.is_none() {
        return Ok(None);
    }
    let bindings = [
        vk::DescriptorSetLayoutBinding {
            binding: 0,
            descriptor_type: vk::DescriptorType::STORAGE_BUFFER,
            descriptor_count: 1,
            stage_flags: vk::ShaderStageFlags::COMPUTE,
            ..Default::default()
        },
        vk::DescriptorSetLayoutBinding {
            binding: 1,
            descriptor_type: vk::DescriptorType::STORAGE_BUFFER,
            descriptor_count: 1,
            stage_flags: vk::ShaderStageFlags::COMPUTE,
            ..Default::default()
        },
    ];
    let layout_info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
    // SAFETY: plain object creation on a live device.
    let layout =
        unsafe { gpu.device.create_descriptor_set_layout(&layout_info, None) }.map_err(vk_err)?;

    let pool_sizes = [vk::DescriptorPoolSize {
        ty: vk::DescriptorType::STORAGE_BUFFER,
        descriptor_count: 2,
    }];
    let pool_info = vk::DescriptorPoolCreateInfo::default()
        .pool_sizes(&pool_sizes)
        .max_sets(1);
    // SAFETY: plain object creation on a live device.
    let pool = unsafe { gpu.device.create_descriptor_pool(&pool_info, None) }.map_err(vk_err)?;

    let sets_info = vk::DescriptorSetAllocateInfo::default()
        .descriptor_pool(pool)
        .set_layouts(std::slice::from_ref(&layout));
    // SAFETY: the layout belongs to the same device and the pool has room
    // for one set.
    let set = *unsafe { gpu.device.allocate_descriptor_sets(&sets_info) }
        .map_err(vk_err)?
        .first()
        .expect("one descriptor set was requested");

    let in_info = vk::DescriptorBufferInfo {
        buffer: buffers.input,
        offset: 0,
        range: vk::WHOLE_SIZE,
    };
    let out_info = vk::DescriptorBufferInfo {
        buffer: buffers.output,
        offset: 0,
        range: vk::WHOLE_SIZE,
    };
    let writes = [
        vk::WriteDescriptorSet::default()
            .dst_set(set)
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(std::slice::from_ref(&in_info)),
        vk::WriteDescriptorSet::default()
            .dst_set(set)
            .dst_binding(1)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(std::slice::from_ref(&out_info)),
    ];
    // SAFETY: the writes reference buffers bound to live memory of the
    // same device.
    unsafe { gpu.device.update_descriptor_sets(&writes, &[]) };

    let pipeline_layout_info =
        vk::PipelineLayoutCreateInfo::default().set_layouts(std::slice::from_ref(&layout));
    // SAFETY: plain object creation on a live device.
    let pipeline_layout = unsafe {
        gpu.device
            .create_pipeline_layout(&pipeline_layout_info, None)
    }
    .map_err(vk_err)?;

    let words = translate(case).map_err(|e| Error::Shader(e.to_string()))?;
    let shader_info = vk::ShaderModuleCreateInfo::default().code(&words);
    // SAFETY: the SPIR-V comes from naga's validated output for this case.
    let module = unsafe { gpu.device.create_shader_module(&shader_info, None) }.map_err(vk_err)?;

    let stage = vk::PipelineShaderStageCreateInfo::default()
        .stage(vk::ShaderStageFlags::COMPUTE)
        .module(module)
        .name(c"main");
    let pipeline_info = vk::ComputePipelineCreateInfo::default()
        .stage(stage)
        .layout(pipeline_layout);
    // SAFETY: one compute pipeline from a live module and layout; a null
    // cache is the documented no-cache case.
    let pipeline = unsafe {
        gpu.device.create_compute_pipelines(
            vk::PipelineCache::null(),
            std::slice::from_ref(&pipeline_info),
            None,
        )
    }
    .map_err(|(_, e)| vk_err(e))?
    .pop()
    .expect("one pipeline was requested");

    Ok(Some(Program {
        set,
        pipeline_layout,
        pipeline,
    }))
}

/// The command pool and the case's command buffers.
struct Commands {
    buffers: Vec<vk::CommandBuffer>,
}

/// Records the case's command buffers. The last buffer is always the empty
/// crash-check buffer; upstream allocates it separately but records the
/// same thing.
fn create_commands(
    gpu: &Gpu,
    case: &Case,
    program: Option<&Program>,
    ssbos: &Buffers,
    event: Option<vk::Event>,
) -> Result<Commands, Error> {
    let pool_info = vk::CommandPoolCreateInfo::default().queue_family_index(gpu.family);
    // SAFETY: plain object creation on a live device.
    let pool = unsafe { gpu.device.create_command_pool(&pool_info, None) }.map_err(vk_err)?;

    let count = match case.recipe {
        Recipe::InfiniteLoop
        | Recipe::BinarySemaphoreWait
        | Recipe::HostTimelineSemaphore
        | Recipe::CopyFreedBuffers
        | Recipe::DispatchFreedBuffers
        | Recipe::OutOfBoundsDispatch => 2,
        Recipe::HostEvent => 3,
    };
    let alloc_info = vk::CommandBufferAllocateInfo::default()
        .command_pool(pool)
        .level(vk::CommandBufferLevel::PRIMARY)
        .command_buffer_count(count);
    // SAFETY: the pool was created on this device for this queue family.
    let buffers = unsafe { gpu.device.allocate_command_buffers(&alloc_info) }.map_err(vk_err)?;

    let begin =
        vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
    for (i, &cb) in buffers[..buffers.len() - 1].iter().enumerate() {
        // SAFETY: freshly allocated, not pending, recorded in order.
        unsafe {
            gpu.device
                .begin_command_buffer(cb, &begin)
                .map_err(vk_err)?;
            if case.recipe == Recipe::CopyFreedBuffers {
                // Upstream `crash_copy`: copy the first 4 bytes of the input
                // into the output. The buffers are freed before the submit.
                let region = vk::BufferCopy {
                    src_offset: 0,
                    dst_offset: 0,
                    size: 4,
                };
                gpu.device.cmd_copy_buffer(
                    cb,
                    ssbos.input,
                    ssbos.output,
                    std::slice::from_ref(&region),
                );
            } else {
                let program = program.expect("shader recipes carry a pipeline");
                gpu.device
                    .cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, program.pipeline);
                gpu.device.cmd_bind_descriptor_sets(
                    cb,
                    vk::PipelineBindPoint::COMPUTE,
                    program.pipeline_layout,
                    0,
                    std::slice::from_ref(&program.set),
                    &[],
                );
                gpu.device.cmd_dispatch(cb, 1, 1, 1);
                // Only the first recipe buffer carries the case's own hang: a
                // dispatch, then a wait on a never-signaled event, then another
                // dispatch to see if commands execute after the wait. Later
                // buffers are the plain "is anything still executing" submits
                // (upstream's `primary_cb2`).
                if i == 0 && case.recipe == Recipe::HostEvent {
                    // The event is created unsignaled and never signaled;
                    // upstream also never destroys it (the device reclaims it).
                    let event = event.expect("host-event recipe carries its event");
                    gpu.device.cmd_wait_events(
                        cb,
                        std::slice::from_ref(&event),
                        vk::PipelineStageFlags::HOST,
                        vk::PipelineStageFlags::TOP_OF_PIPE,
                        &[],
                        &[],
                        &[],
                    );
                    // Dispatch again to see if commands execute after the wait.
                    gpu.device.cmd_dispatch(cb, 1, 1, 1);
                } else if i == 0 && case.recipe == Recipe::HostTimelineSemaphore {
                    gpu.device.cmd_dispatch(cb, 1, 1, 1);
                }
            }
            gpu.device.end_command_buffer(cb).map_err(vk_err)?;
        }
    }

    Ok(Commands { buffers })
}

/// Destroys the case's buffers and frees their memory before any submit.
/// This is the deliberate invalid use of upstream's freeing crash cases: the
/// recorded commands and the descriptor set still name these handles when the
/// queue runs them, and the driver is expected to fault or reject that.
fn free_buffers(gpu: &Gpu, buffers: Buffers) {
    // SAFETY: the buffers and their memory were created on this device and
    // are destroyed exactly once here. Nothing is pending on the queue yet;
    // the stale handles are only used by the submission that follows, which
    // is the invalid use under test.
    unsafe {
        gpu.device.destroy_buffer(buffers.input, None);
        gpu.device.destroy_buffer(buffers.output, None);
        gpu.device.free_memory(buffers.memory, None);
    }
}

/// Submits one command buffer to the case's queue, no fence (upstream
/// passes `VK_NULL_HANDLE`).
fn submit(gpu: &Gpu, cb: vk::CommandBuffer) -> Result<(), Error> {
    let info = vk::SubmitInfo::default().command_buffers(std::slice::from_ref(&cb));
    // SAFETY: the queue belongs to the device and the command buffer was
    // allocated from a pool created for that queue family.
    unsafe {
        gpu.device
            .queue_submit(gpu.queue, std::slice::from_ref(&info), vk::Fence::null())
    }
    .map_err(vk_err)
}

/// `vkQueueWaitIdle`, mapping device-lost to an outcome instead of an error.
fn wait_idle(gpu: &Gpu) -> Result<Outcome, Error> {
    // SAFETY: the queue is a valid handle of this device.
    match unsafe { gpu.device.queue_wait_idle(gpu.queue) } {
        Ok(()) => Ok(Outcome::Completed),
        Err(vk::Result::ERROR_DEVICE_LOST) => Ok(Outcome::DeviceLost),
        Err(e) => Err(vk_err(e)),
    }
}

fn create_timeline_semaphore(gpu: &Gpu, initial_value: u64) -> Result<vk::Semaphore, Error> {
    let mut timeline_info = vk::SemaphoreTypeCreateInfo::default()
        .semaphore_type(vk::SemaphoreType::TIMELINE)
        .initial_value(initial_value);
    let create_info = vk::SemaphoreCreateInfo::default().push_next(&mut timeline_info);
    // SAFETY: timeline semaphore support was checked and enabled when this
    // device was created; the returned handle is owned by the device.
    unsafe { gpu.device.create_semaphore(&create_info, None) }.map_err(vk_err)
}

fn signal_timeline_semaphore(gpu: &Gpu, signal: &vk::SemaphoreSignalInfo<'_>) -> Result<(), Error> {
    match gpu
        .timeline_dispatch
        .expect("timeline operation requires timeline-enabled device")
    {
        TimelineDispatch::Core => {
            // SAFETY: the signal info refers to a live timeline semaphore on
            // this Vulkan 1.2 device.
            unsafe { gpu.device.signal_semaphore(signal) }.map_err(vk_err)
        }
        TimelineDispatch::Khr => {
            let timeline = ash::khr::timeline_semaphore::Device::new(&gpu.instance, &gpu.device);
            // SAFETY: the KHR extension was enabled during device creation.
            unsafe { timeline.signal_semaphore(signal) }.map_err(vk_err)
        }
    }
}

fn wait_timeline_semaphores(
    gpu: &Gpu,
    wait: &vk::SemaphoreWaitInfo<'_>,
    timeout: u64,
) -> Result<(), Error> {
    match gpu
        .timeline_dispatch
        .expect("timeline operation requires timeline-enabled device")
    {
        TimelineDispatch::Core => {
            // SAFETY: the wait info refers to a live timeline semaphore on
            // this Vulkan 1.2 device.
            unsafe { gpu.device.wait_semaphores(wait, timeout) }.map_err(vk_err)
        }
        TimelineDispatch::Khr => {
            let timeline = ash::khr::timeline_semaphore::Device::new(&gpu.instance, &gpu.device);
            // SAFETY: the KHR extension was enabled during device creation.
            unsafe { timeline.wait_semaphores(wait, timeout) }.map_err(vk_err)
        }
    }
}

/// Runs the case's own submissions, mirroring the flow of each upstream
/// `.cc` file.
fn run_recipe(
    gpu: &Gpu,
    case: &Case,
    cbs: &[vk::CommandBuffer],
    semaphore: Option<vk::Semaphore>,
    timeline_semaphores: Option<[vk::Semaphore; 2]>,
) -> Result<Outcome, Error> {
    match case.recipe {
        Recipe::InfiniteLoop => {
            eprintln!("hcf: submit (long-running dispatch)...");
            submit(gpu, cbs[0])?;
            // Expected to block until the driver resets the GPU, or until
            // the watchdog fires.
            wait_idle(gpu)
        }
        Recipe::CopyFreedBuffers | Recipe::DispatchFreedBuffers | Recipe::OutOfBoundsDispatch => {
            eprintln!("hcf: submit (crash workload)...");
            submit(gpu, cbs[0])?;
            wait_idle(gpu)
        }
        Recipe::HostEvent => {
            eprintln!("hcf: submit 1 (dispatch, wait on never-signaled event, dispatch)...");
            submit(gpu, cbs[0])?;
            // NOTE (upstream): this can return VK_SUCCESS while the hang is
            // in progress; the second submission is what exposes it.
            let first = wait_idle(gpu)?;
            eprintln!("hcf: submit 2 (plain dispatch)...");
            submit(gpu, cbs[1])?;
            let second = wait_idle(gpu)?;
            Ok(merge(first, second))
        }
        Recipe::BinarySemaphoreWait => {
            let semaphore = semaphore.expect("binary-semaphore recipe carries its semaphore");
            let semaphores = [semaphore];
            let stages = [vk::PipelineStageFlags::ALL_COMMANDS];
            for submission in 1..=5 {
                eprintln!("hcf: submit {submission} (wait on never-signaled semaphore)...");
                let info = vk::SubmitInfo::default()
                    .command_buffers(std::slice::from_ref(&cbs[0]))
                    .wait_semaphores(&semaphores)
                    .wait_dst_stage_mask(&stages);
                // SAFETY: the semaphore and command buffer belong to this
                // device; repeated unsignaled waits intentionally reproduce
                // the upstream robustness workload under the child watchdog.
                unsafe {
                    gpu.device.queue_submit(
                        gpu.queue,
                        std::slice::from_ref(&info),
                        vk::Fence::null(),
                    )
                }
                .map_err(vk_err)?;
                std::thread::sleep(Duration::from_micros(500));
            }
            wait_idle(gpu)
        }
        Recipe::HostTimelineSemaphore => {
            let [queue_wait, host_wait] =
                timeline_semaphores.expect("timeline-semaphore recipe carries both semaphores");
            let semaphores = [queue_wait];
            let values = [0x20];
            let stages = [vk::PipelineStageFlags::ALL_COMMANDS];
            let mut timeline_submit =
                vk::TimelineSemaphoreSubmitInfo::default().wait_semaphore_values(&values);
            let submit_info = vk::SubmitInfo::default()
                .push_next(&mut timeline_submit)
                .wait_semaphores(&semaphores)
                .wait_dst_stage_mask(&stages)
                .command_buffers(std::slice::from_ref(&cbs[0]));
            eprintln!("hcf: submit waiting on timeline semaphore value 0x20...");
            // SAFETY: both semaphores and the command buffer belong to this
            // timeline-enabled device; the host signal below releases this queue wait.
            unsafe {
                gpu.device.queue_submit(
                    gpu.queue,
                    std::slice::from_ref(&submit_info),
                    vk::Fence::null(),
                )
            }
            .map_err(vk_err)?;

            let signal = vk::SemaphoreSignalInfo::default()
                .semaphore(queue_wait)
                .value(0x20);
            eprintln!("hcf: host-signalling the first timeline semaphore...");
            // SAFETY: `queue_wait` is a live timeline semaphore on the device,
            // and 0x20 is greater than its initial value 0x10.
            signal_timeline_semaphore(gpu, &signal)?;

            let semaphores = [host_wait];
            let wait_values = [0x20];
            let wait = vk::SemaphoreWaitInfo::default()
                .semaphores(&semaphores)
                .values(&wait_values);
            eprintln!("hcf: host waiting forever on the never-signalled semaphore...");
            // SAFETY: this intentional infinite wait is isolated in the child
            // runner and terminated by its process watchdog.
            wait_timeline_semaphores(gpu, &wait, u64::MAX)?;
            Ok(Outcome::Completed)
        }
    }
}

/// Upstream's crash check: an empty submission fenced with a 30 s wait
/// detects a wedged queue or a lost device without trusting the case's own
/// waits.
fn crash_check(gpu: &Gpu, cb: vk::CommandBuffer) -> Result<Outcome, Error> {
    let begin =
        vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
    // SAFETY: the buffer is freshly allocated and not pending.
    unsafe {
        gpu.device
            .begin_command_buffer(cb, &begin)
            .map_err(vk_err)?;
        gpu.device.end_command_buffer(cb).map_err(vk_err)?;
    }

    // SAFETY: plain object creation on a live device.
    let fence = unsafe {
        gpu.device
            .create_fence(&vk::FenceCreateInfo::default(), None)
    }
    .map_err(vk_err)?;

    eprintln!("hcf: crash check (empty submit, fenced 30s wait)...");
    // SAFETY: the fence was just created unsignaled on this device.
    let waited = unsafe {
        let info = vk::SubmitInfo::default().command_buffers(std::slice::from_ref(&cb));
        gpu.device
            .queue_submit(gpu.queue, std::slice::from_ref(&info), fence)
            .map_err(vk_err)?;
        gpu.device.wait_for_fences(
            std::slice::from_ref(&fence),
            true,
            FENCE_TIMEOUT.as_nanos() as u64,
        )
    };
    match waited {
        Ok(()) => wait_idle(gpu),
        Err(vk::Result::TIMEOUT) => Ok(Outcome::HangDetected),
        Err(vk::Result::ERROR_DEVICE_LOST) => Ok(Outcome::DeviceLost),
        Err(e) => Err(vk_err(e)),
    }
}

/// The worse of two outcomes: `DeviceLost` > `HangDetected` > `Completed`.
fn merge(a: Outcome, b: Outcome) -> Outcome {
    use Outcome::*;
    match (a, b) {
        (DeviceLost, _) | (_, DeviceLost) => DeviceLost,
        (HangDetected, _) | (_, HangDetected) => HangDetected,
        (Completed, Completed) => Completed,
    }
}

/// Executes one case on the first compute-capable device.
///
/// This is the whole workload: buffers and descriptors are created like
/// upstream, the recipe's submissions run, and the crash check has the
/// final say. The caller is expected to have armed a [`crate::Watchdog`]:
/// a true hang never returns from here.
///
/// # Errors
///
/// Any setup failure (no loader, no device, no memory type, translation
/// failure, driver error). Hangs and device loss are outcomes, not errors.
pub fn execute(case: &Case) -> Result<Outcome, Error> {
    let require_timeline = case.recipe == Recipe::HostTimelineSemaphore;
    let gpu = Gpu::new(require_timeline)?;
    let buffers = create_buffers(&gpu, case)?;
    let program = create_program(&gpu, &buffers, case)?;

    let event = match case.recipe {
        Recipe::HostEvent => Some(
            // SAFETY: plain object creation on a live device; unsignaled by
            // default.
            unsafe {
                gpu.device
                    .create_event(&vk::EventCreateInfo::default(), None)
            }
            .map_err(vk_err)?,
        ),
        Recipe::InfiniteLoop
        | Recipe::BinarySemaphoreWait
        | Recipe::HostTimelineSemaphore
        | Recipe::CopyFreedBuffers
        | Recipe::DispatchFreedBuffers
        | Recipe::OutOfBoundsDispatch => None,
    };
    let semaphore = match case.recipe {
        Recipe::BinarySemaphoreWait => Some(
            // SAFETY: plain object creation on a live device; binary
            // semaphores start unsignaled.
            unsafe {
                gpu.device
                    .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
            }
            .map_err(vk_err)?,
        ),
        Recipe::InfiniteLoop
        | Recipe::HostEvent
        | Recipe::HostTimelineSemaphore
        | Recipe::CopyFreedBuffers
        | Recipe::DispatchFreedBuffers
        | Recipe::OutOfBoundsDispatch => None,
    };
    let timeline_semaphores = if require_timeline {
        Some([
            create_timeline_semaphore(&gpu, 0x10)?,
            create_timeline_semaphore(&gpu, 0x10)?,
        ])
    } else {
        None
    };

    let commands = create_commands(&gpu, case, program.as_ref(), &buffers, event)?;
    if case.recipe.frees_buffers_before_submit() {
        free_buffers(&gpu, buffers);
    }
    let (recipe_cbs, check_cb) = commands.buffers.split_at(commands.buffers.len() - 1);

    let recipe = run_recipe(&gpu, case, recipe_cbs, semaphore, timeline_semaphores)?;
    let check = crash_check(&gpu, check_cb[0])?;
    Ok(merge(recipe, check))
}

/// Maps a Vulkan result to an [`Error`].
fn vk_err(e: vk::Result) -> Error {
    Error::Vulkan(e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeline_dispatch_selects_core_extension_or_rejects_the_device() {
        assert_eq!(
            timeline_dispatch_for(vk::API_VERSION_1_2, false, true),
            Some(TimelineDispatch::Core)
        );
        assert_eq!(
            timeline_dispatch_for(vk::API_VERSION_1_1, true, true),
            Some(TimelineDispatch::Khr)
        );
        assert_eq!(
            timeline_dispatch_for(vk::API_VERSION_1_1, false, true),
            None
        );
        assert_eq!(
            timeline_dispatch_for(vk::API_VERSION_1_2, false, false),
            None
        );
        assert_eq!(timeline_dispatch_for(vk::API_VERSION_1_0, true, true), None);
    }
}
