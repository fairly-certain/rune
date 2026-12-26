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

#[cfg(all(target_vendor = "apple", feature = "metal-backend"))]
#[test]
fn all_video_metallib_entries_load_and_build_pipelines_without_wgsl_compiler() {
    use std::collections::BTreeSet;
    use std::ffi::c_void;
    use std::ptr::NonNull;

    use rune_objc::metal::{
        MTLComputePipelineDescriptor, MTLPipelineOption, MTLPixelFormat,
        MTLRenderPipelineDescriptor,
    };
    use rune_objc::{AnyObject, NSString, autoreleasepool};

    use super::SurfaceRenderer;
    use super::gpu_tests::Gpu;

    #[allow(unsafe_code)]
    #[link(name = "System")]
    unsafe extern "C" {
        fn dispatch_data_create(
            buffer: NonNull<c_void>,
            size: usize,
            queue: *mut c_void,
            destructor: *const c_void,
        ) -> *mut AnyObject;
        fn dispatch_release(object: *mut AnyObject);
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum EntryStage {
        Vertex,
        Fragment,
        Compute,
    }

    fn entry_stage(symbol: &str) -> EntryStage {
        let entry = symbol.split_once("::").map_or(symbol, |(_, name)| name);
        if entry == "vs" || entry.starts_with("vs_") {
            EntryStage::Vertex
        } else if entry == "fs" || entry.starts_with("fs_") {
            EntryStage::Fragment
        } else {
            EntryStage::Compute
        }
    }

    let Some(gpu) = Gpu::try_new(rune_gpu::metal::instance()) else {
        return;
    };
    let Some(raw_device) = rune_gpu::metal::raw_device(&gpu.device) else {
        return;
    };

    assert!(
        !metal::table::SOURCES.is_empty(),
        "metal_table::SOURCES must not be empty"
    );
    for pair in metal::table::SOURCES.windows(2) {
        assert!(
            pair[0] < pair[1],
            "metal_table::SOURCES must be strictly sorted"
        );
    }
    assert!(
        !metal::table::FUNCTIONS.is_empty(),
        "metal_table::FUNCTIONS must not be empty"
    );
    for pair in metal::table::FUNCTIONS.windows(2) {
        assert!(
            pair[0].0 < pair[1].0,
            "metal_table::FUNCTIONS must be strictly sorted by key"
        );
    }

    autoreleasepool(|| {
        let bytes = metal::active_library();
        assert!(
            bytes.starts_with(b"MTLB"),
            "active video metallib must start with MTLB magic"
        );

        #[allow(unsafe_code)]
        let library = unsafe {
            // SAFETY: `bytes` is a non-empty `'static` slice; passing a null destructor
            // (`DISPATCH_DATA_DESTRUCTOR_DEFAULT`) makes libdispatch copy `bytes`.
            // `dispatch_release` balances `dispatch_data_create` once Metal finishes reading.
            let data = dispatch_data_create(
                NonNull::from(bytes).cast(),
                bytes.len(),
                std::ptr::null_mut(),
                std::ptr::null(),
            );
            assert!(!data.is_null(), "dispatch_data_create returned null");
            let lib = raw_device.new_library_with_data(data.cast_const());
            dispatch_release(data);
            lib
        }
        .expect("active video_native*.metallib must load into MTLDevice");

        let raw_names = library.function_names();
        let mut archive_names = BTreeSet::new();
        for i in 0..raw_names.len() {
            let Some(ptr) = raw_names.get_raw(i) else {
                continue;
            };
            if ptr.is_null() {
                continue;
            }
            #[allow(unsafe_code)]
            // SAFETY: `MTLLibrary.functionNames` contains toll-free bridged `NSString *`.
            let name = unsafe { NSString::read_ptr(ptr.cast()) };
            archive_names.insert(name);
        }

        let mut vertex_fns = Vec::new();
        let mut fragment_fns = Vec::new();
        let mut compute_fns = Vec::new();

        for &(key, symbol, _sized, _workgroup, _wg_mem) in metal::table::FUNCTIONS {
            assert!(
                archive_names.contains(symbol),
                "metal_table entry ({key}, {symbol}) missing from active video metallib"
            );
            let func = library
                .new_function_with_name(&NSString::from_str(symbol))
                .unwrap_or_else(|| {
                    panic!("MTLLibrary::new_function_with_name failed for ({key}, {symbol})")
                });
            assert_eq!(
                func.name().to_string(),
                symbol,
                "loaded MTLFunction name mismatch for key {key}"
            );
            match entry_stage(symbol) {
                EntryStage::Vertex => vertex_fns.push((symbol, func)),
                EntryStage::Fragment => fragment_fns.push((symbol, func)),
                EntryStage::Compute => compute_fns.push((symbol, func)),
            }
        }

        if !vertex_fns.is_empty() || !fragment_fns.is_empty() {
            assert!(
                !vertex_fns.is_empty() && !fragment_fns.is_empty(),
                "video metallib render entries must include both vertex and fragment shaders (got {} vs, {} fs)",
                vertex_fns.len(),
                fragment_fns.len()
            );

            let mut matched_vs = vec![false; vertex_fns.len()];
            let mut matched_fs = vec![false; fragment_fns.len()];
            let mut first_err_for_vs: Vec<Option<String>> = vec![None; vertex_fns.len()];
            let mut first_err_for_fs: Vec<Option<String>> = vec![None; fragment_fns.len()];

            for (vi, (vs_sym, vs_fn)) in vertex_fns.iter().enumerate() {
                for (fi, (fs_sym, fs_fn)) in fragment_fns.iter().enumerate() {
                    let desc = MTLRenderPipelineDescriptor::new();
                    desc.set_vertex_function(Some(vs_fn));
                    desc.set_fragment_function(Some(fs_fn));
                    #[allow(unsafe_code)]
                    // SAFETY: Color attachment slot 0 always exists on a fresh descriptor.
                    let att = unsafe { desc.color_attachments().object_at_indexed_subscript(0) };
                    att.set_pixel_format(MTLPixelFormat::BGRA8Unorm);

                    match raw_device.new_render_pipeline_state(&desc, MTLPipelineOption::None, None)
                    {
                        Ok(_pso) => {
                            matched_vs[vi] = true;
                            matched_fs[fi] = true;
                        }
                        Err(err) => {
                            let msg = format!("{vs_sym} + {fs_sym}: {err:?}");
                            first_err_for_vs[vi].get_or_insert_with(|| msg.clone());
                            first_err_for_fs[fi].get_or_insert(msg);
                        }
                    }
                }
            }

            for (vi, (vs_sym, _)) in vertex_fns.iter().enumerate() {
                assert!(
                    matched_vs[vi],
                    "vertex entry {vs_sym} failed to build an MTLRenderPipelineState with any fragment entry ({:?})",
                    first_err_for_vs[vi]
                );
            }
            for (fi, (fs_sym, _)) in fragment_fns.iter().enumerate() {
                assert!(
                    matched_fs[fi],
                    "fragment entry {fs_sym} failed to build an MTLRenderPipelineState with any vertex entry ({:?})",
                    first_err_for_fs[fi]
                );
            }
        }

        for (cs_sym, cs_fn) in &compute_fns {
            let desc = MTLComputePipelineDescriptor::new();
            desc.set_compute_function(Some(cs_fn));
            raw_device
                .new_compute_pipeline_state(&desc, MTLPipelineOption::None, None)
                .unwrap_or_else(|err| {
                    panic!(
                        "compute entry {cs_sym} failed to build MTLComputePipelineState: {err:?}"
                    )
                });
        }
    });

    // Verify SurfaceRenderer resolves both the full video.wgsl and fast video_sdr_nv12.wgsl
    // pipelines across SDR and HDR target formats with zero runtime WGSL fallback misses.
    let misses_before = rune_gpu::metal::builtin_misses();
    let initial_format = rune_gpu::TextureFormat::Bgra8Unorm;
    let mut renderer = SurfaceRenderer::new(&gpu.device, initial_format);
    assert!(
        renderer.has_fast_pipeline_for(initial_format),
        "SurfaceRenderer::new must construct fast_pipeline for {initial_format:?} from metallib without WGSL compiler"
    );
    for format in [
        rune_gpu::TextureFormat::Rgba8Unorm,
        rune_gpu::TextureFormat::Rgba16Float,
    ] {
        renderer.ensure_format(&gpu.device, format);
        assert!(
            renderer.has_format(format),
            "SurfaceRenderer::ensure_format failed for {format:?}"
        );
        assert!(
            renderer.has_fast_pipeline_for(format),
            "SurfaceRenderer::ensure_format must construct fast_pipeline for {format:?} from metallib without WGSL compiler"
        );
    }
    assert_eq!(
        rune_gpu::metal::builtin_misses(),
        misses_before,
        "SurfaceRenderer pipeline creation must resolve every builtin video shader from video_native*.metallib with zero misses"
    );
}
