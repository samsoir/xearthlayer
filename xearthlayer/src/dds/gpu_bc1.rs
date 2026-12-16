//! The GPU worker's BC1 kernel (#484): `gpu_bc1.wgsl`, one 4 x 4 block per
//! invocation. It is one of the GPU worker's two BC1 kernels
//! (`Bc1Kernel::FitRefine`), beside `block_compression`'s
//! (`Bc1Kernel::BlockCompression`, the default until the scheduler's start
//! trial chooses per device).
//!
//! Every level of a tile's chain is one dispatch of the one pipeline over
//! that level's texture ([`MipChain`](crate::dds::gpu_mips::MipChain)),
//! writing its blocks at the level's place in the output buffer: one bind
//! group per level, made once with the tile's resources, and one compute
//! pass for the whole chain.
//!
//! The aim is the CPU kernel's quality (ISPC), not its bytes. The pure
//! part, tested by value, is what each level's uniform holds
//! ([`level_words`]); the quality is checked on hardware
//! (`tests/gpu_bc1_quality.rs`).

use crate::dds::gpu_mips::{buffer_with, bytes_of, LevelPlan, MipChain};

/// The shader: `bc1`.
const SHADER: &str = include_str!("gpu_bc1.wgsl");

/// The shader's entry point.
const ENTRY_POINT: &str = "bc1";

/// Edge of the shader's workgroup, in blocks (`@workgroup_size(8, 8)`).
const WORKGROUP: u32 = 8;

/// The uniform of one level (`Params`): its padded size, its place in the
/// output in u32 words, and a pad.
pub(crate) fn level_words(level: &LevelPlan) -> [u32; 4] {
    [
        level.padded_width,
        level.padded_height,
        (level.offset / 4) as u32,
        0,
    ]
}

/// The BC1 kernel's pipeline, made once per device.
pub(crate) struct Bc1Pipeline {
    pipeline: wgpu::ComputePipeline,
}

impl Bc1Pipeline {
    pub(crate) fn new(device: &wgpu::Device) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("tile-bc1"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("tile-bc1"),
            layout: None,
            module: &module,
            entry_point: Some(ENTRY_POINT),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            cache: None,
        });
        Self { pipeline }
    }

    /// The bind group of one level: its texture, the whole output buffer,
    /// and the level's uniform.
    pub(crate) fn bind_level(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        view: &wgpu::TextureView,
        output: &wgpu::Buffer,
        level: &LevelPlan,
    ) -> wgpu::BindGroup {
        let params = buffer_with(
            device,
            queue,
            "tile-bc1-params",
            wgpu::BufferUsages::UNIFORM,
            &bytes_of(&level_words(level)),
        );
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("tile-bc1"),
            layout: &self.pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: output.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: params.as_entire_binding(),
                },
            ],
        })
    }

    /// One bind group per level of `chain`, writing into `output`.
    pub(crate) fn bind_chain(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        chain: &MipChain,
        output: &wgpu::Buffer,
    ) -> Vec<wgpu::BindGroup> {
        chain
            .plan()
            .iter()
            .enumerate()
            .map(|(i, l)| self.bind_level(device, queue, &chain.level(i).view, output, l))
            .collect()
    }

    /// Records the dispatches that encode `plan`'s levels into `pass`, one
    /// per level with its bind group from `binds`.
    pub(crate) fn record(
        &self,
        pass: &mut wgpu::ComputePass,
        binds: &[wgpu::BindGroup],
        plan: &[LevelPlan],
    ) {
        pass.set_pipeline(&self.pipeline);
        for (bind, level) in binds.iter().zip(plan) {
            pass.set_bind_group(0, bind, &[]);
            pass.dispatch_workgroups(
                (level.padded_width / 4).div_ceil(WORKGROUP),
                (level.padded_height / 4).div_ceil(WORKGROUP),
                1,
            );
        }
    }
}

/// Which BC1 kernel the GPU worker runs (#484). Neither is faster
/// everywhere: on one 2-CU RADV iGPU the native kernel took 11.6 ms
/// against 22.6 for `block_compression` with Mesa 25.0.7, and 10.1 against
/// 5.1 with Mesa 26.2.4. Each GPU unit's start trial keeps the faster (#475);
/// `Default` is the kernel a worker starts with, and the one 0.5.1 shipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Bc1Kernel {
    /// `block_compression`'s BC1 kernel, a port of the ISPC algorithm.
    #[default]
    BlockCompression,
    /// The native fit and refine kernel, `gpu_bc1.wgsl` (#484, mmaechtel).
    FitRefine,
}

impl Bc1Kernel {
    /// Every kernel: the start trial's candidates (#484).
    pub const ALL: [Bc1Kernel; 2] = [Bc1Kernel::BlockCompression, Bc1Kernel::FitRefine];

    /// The kernel's name in the log and the diagnostics report.
    pub fn name(self) -> &'static str {
        match self {
            Self::BlockCompression => "block_compression",
            Self::FitRefine => "fit_refine",
        }
    }
}

/// The worker's BC1 kernel, made once per device.
pub(crate) enum Bc1Encoder {
    BlockCompression(block_compression::GpuBlockCompressor),
    FitRefine(Bc1Pipeline),
}

impl Bc1Encoder {
    pub(crate) fn new(kernel: Bc1Kernel, device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
        match kernel {
            Bc1Kernel::BlockCompression => Self::BlockCompression(
                block_compression::GpuBlockCompressor::new(device.clone(), queue.clone()),
            ),
            Bc1Kernel::FitRefine => Self::FitRefine(Bc1Pipeline::new(device)),
        }
    }

