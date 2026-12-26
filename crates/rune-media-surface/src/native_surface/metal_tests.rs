//! Unit tests for `rune-media-surface`'s crate-local precompiled Metal shader library
//! (`video_native*.metallib`).

use super::metal;

#[test]
fn video_metallib_archives_and_table_are_valid_and_sorted() {
    for (name, bytes) in [
        (
            "video_native.metallib",
            include_bytes!("../../shaders/metal/video_native.metallib").as_slice(),
        ),
        (
            "video_native_ios.metallib",
            include_bytes!("../../shaders/metal/video_native_ios.metallib").as_slice(),
        ),
        (
            "video_native_ios_sim.metallib",
            include_bytes!("../../shaders/metal/video_native_ios_sim.metallib").as_slice(),
        ),
    ] {
        assert!(
            bytes.starts_with(b"MTLB") && bytes.len() > 1024,
            "crates/rune-media-surface/shaders/metal/{name} must be a valid Metal library binary",
        );
    }

    assert_eq!(
        metal::table::SOURCES.len(),
        2,
        "expected 2 precompiled rune-media-surface video shaders (video.wgsl + video_sdr_nv12.wgsl)"
    );
    let video_hash = rune_core::blake3::hash(include_str!("video.wgsl").as_bytes()).to_hex();
    let fast_hash =
        rune_core::blake3::hash(include_str!("video_sdr_nv12.wgsl").as_bytes()).to_hex();
    let mut expected_sources = [&video_hash.as_str()[..32], &fast_hash.as_str()[..32]];
    expected_sources.sort();
    assert_eq!(
        metal::table::SOURCES,
        expected_sources.as_slice(),
        "precompiled Metal video shader hashes are stale against video.wgsl / video_sdr_nv12.wgsl; rerun scripts/precompile-metal-shaders.sh on macOS"
    );
    assert_eq!(
        metal::table::FUNCTIONS.len(),
        4,
        "expected vs + fs entries for video.wgsl and vs + fs_sdr_nv12_passthrough for video_sdr_nv12.wgsl"
    );
    let vs_count = metal::table::FUNCTIONS
        .iter()
        .filter(|entry| entry.1.ends_with("::vs"))
        .count();
    let fs_count = metal::table::FUNCTIONS
        .iter()
        .filter(|entry| entry.1.ends_with("::fs"))
        .count();
    let fast_fs_count = metal::table::FUNCTIONS
        .iter()
        .filter(|entry| entry.1.ends_with("::fs_sdr_nv12_passthrough"))
        .count();
    assert_eq!(
        (vs_count, fs_count, fast_fs_count),
        (2, 1, 1),
        "expected 2 ::vs, 1 ::fs, and 1 ::fs_sdr_nv12_passthrough entries in metal_table::FUNCTIONS"
    );
    for pair in metal::table::FUNCTIONS.windows(2) {
        assert!(
            pair[0].0 < pair[1].0,
            "rune-media-surface FUNCTIONS must be strictly sorted by key"
        );
    }

    // Registration must be safe and idempotent on all platforms.
    metal::register_builtin_library();
    metal::register_builtin_library();
}

#[cfg(all(target_vendor = "apple", feature = "metal-backend"))]
#[test]
fn fast_pipeline_draws_from_metallib_without_wgsl_compiler() {
    use super::gpu_tests::{Gpu, draw};
    use super::{ByteFrame, ColorGamut, ColorInfo, Format, Matrix, NativeSurface, SurfaceRenderer, Transfer};

    let Some(gpu) = Gpu::try_new(rune_gpu::metal::instance()) else { return };
    let misses_before = rune_gpu::metal::builtin_misses();
    let format = rune_gpu::TextureFormat::Bgra8Unorm;
    let mut renderer = SurfaceRenderer::new(&gpu.device, format);
    assert!(
        renderer.has_fast_pipeline(),
        "SurfaceRenderer::new must populate fast_pipeline from video_native*.metallib on Apple Metal without metal-wgsl-compiler"
    );
    assert_eq!(
        rune_gpu::metal::builtin_misses(),
        misses_before,
        "SurfaceRenderer::new must resolve both video.wgsl and video_sdr_nv12.wgsl with zero precompiled misses"
    );

    // Draw a real SDR NV12 frame through the precompiled fast pipeline and read back pixels.
    let (src_w, src_h) = (16u32, 16u32);
    let y_plane = vec![180u8; (src_w * src_h) as usize];
    let mut uv_plane = Vec::with_capacity((src_w * src_h / 2) as usize);
    for _ in 0..((src_w / 2) * (src_h / 2)) {
        uv_plane.extend_from_slice(&[100u8, 190u8]);
    }
    let frame = ByteFrame {
        width: src_w,
        height: src_h,
        format: Format::Nv12Video,
        color: ColorInfo {
            matrix: Matrix::Bt709,
            transfer: Transfer::Srgb,
            gamut: ColorGamut::Srgb,
        },
        planes: [y_plane, uv_plane],
    };
    let surface = NativeSurface::new();
    surface.push_bytes(frame, 1).unwrap();
    let vp = (32u32, 32u32);
    let d = draw(&surface, [0.0, 0.0, vp.0 as f32, vp.1 as f32]);
    renderer.prepare(&gpu.device, &gpu.queue, &[d], vp);
    assert!(
        renderer.draw_uses_fast_path(0),
        "SDR NV12 BT.709 draw must qualify for the lean fast pipeline"
    );

    let tex = gpu.device.create_texture(&rune_gpu::TextureDescriptor {
        label: Some("fast_pipeline_target"),
        size: rune_gpu::Extent3d { width: vp.0, height: vp.1, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: rune_gpu::TextureDimension::D2,
        format,
        usage: rune_gpu::TextureUsages::RENDER_ATTACHMENT | rune_gpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = tex.create_view(&Default::default());
    let bpr = (vp.0 * 4).div_ceil(256) * 256;
    let readback = gpu.device.create_buffer(&rune_gpu::BufferDescriptor {
        label: Some("fast_pipeline_readback"),
        size: u64::from(bpr * vp.1),
        usage: rune_gpu::BufferUsages::MAP_READ | rune_gpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut enc = gpu.device.create_command_encoder(&Default::default());
    renderer.encode_waits(&mut enc);
    {
        let mut pass = enc.begin_render_pass(&rune_gpu::RenderPassDescriptor {
            color_attachments: &[Some(rune_gpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: rune_gpu::Operations {
                    load: rune_gpu::LoadOp::Clear(rune_gpu::Color::TRANSPARENT),
                    store: rune_gpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        renderer.draw(&mut pass, 0);
    }
    enc.copy_texture_to_buffer(
        rune_gpu::TexelCopyTextureInfo {
            texture: &tex,
            mip_level: 0,
            origin: rune_gpu::Origin3d::ZERO,
            aspect: rune_gpu::TextureAspect::All,
        },
        rune_gpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: rune_gpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(bpr),
                rows_per_image: Some(vp.1),
            },
        },
        rune_gpu::Extent3d { width: vp.0, height: vp.1, depth_or_array_layers: 1 },
    );
    renderer.submit(&gpu.queue, enc);
    gpu.device.poll(rune_gpu::PollType::wait_indefinitely()).unwrap();
    let slice = readback.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(rune_gpu::MapMode::Read, move |res| {
        tx.send(res).ok();
    });
    gpu.device.poll(rune_gpu::PollType::wait_indefinitely()).unwrap();
    rx.recv().unwrap().unwrap();
    let mapped = slice.get_mapped_range().unwrap();
    // Centre pixel (16, 16) in Bgra8Unorm: Y=180, Cb=100, Cr=190 (BT.709 video range)
    // yields roughly R=255, G=168, B=138, A=255 (stored as B, G, R, A).
    let at = (16 * bpr + 16 * 4) as usize;
    let [b, g, r, a] = [mapped[at], mapped[at + 1], mapped[at + 2], mapped[at + 3]];
    drop(mapped);
    readback.unmap();
    assert_eq!(a, 255, "rendered NV12 centre pixel must be opaque");
    assert!(r > g && g > b, "expected warm NV12 BT.709 output (R > G > B), got R={r} G={g} B={b}");
    assert!(r >= 250, "expected high red channel from Cr=190, got R={r}");
}

#[test]
fn video_metallib_target_selection_distinguishes_macos_ios_and_ios_simulator() {
    assert_eq!(metal::library_for_target("macos", ""), Some("video_native.metallib"));
    assert_eq!(metal::library_for_target("ios", ""), Some("video_native_ios.metallib"));
    assert_eq!(metal::library_for_target("ios", "sim"), Some("video_native_ios_sim.metallib"));
    assert_eq!(metal::library_for_target("linux", ""), None);
    assert_eq!(metal::library_for_target("windows", ""), None);

    #[cfg(target_os = "macos")]
    assert_eq!(
        metal::active_library(),
        include_bytes!("../../shaders/metal/video_native.metallib").as_slice(),
    );
    #[cfg(all(target_os = "ios", not(target_abi = "sim")))]
    assert_eq!(
        metal::active_library(),
        include_bytes!("../../shaders/metal/video_native_ios.metallib").as_slice(),
    );
    #[cfg(all(target_os = "ios", target_abi = "sim"))]
    assert_eq!(
        metal::active_library(),
        include_bytes!("../../shaders/metal/video_native_ios_sim.metallib").as_slice(),
    );
}