    pub(crate) fn kernel(&self) -> Bc1Kernel {
        match self {
            Self::BlockCompression(_) => Bc1Kernel::BlockCompression,
            Self::FitRefine(_) => Bc1Kernel::FitRefine,
        }
    }

    /// The bind groups a tile's resource set keeps: one per level for the
    /// native kernel; none for `block_compression`, which binds per tile.
    pub(crate) fn bind_chain(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        chain: &MipChain,
        output: &wgpu::Buffer,
    ) -> Vec<wgpu::BindGroup> {
        match self {
            Self::FitRefine(pipeline) => pipeline.bind_chain(device, queue, chain, output),
            Self::BlockCompression(_) => Vec::new(),
        }
    }

    /// Records every level's BC1 work into `pass`, each level written at
    /// its offset in `output`.
    pub(crate) fn record(
        &mut self,
        pass: &mut wgpu::ComputePass,
        binds: &[wgpu::BindGroup],
        chain: &MipChain,
        output: &wgpu::Buffer,
        plan: &[LevelPlan],
    ) {
        match self {
            Self::FitRefine(pipeline) => pipeline.record(pass, binds, plan),
            Self::BlockCompression(compressor) => {
                for (index, level) in plan.iter().enumerate() {
                    compressor.add_compression_task(
                        block_compression::CompressionVariant::BC1,
                        &chain.level(index).view,
                        level.padded_width,
                        level.padded_height,
                        output,
                        None,
                        Some(level.offset as u32),
                    );
                }
                compressor.compress(pass);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dds::gpu_mips::chain_plan;
    use crate::dds::{layout, DdsFormat};

    #[test]
    fn the_default_kernel_is_the_one_0_5_1_shipped() {
        // Neither kernel wins on every driver (#484): until the start trial
        // picks one per device, the worker runs block_compression's.
        assert_eq!(Bc1Kernel::default(), Bc1Kernel::BlockCompression);
    }

    /// The shader compiles, with no GPU, for Metal (MSL, at the versions
    /// macOS 15 and 26 give wgpu) and Vulkan's SPIR-V, with its entry
    /// point: a shader error fails here on every CI host rather than at the
    /// worker's start on a host with that GPU.
    #[test]
    fn the_shader_compiles_for_metal_and_vulkan_with_its_entry_point() {
        use naga::back::{msl, spv};
        use naga::valid::{Capabilities, ValidationFlags, Validator};

        let module = naga::front::wgsl::parse_str(SHADER)
            .unwrap_or_else(|e| panic!("{}", e.emit_to_string(SHADER)));
        let info = Validator::new(ValidationFlags::all(), Capabilities::default())
            .validate(&module)
            .unwrap_or_else(|e| panic!("{}", e.emit_to_string(SHADER)));
        assert!(
            module
                .entry_points
                .iter()
                .any(|ep| ep.name == ENTRY_POINT && ep.stage == naga::ShaderStage::Compute),
            "{ENTRY_POINT} is a compute entry point"
        );
        for lang_version in [(3, 2), (4, 0)] {
            let options = msl::Options {
                lang_version,
                ..msl::Options::default()
            };
            let pipeline = msl::PipelineOptions {
                entry_point: Some((naga::ShaderStage::Compute, ENTRY_POINT.to_string())),
                ..msl::PipelineOptions::default()
            };
            let (source, _) = msl::write_string(&module, &info, &options, &pipeline)
                .unwrap_or_else(|e| panic!("MSL {lang_version:?}: {e}"));
            assert!(source.contains(ENTRY_POINT), "MSL {lang_version:?}");
        }
        let pipeline = spv::PipelineOptions {
            shader_stage: naga::ShaderStage::Compute,
            entry_point: ENTRY_POINT.to_string(),
        };
        let words = spv::write_vec(&module, &info, &spv::Options::default(), Some(&pipeline))
            .unwrap_or_else(|e| panic!("SPIR-V: {e}"));
        // SPIR-V's magic number opens every module.
        assert_eq!(words.first(), Some(&0x0723_0203), "SPIR-V");
    }

    /// Each level's uniform is its padded size and its offset in words, for
    /// a full 4096 chain (every level a whole number of blocks) and an odd
    /// size (padded up, offsets after the padded levels before).
    #[test]
    fn a_levels_uniform_is_its_padded_size_and_its_offset_in_words() {
        let full = layout::full_chain_levels(4096, 4096) as usize;
        let plan = chain_plan(4096, 4096, full, DdsFormat::BC1);
        assert_eq!(plan.len(), 13);
        let mut words = 0;
        for (level, size) in plan.iter().zip((0..13).map(|i| 4096u32 >> i)) {
            let padded = size.next_multiple_of(4);
            assert_eq!(level_words(level), [padded, padded, words, 0]);
            // A level's blocks: 8 bytes, two words, each.
            words += (padded / 4) * (padded / 4) * 2;
        }

        let plan = chain_plan(
            37,
            23,
            layout::full_chain_levels(37, 23) as usize,
            DdsFormat::BC1,
        );
        let sizes = [(37, 23), (18, 11), (9, 5), (4, 2), (2, 1), (1, 0)];
        let mut words = 0;
        for (level, (w, h)) in plan.iter().zip(sizes) {
            let (pw, ph) = (u32::next_multiple_of(w, 4), u32::next_multiple_of(h, 4));
            assert_eq!(level_words(level), [pw, ph, words, 0], "{w}x{h}");
            words += (pw / 4) * (ph / 4) * 2;
        }
        // The last level's end is the payload's length, in words.
        assert_eq!(words as usize * 4, crate::dds::gpu_mips::chain_bytes(&plan));
    }
}
