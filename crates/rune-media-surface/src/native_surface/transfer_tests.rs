use super::*;
use super::gpu_tests::{Gpu, draw, pixel};

macro_rules! on_each_backend {
    ($wgpu:ident, $metal:ident, $body:ident) => {
        #[test]
        fn $wgpu() {
            let Some(gpu) = Gpu::headless_wgpu() else { return };
            $body(gpu);
        }
        #[cfg(all(target_vendor = "apple", feature = "metal-backend"))]
        #[test]
        fn $metal() {
            let Some(gpu) = Gpu::try_new(rune_gpu::metal::instance()) else { return };
            $body(gpu);
        }
    };
}

fn srgb_u8(x: f32) -> u8 {
    let x = if x <= 0.0031308 { x * 12.92 } else { 1.055 * x.powf(1.0 / 2.4) - 0.055 };
    (x.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn publish(s: &NativeSurface, b: ByteFrame, id: u64, native: bool) {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    if native {
        s.push(macos::PixelBuffer::from_bytes(&b).unwrap(), id).unwrap();
        return;
    }
    let _ = native;
    s.push_bytes(b, id).unwrap();
}

fn f16_to_f32(h: u16) -> f32 {
    let h = u32::from(h);
    let sign = (h & 0x8000) << 16;
    let exp = (h >> 10) & 0x1f;
    let mant = h & 0x03ff;
    let bits = if exp == 0 {
        sign | (mant as f32 * (1.0 / 16_777_216.0)).to_bits()
    } else if exp == 31 {
        sign | 0x7f80_0000 | (mant << 13) | if mant != 0 { 0x0040_0000 } else { 0 }
    } else {
        sign | ((exp + 112) << 23) | (mant << 13)
    };
    f32::from_bits(bits)
}

pub(super) fn pixel_f16(bytes: &[u8], width: u32, x: u32, y: u32) -> [f32; 4] {
    let at = ((y * width + x) * 8) as usize;
    [
        f16_to_f32(u16::from_le_bytes([bytes[at], bytes[at + 1]])),
        f16_to_f32(u16::from_le_bytes([bytes[at + 2], bytes[at + 3]])),
        f16_to_f32(u16::from_le_bytes([bytes[at + 4], bytes[at + 5]])),
        f16_to_f32(u16::from_le_bytes([bytes[at + 6], bytes[at + 7]])),
    ]
}

pub(super) fn render_into(
    gpu: &Gpu,
    renderer: &mut SurfaceRenderer,
    draws: &[SurfaceDraw],
    size: (u32, u32),
    format: rune_gpu::TextureFormat,
) -> Vec<u8> {
    let bpp = if format == rune_gpu::TextureFormat::Rgba16Float { 8 } else { 4 };
    render_into_bpp(gpu, renderer, draws, size, format, bpp)
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn render_into_on(
    device: &rune_gpu::Device,
    queue: &rune_gpu::Queue,
    renderer: &mut SurfaceRenderer,
    draws: &[SurfaceDraw],
    size: (u32, u32),
    format: rune_gpu::TextureFormat,
) -> Vec<u8> {
    let bpp = if format == rune_gpu::TextureFormat::Rgba16Float { 8 } else { 4 };
    renderer.prepare(device, queue, draws, size);
    for d in draws {
        assert_eq!(d.surface.last_error(), None);
    }
    let texture = device.create_texture(&rune_gpu::TextureDescriptor {
        label: Some("transfer-test-offscreen-on"),
        size: rune_gpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: rune_gpu::TextureDimension::D2,
        format,
        usage: rune_gpu::TextureUsages::RENDER_ATTACHMENT | rune_gpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&Default::default());
    let padded_row = (size.0 * bpp).div_ceil(256) * 256;
    let buffer = device.create_buffer(&rune_gpu::BufferDescriptor {
        label: Some("transfer-test-readback-on"),
        size: (padded_row * size.1) as u64,
        usage: rune_gpu::BufferUsages::COPY_DST | rune_gpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    {
        let mut pass = encoder.begin_render_pass(&rune_gpu::RenderPassDescriptor {
            color_attachments: &[Some(rune_gpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: rune_gpu::Operations { load: rune_gpu::LoadOp::Clear(rune_gpu::Color::TRANSPARENT), store: rune_gpu::StoreOp::Store },
            })],
            timestamp_writes: renderer.timestamp_writes(),
            ..Default::default()
        });
        for i in 0..renderer.len() {
            renderer.draw(&mut pass, i);
        }
    }
    encoder.copy_texture_to_buffer(
        rune_gpu::TexelCopyTextureInfo { texture: &texture, mip_level: 0, origin: rune_gpu::Origin3d::ZERO, aspect: rune_gpu::TextureAspect::All },
        rune_gpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: rune_gpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(padded_row), rows_per_image: Some(size.1) },
        },
        rune_gpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
    );
    renderer.submit(queue, encoder);
    let slice = buffer.slice(..);
    slice.map_async(rune_gpu::MapMode::Read, |_| {});
    device.poll(rune_gpu::PollType::wait_indefinitely()).expect("poll");
    let row = (size.0 * bpp) as usize;
    let stride = padded_row as usize;
    let pixels = {
        let data = slice.get_mapped_range().expect("mapped range");
        let mut out = Vec::with_capacity(row * size.1 as usize);
        for y in 0..size.1 as usize {
            out.extend_from_slice(&data[y * stride..y * stride + row]);
        }
        out
    };
    buffer.unmap();
    pixels
}

fn render_into_bpp(
    gpu: &Gpu,
    renderer: &mut SurfaceRenderer,
    draws: &[SurfaceDraw],
    size: (u32, u32),
    format: rune_gpu::TextureFormat,
    bpp: u32,
) -> Vec<u8> {
    let (completed, completion) = std::sync::mpsc::channel();
    for d in draws {
        let completed = completed.clone();
        d.surface.set_observer(Arc::new(move |t| {
            if t.completed_at.is_some() {
                completed.send(()).ok();
            }
        }));
    }
    renderer.prepare(&gpu.device, &gpu.queue, draws, size);
    for d in draws {
        assert_eq!(d.surface.last_error(), None);
    }
    let texture = gpu.device.create_texture(&rune_gpu::TextureDescriptor {
        label: Some("transfer-test-offscreen"),
        size: rune_gpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: rune_gpu::TextureDimension::D2,
        format,
        usage: rune_gpu::TextureUsages::RENDER_ATTACHMENT | rune_gpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&Default::default());
    let padded_row = (size.0 * bpp).div_ceil(256) * 256;
    let buffer = gpu.device.create_buffer(&rune_gpu::BufferDescriptor {
        label: Some("transfer-test-readback"),
        size: (padded_row * size.1) as u64,
        usage: rune_gpu::BufferUsages::COPY_DST | rune_gpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = gpu.device.create_command_encoder(&Default::default());
    {
        let mut pass = encoder.begin_render_pass(&rune_gpu::RenderPassDescriptor {
            color_attachments: &[Some(rune_gpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: rune_gpu::Operations { load: rune_gpu::LoadOp::Clear(rune_gpu::Color::TRANSPARENT), store: rune_gpu::StoreOp::Store },
            })],
            timestamp_writes: renderer.timestamp_writes(),
            ..Default::default()
        });
        for i in 0..renderer.len() {
            renderer.draw(&mut pass, i);
        }
    }
    encoder.copy_texture_to_buffer(
        rune_gpu::TexelCopyTextureInfo { texture: &texture, mip_level: 0, origin: rune_gpu::Origin3d::ZERO, aspect: rune_gpu::TextureAspect::All },
        rune_gpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: rune_gpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(padded_row), rows_per_image: Some(size.1) },
        },
        rune_gpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
    );
    renderer.submit(&gpu.queue, encoder);
    let slice = buffer.slice(..);
    slice.map_async(rune_gpu::MapMode::Read, |_| {});
    gpu.device.poll(rune_gpu::PollType::wait_indefinitely()).expect("poll");
    let row = (size.0 * bpp) as usize;
    let stride = padded_row as usize;
    let pixels = {
        let data = slice.get_mapped_range().expect("mapped range");
        let mut out = Vec::with_capacity(row * size.1 as usize);
        for y in 0..size.1 as usize {
            out.extend_from_slice(&data[y * stride..y * stride + row]);
        }
        out
    };
    buffer.unmap();
    for _ in draws {
        gpu.wait(&completion, std::time::Duration::from_secs(10)).expect("frame completion");
    }
    pixels
}

on_each_backend!(
    video_transfers_match_reference_in_linear_and_srgb_blend,
    video_transfers_match_reference_in_linear_and_srgb_blend_on_metal,
    video_transfers_match_reference_in_linear_and_srgb_blend_on
);
fn video_transfers_match_reference_in_linear_and_srgb_blend_on(gpu: Gpu) {
    let mut linear_renderer = SurfaceRenderer::new(&gpu.device, rune_gpu::TextureFormat::Rgba8UnormSrgb);
    let mut srgb_renderer = SurfaceRenderer::new(&gpu.device, rune_gpu::TextureFormat::Rgba8Unorm);
    assert!(!linear_renderer.srgb_blend(), "Rgba8UnormSrgb defaults to linear blending");
    assert!(srgb_renderer.srgb_blend(), "Rgba8Unorm defaults to sRGB blending");

    let surface = NativeSurface::new();
    let mut id = 0u64;

    let nv12_codes: &[[u8; 3]] = &[
        [0, 128, 128],
        [3, 128, 128],
        [16, 128, 128],
        [32, 128, 128],
        [51, 128, 128],
        [54, 128, 128],
        [64, 128, 128],
        [128, 128, 128],
        [192, 128, 128],
        [235, 128, 128],
        [255, 128, 128],
        [81, 90, 240],
        [145, 54, 34],
        [41, 240, 110],
    ];

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    let natives: &[bool] = &[false, true];
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    let natives: &[bool] = &[false];

    for &native in natives {
        for format in [Format::Nv12Video, Format::Nv12Full] {
            for matrix in [Matrix::Bt601, Matrix::Bt709] {
                for transfer in [Transfer::Srgb, Transfer::Bt709] {
                    let color = ColorInfo { matrix, transfer, gamut: ColorGamut::Srgb };
                    for &codes in nv12_codes {
                        id += 1;
                        publish(
                            &surface,
                            ByteFrame {
                                width: 8,
                                height: 8,
                                format,
                                color,
                                planes: [vec![codes[0]; 64], [codes[1], codes[2]].repeat(16)],
                            },
                            id,
                            native,
                        );
                        let draws = [draw(&surface, [0.0, 0.0, 8.0, 8.0])];
                        let lin_px = render_into(&gpu, &mut linear_renderer, &draws, (8, 8), rune_gpu::TextureFormat::Rgba8UnormSrgb);
                        let srgb_px = render_into(&gpu, &mut srgb_renderer, &draws, (8, 8), rune_gpu::TextureFormat::Rgba8Unorm);
                        let reference = nv12_reference(codes[0], codes[1], codes[2], format, color).map(srgb_u8);

                        let lin_p = pixel(&lin_px, 8, 4, 4);
                        let srgb_p = pixel(&srgb_px, 8, 4, 4);
                        for c in 0..3 {
                            assert!(
                                lin_p[c].abs_diff(reference[c]) <= 1,
                                "linear blend native={native} {format:?} {matrix:?} {transfer:?} {codes:?}: got {lin_p:?}, ref {reference:?}"
                            );
                            assert!(
                                srgb_p[c].abs_diff(reference[c]) <= 1,
                                "srgb blend native={native} {format:?} {matrix:?} {transfer:?} {codes:?}: got {srgb_p:?}, ref {reference:?}"
                            );
                            assert!(
                                lin_p[c].abs_diff(srgb_p[c]) <= 1,
                                "linear vs srgb blend diverged native={native} {format:?} {matrix:?} {transfer:?} {codes:?}: linear={lin_p:?}, srgb={srgb_p:?}"
                            );
                        }
                        assert_eq!(lin_p[3], 255);
                        assert_eq!(srgb_p[3], 255);

                        // sRGB NV12 full-range neutral chroma passes through exact in sRGB blend mode.
                        if format == Format::Nv12Full && transfer == Transfer::Srgb && codes[1] == 128 && codes[2] == 128 {
                            assert_eq!(
                                [srgb_p[0], srgb_p[1], srgb_p[2]],
                                [codes[0]; 3],
                                "sRGB NV12Full neutral must pass through unchanged in sRGB blend mode"
                            );
                        }
                    }
                }
            }
        }

        // BGRA frames in both transfers and both blend modes, including BT.709 code 54 (-> 70) and partial alpha.
        for transfer in [Transfer::Srgb, Transfer::Bt709] {
            let color = ColorInfo { matrix: Matrix::Bt709, transfer, gamut: ColorGamut::Srgb };
            for &v in &[0u8, 3, 16, 32, 51, 54, 64, 128, 192, 235, 255] {
                id += 1;
                publish(
                    &surface,
                    ByteFrame {
                        width: 8,
                        height: 8,
                        format: Format::Bgra,
                        color,
                        planes: [[v, v, v, 255].repeat(64), Vec::new()],
                    },
                    id,
                    native,
                );
                let draws = [draw(&surface, [0.0, 0.0, 8.0, 8.0])];
                let lin_px = render_into(&gpu, &mut linear_renderer, &draws, (8, 8), rune_gpu::TextureFormat::Rgba8UnormSrgb);
                let srgb_px = render_into(&gpu, &mut srgb_renderer, &draws, (8, 8), rune_gpu::TextureFormat::Rgba8Unorm);
                let expected = srgb_u8(linear(v as f32 / 255.0, transfer));
                let lin_p = pixel(&lin_px, 8, 4, 4);
                let srgb_p = pixel(&srgb_px, 8, 4, 4);
                for c in 0..3 {
                    assert!(
                        lin_p[c].abs_diff(expected) <= 1,
                        "linear BGRA native={native} {transfer:?} v={v}: got {lin_p:?}, ref {expected}"
                    );
                    assert!(
                        srgb_p[c].abs_diff(expected) <= 1,
                        "srgb BGRA native={native} {transfer:?} v={v}: got {srgb_p:?}, ref {expected}"
                    );
                }
                if transfer == Transfer::Srgb {
                    assert_eq!([srgb_p[0], srgb_p[1], srgb_p[2]], [v; 3], "sRGB BGRA must pass through exact in sRGB blend");
                }
            }
        }

        // Partial-alpha BGRA with BT.709 premultiplies in the blend target's space.
        id += 1;
        publish(
            &surface,
            ByteFrame {
                width: 8,
                height: 8,
                format: Format::Bgra,
                color: ColorInfo { matrix: Matrix::Bt709, transfer: Transfer::Bt709, gamut: ColorGamut::Srgb },
                planes: [[54u8, 54, 54, 128].repeat(64), Vec::new()],
            },
            id,
            native,
        );
        let draws = [draw(&surface, [0.0, 0.0, 8.0, 8.0])];
        let lin_px = render_into(&gpu, &mut linear_renderer, &draws, (8, 8), rune_gpu::TextureFormat::Rgba8UnormSrgb);
        let srgb_px = render_into(&gpu, &mut srgb_renderer, &draws, (8, 8), rune_gpu::TextureFormat::Rgba8Unorm);
        let a = 128.0 / 255.0;
        let lin_val = linear(54.0 / 255.0, Transfer::Bt709);
        let expected_lin = srgb_u8(lin_val * a);
        let expected_srgb = (rune_core::color::srgb_encode(lin_val) * a * 255.0).round() as u8;
        let lin_p = pixel(&lin_px, 8, 4, 4);
        let srgb_p = pixel(&srgb_px, 8, 4, 4);
        for c in 0..3 {
            assert!(lin_p[c].abs_diff(expected_lin) <= 1, "linear premul BGRA BT.709: got {lin_p:?}, want {expected_lin}");
            assert!(srgb_p[c].abs_diff(expected_srgb) <= 1, "srgb premul BGRA BT.709: got {srgb_p:?}, want {expected_srgb}");
        }
        assert_eq!(lin_p[3], 128);
        assert_eq!(srgb_p[3], 128);
    }
}

on_each_backend!(
    byte_frames_do_not_retain_stale_binds,
    byte_frames_do_not_retain_stale_binds_on_metal,
    byte_frames_do_not_retain_stale_binds_on
);
fn byte_frames_do_not_retain_stale_binds_on(gpu: Gpu) {
    let mut renderer = SurfaceRenderer::new(&gpu.device, rune_gpu::TextureFormat::Rgba8UnormSrgb);
    let surface = NativeSurface::new();
    let one_shot_native = cfg!(any(target_os = "macos", target_os = "ios"));
    for id in 1..=12u64 {
        publish(&surface, synthetic(16, 16, id), id, one_shot_native);
        let _ = render_into(&gpu, &mut renderer, &[draw(&surface, [0.0, 0.0, 16.0, 16.0])], (16, 16), rune_gpu::TextureFormat::Rgba8UnormSrgb);
    }
    if one_shot_native {
        assert_eq!(renderer.kept_bind_counts(), vec![0], "one-shot textures must not be retained in Prepared::binds");
    } else {
        // `SurfaceRenderer` pools `Source::Bytes` in a 2-slot `ByteRingPool` in synchronous steady
        // state (matching `pipeline::byte_ring_tests`), so `Prepared::binds` retains only the
        // single standby slot across 12 frames and evicts it on `trim_unused`.
        assert_eq!(renderer.kept_bind_counts(), vec![1], "pooled byte ring must retain only the standby slot's bind group");
        renderer.trim_unused();
        assert_eq!(renderer.kept_bind_counts(), vec![0], "trim_unused must evict the standby byte-ring bind group");
    }
}

on_each_backend!(
    display_p3_renders_unclamped_on_rgba16float_and_clamps_on_srgb_blend,
    display_p3_renders_unclamped_on_rgba16float_and_clamps_on_srgb_blend_on_metal,
    display_p3_renders_unclamped_on_rgba16float_and_clamps_on_srgb_blend_on
);
fn display_p3_renders_unclamped_on_rgba16float_and_clamps_on_srgb_blend_on(gpu: Gpu) {
    let mut f16_renderer = SurfaceRenderer::new(&gpu.device, rune_gpu::TextureFormat::Rgba16Float);
    let mut lin_renderer = SurfaceRenderer::new(&gpu.device, rune_gpu::TextureFormat::Rgba8UnormSrgb);
    let mut srgb_renderer = SurfaceRenderer::new(&gpu.device, rune_gpu::TextureFormat::Rgba8Unorm);
    assert!(!f16_renderer.srgb_blend(), "Rgba16Float defaults to linear blending");
    assert!(!lin_renderer.srgb_blend());
    assert!(srgb_renderer.srgb_blend());

    let surface = NativeSurface::new();
    let mut id = 0u64;
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    let natives: &[bool] = &[false, true];
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    let natives: &[bool] = &[false];

    let bgra_cases: &[([u8; 4], Transfer)] = &[
        ([0, 0, 255, 255], Transfer::Srgb),      // pure Display P3 red
        ([0, 255, 0, 255], Transfer::Srgb),      // pure Display P3 green
        ([0, 0, 255, 128], Transfer::Srgb),      // 50%-alpha Display P3 red
        ([60, 120, 200, 255], Transfer::Srgb),   // warm Display P3 orange (in-gamut shift)
        ([60, 120, 200, 128], Transfer::Srgb),   // 50%-alpha warm Display P3 orange
        ([0, 0, 255, 255], Transfer::Bt709),     // pure Display P3 red with BT.709 transfer
    ];

    for &native in natives {
        for &(bgra, transfer) in bgra_cases {
            id += 1;
            let color = ColorInfo { matrix: Matrix::Bt709, transfer, gamut: ColorGamut::DisplayP3 };
            publish(
                &surface,
                ByteFrame { width: 8, height: 8, format: Format::Bgra, color, planes: [bgra.repeat(64), Vec::new()] },
                id,
                native,
            );
            let draws = [draw(&surface, [0.0, 0.0, 8.0, 8.0])];
            let f16_px = render_into(&gpu, &mut f16_renderer, &draws, (8, 8), rune_gpu::TextureFormat::Rgba16Float);
            let lin_px = render_into(&gpu, &mut lin_renderer, &draws, (8, 8), rune_gpu::TextureFormat::Rgba8UnormSrgb);
            let srgb_px = render_into(&gpu, &mut srgb_renderer, &draws, (8, 8), rune_gpu::TextureFormat::Rgba8Unorm);

            let rgb_in = [bgra[2] as f32 / 255.0, bgra[1] as f32 / 255.0, bgra[0] as f32 / 255.0];
            let a = bgra[3] as f32 / 255.0;
            let lin_srgb = rune_core::color::linear_p3_to_srgb(rgb_in.map(|x| linear(x, transfer)));

            let got_f16 = pixel_f16(&f16_px, 8, 4, 4);
            assert!(got_f16.iter().all(|v| v.is_finite()), "NaN/inf on f16: {got_f16:?}");
            for c in 0..3 {
                assert!(
                    (got_f16[c] - lin_srgb[c] * a).abs() < 0.01,
                    "f16 BGRA native={native} {bgra:?} {transfer:?} ch {c}: got {got_f16:?}, want {:?}",
                    lin_srgb.map(|v| v * a),
                );
            }
            assert!((got_f16[3] - a).abs() < 0.01);

            if bgra == [0, 0, 255, 255] {
                assert!(got_f16[0] > 1.2 && got_f16[1] < -0.04 && got_f16[2] < -0.015, "P3 red f16: {got_f16:?}");
            }
            if bgra == [0, 255, 0, 255] {
                assert!(got_f16[0] < -0.22 && got_f16[1] > 1.04 && got_f16[2] < -0.07, "P3 green f16: {got_f16:?}");
            }

            let got_lin = pixel(&lin_px, 8, 4, 4);
            let got_srgb = pixel(&srgb_px, 8, 4, 4);
            let want_lin = lin_srgb.map(|v| srgb_u8(v * a));
            let want_srgb = lin_srgb.map(|v| (rune_core::color::srgb_encode(v.clamp(0.0, 1.0)) * a * 255.0).round() as u8);
            for c in 0..3 {
                assert!(got_lin[c].abs_diff(want_lin[c]) <= 1, "lin BGRA {bgra:?}: got {got_lin:?}, want {want_lin:?}");
                assert!(got_srgb[c].abs_diff(want_srgb[c]) <= 1, "srgb BGRA {bgra:?}: got {got_srgb:?}, want {want_srgb:?}");
            }
            assert_eq!(got_lin[3], bgra[3]);
            assert_eq!(got_srgb[3], bgra[3]);
        }

        // Switching gamut in place on the same surface with identical pixels updates uniforms.
        let orange = [60u8, 120, 200, 255].repeat(64);
        id += 1;
        publish(&surface, ByteFrame { width: 8, height: 8, format: Format::Bgra, color: ColorInfo::default(), planes: [orange.clone(), Vec::new()] }, id, native);
        let srgb_out = pixel(&render_into(&gpu, &mut srgb_renderer, &[draw(&surface, [0.0, 0.0, 8.0, 8.0])], (8, 8), rune_gpu::TextureFormat::Rgba8Unorm), 8, 4, 4);
        assert_eq!(srgb_out, [200, 120, 60, 255]);
        id += 1;
        let p3_info = ColorInfo { gamut: ColorGamut::DisplayP3, ..ColorInfo::default() };
        publish(&surface, ByteFrame { width: 8, height: 8, format: Format::Bgra, color: p3_info, planes: [orange, Vec::new()] }, id, native);
        let p3_out = pixel(&render_into(&gpu, &mut srgb_renderer, &[draw(&surface, [0.0, 0.0, 8.0, 8.0])], (8, 8), rune_gpu::TextureFormat::Rgba8Unorm), 8, 4, 4);
        assert!(p3_out[0].abs_diff(213) <= 1 && p3_out[1].abs_diff(115) <= 1 && p3_out[2].abs_diff(42) <= 1, "p3_out={p3_out:?}");

        // NV12 Display P3 across both ranges, both matrices, and both transfers.
        let nv12_samples: &[(Format, [u8; 3])] = &[
            (Format::Nv12Full, [54, 99, 255]),    // BT.709 pure red
            (Format::Nv12Full, [182, 30, 12]),    // BT.709 pure green
            (Format::Nv12Video, [63, 102, 240]),  // BT.709 limited-range red
            (Format::Nv12Video, [128, 128, 128]), // neutral gray
        ];
        for &(format, codes) in nv12_samples {
            for matrix in [Matrix::Bt601, Matrix::Bt709] {
                for transfer in [Transfer::Srgb, Transfer::Bt709] {
                    id += 1;
                    let color = ColorInfo { matrix, transfer, gamut: ColorGamut::DisplayP3 };
                    publish(
                        &surface,
                        ByteFrame {
                            width: 8,
                            height: 8,
                            format,
                            color,
                            planes: [vec![codes[0]; 64], [codes[1], codes[2]].repeat(16)],
                        },
                        id,
                        native,
                    );
                    let draws = [draw(&surface, [0.0, 0.0, 8.0, 8.0])];
                    let f16_px = render_into(&gpu, &mut f16_renderer, &draws, (8, 8), rune_gpu::TextureFormat::Rgba16Float);
                    let srgb_px = render_into(&gpu, &mut srgb_renderer, &draws, (8, 8), rune_gpu::TextureFormat::Rgba8Unorm);
                    let ref_lin = nv12_reference(codes[0], codes[1], codes[2], format, color);
                    let got_f16 = pixel_f16(&f16_px, 8, 4, 4);
                    for c in 0..3 {
                        assert!(
                            (got_f16[c] - ref_lin[c]).abs() < 0.01,
                            "f16 NV12 native={native} {format:?} {matrix:?} {transfer:?} {codes:?}: got {got_f16:?}, ref {ref_lin:?}",
                        );
                    }
                    let want_srgb = ref_lin.map(srgb_u8);
                    let got_srgb = pixel(&srgb_px, 8, 4, 4);
                    for c in 0..3 {
                        assert!(
                            got_srgb[c].abs_diff(want_srgb[c]) <= 1,
                            "srgb NV12 native={native} {format:?} {matrix:?} {transfer:?} {codes:?}: got {got_srgb:?}, ref {want_srgb:?}",
                        );
                    }
                    if matrix == Matrix::Bt709 && (codes == [54, 99, 255] || codes == [63, 102, 240]) {
                        assert!(got_f16[0] > 1.2 && got_f16[1] < -0.04, "NV12 P3 red must be unclamped: {got_f16:?}");
                    }
                }
            }
        }
    }
}

on_each_backend!(
    downscale_supersampling_averages_in_linear_light_and_uses_single_tap_up_to_1_5x,
    downscale_supersampling_averages_in_linear_light_and_uses_single_tap_up_to_1_5x_on_metal,
    downscale_supersampling_averages_in_linear_light_and_uses_single_tap_up_to_1_5x_on
);
fn downscale_supersampling_averages_in_linear_light_and_uses_single_tap_up_to_1_5x_on(gpu: Gpu) {
    let mut srgb_renderer = SurfaceRenderer::new(&gpu.device, rune_gpu::TextureFormat::Rgba8Unorm);
    let mut lin_renderer = SurfaceRenderer::new(&gpu.device, rune_gpu::TextureFormat::Rgba8UnormSrgb);
    assert!(srgb_renderer.srgb_blend());
    assert!(!lin_renderer.srgb_blend());

    // 8x8 black/white checkerboard downscaled 2x -> 4x4 (ratio 2.0 > 1.5, multi-tap):
    // Linear-light average is 0.5 -> sRGB ~188, NOT gamma-space average ~128.
    let mut checker = Vec::with_capacity(8 * 8 * 4);
    for y in 0..8u32 {
        for x in 0..8u32 {
            let v = if (x + y) % 2 == 0 { 0u8 } else { 255u8 };
            checker.extend_from_slice(&[v, v, v, 255]);
        }
    }
    let surface = NativeSurface::new();
    surface
        .push_bytes(
            ByteFrame {
                width: 8,
                height: 8,
                format: Format::Bgra,
                color: ColorInfo::default(),
                planes: [checker, Vec::new()],
            },
            1,
        )
        .unwrap();
    let draws = [draw(&surface, [0.0, 0.0, 4.0, 4.0])];
    let srgb_px = render_into(&gpu, &mut srgb_renderer, &draws, (4, 4), rune_gpu::TextureFormat::Rgba8Unorm);
    let lin_px = render_into(&gpu, &mut lin_renderer, &draws, (4, 4), rune_gpu::TextureFormat::Rgba8UnormSrgb);
    let want = srgb_u8(0.5);
    for y in 0..4u32 {
        for x in 0..4u32 {
            let sp = pixel(&srgb_px, 4, x, y);
            let lp = pixel(&lin_px, 4, x, y);
            assert!(
                sp[0].abs_diff(want) <= 2 && sp[1].abs_diff(want) <= 2 && sp[2].abs_diff(want) <= 2,
                "srgb_blend downscale must average in linear light (~{want}) at ({x}, {y}), got {sp:?}"
            );
            assert!(
                lp[0].abs_diff(want) <= 2 && lp[1].abs_diff(want) <= 2 && lp[2].abs_diff(want) <= 2,
                "linear downscale mismatch (~{want}) at ({x}, {y}), got {lp:?}"
            );
            assert_eq!(sp[3], 255);
            assert_eq!(lp[3], 255);
        }
    }

    // Threshold tap selection on high-contrast alternating vertical stripes (0 / 255).
    let make_stripes = |w: u32, h: u32| {
        let mut px = Vec::with_capacity((w * h * 4) as usize);
        for _y in 0..h {
            for x in 0..w {
                let v = if x % 2 == 0 { 0u8 } else { 255u8 };
                px.extend_from_slice(&[v, v, v, 255]);
            }
        }
        ByteFrame {
            width: w,
            height: h,
            format: Format::Bgra,
            color: ColorInfo::default(),
            planes: [px, Vec::new()],
        }
    };

    // Ratio 1.5x (6x4 -> 4x4): single-tap hardware bilinear.
    // At x = 0 (buffer x = 0.75 = 75% texel 0 + 25% texel 1), single-tap bilinear produces ~64
    // whereas 2-tap linear-light supersampling would average 0.0 and srgb_decode(0.625) -> ~116.
    surface.push_bytes(make_stripes(6, 4), 2).unwrap();
    let mild_draws = [draw(&surface, [0.0, 0.0, 4.0, 4.0])];
    let mild_srgb = render_into(&gpu, &mut srgb_renderer, &mild_draws, (4, 4), rune_gpu::TextureFormat::Rgba8Unorm);
    let mild_lin = render_into(&gpu, &mut lin_renderer, &mild_draws, (4, 4), rune_gpu::TextureFormat::Rgba8UnormSrgb);
    for (label, buf) in [("srgb_blend", &mild_srgb), ("linear", &mild_lin)] {
        let p = pixel(buf, 4, 0, 1);
        assert!(
            p[0].abs_diff(64) <= 3 && p[1].abs_diff(64) <= 3 && p[2].abs_diff(64) <= 3 && p[3] == 255,
            "1.5x shrink ({label}) must stay single-tap bilinear (~64, not ~116), got {p:?}"
        );
    }

    // Ratio 1.6x (8x4 -> 5x4): crosses > 1.5x into 2-tap linear-light supersampling.
    // At x = 2 (buffer x = 4.0, midpoint of texel 3=255 and texel 4=0), 1-tap bilinear gives ~128
    // whereas 2-tap linear-light averages srgb_decode(0.9) and srgb_decode(0.1) -> ~170.
    surface.push_bytes(make_stripes(8, 4), 3).unwrap();
    let super_draws = [draw(&surface, [0.0, 0.0, 5.0, 4.0])];
    let super_srgb = render_into(&gpu, &mut srgb_renderer, &super_draws, (5, 4), rune_gpu::TextureFormat::Rgba8Unorm);
    let super_lin = render_into(&gpu, &mut lin_renderer, &super_draws, (5, 4), rune_gpu::TextureFormat::Rgba8UnormSrgb);
    for (label, buf) in [("srgb_blend", &super_srgb), ("linear", &super_lin)] {
        let p = pixel(buf, 5, 2, 1);
        assert!(
            p[0].abs_diff(170) <= 4 && p[1].abs_diff(170) <= 4 && p[2].abs_diff(170) <= 4 && p[3] == 255,
            "1.6x shrink ({label}) must use 2-tap linear supersampling (~170, not ~128), got {p:?}"
        );
    }

    // Asymmetric crop + 90° rotation: 16x16 frame with bright red outside crop (4, 2, 8, 4) and
    // black/white checkerboard inside. Rotated 90° CW -> display 4x8, drawn 2x4 (ratio 2x per axis).
    let mut cropped = Vec::with_capacity(16 * 16 * 4);
    for y in 0..16u32 {
        for x in 0..16u32 {
            let inside = (4..12).contains(&x) && (2..6).contains(&y);
            if inside {
                let v = if (x + y) % 2 == 0 { 0u8 } else { 255u8 };
                cropped.extend_from_slice(&[v, v, v, 255]);
            } else {
                // BGRA red to catch any crop-clamp or rotated-axis bleed immediately.
                cropped.extend_from_slice(&[0, 0, 255, 255]);
            }
        }
    }
    let vf = crate::frame::VideoFrame::builder_from_bytes(
        ByteFrame {
            width: 16,
            height: 16,
            format: Format::Bgra,
            color: ColorInfo::default(),
            planes: [cropped, Vec::new()],
        },
        4,
    )
    .unwrap()
    .crop(crate::frame::CropRect::new(4, 2, 8, 4))
    .unwrap()
    .rotation(crate::frame::Rotation::Deg90)
    .build();
    surface.push_video_frame(&vf);
    let rot_draws = [draw(&surface, [0.0, 0.0, 2.0, 4.0])];
    let rot_srgb = render_into(&gpu, &mut srgb_renderer, &rot_draws, (2, 4), rune_gpu::TextureFormat::Rgba8Unorm);
    for y in 0..4u32 {
        for x in 0..2u32 {
            let p = pixel(&rot_srgb, 2, x, y);
            assert!(
                p[0].abs_diff(want) <= 3
                    && p[1].abs_diff(want) <= 3
                    && p[2].abs_diff(want) <= 3
                    && p[0].abs_diff(p[1]) <= 1
                    && p[0].abs_diff(p[2]) <= 1
                    && p[3] == 255,
                "rotated asymmetric crop downscale mismatch (~{want}, neutral) at ({x}, {y}): {p:?}"
            );
        }
    }

    // Partial-alpha checkerboard (8x8 -> 4x4): opaque black vs 50%-alpha white.
    // Premultiplied linear average: rgb = 0.5 * 128/255 ≈ 0.251, a = 0.5 * (1 + 128/255) ≈ 0.751.
    // Linear target stores srgb_u8(0.251) ≈ 137; srgb_blend encodes straight (0.251 / 0.751) * 0.751 ≈ 117.
    let mut alpha_checker = Vec::with_capacity(8 * 8 * 4);
    for y in 0..8u32 {
        for x in 0..8u32 {
            if (x + y) % 2 == 0 {
                alpha_checker.extend_from_slice(&[0, 0, 0, 255]);
            } else {
                alpha_checker.extend_from_slice(&[255, 255, 255, 128]);
            }
        }
    }
    surface
        .push_bytes(
            ByteFrame {
                width: 8,
                height: 8,
                format: Format::Bgra,
                color: ColorInfo::default(),
                planes: [alpha_checker, Vec::new()],
            },
            5,
        )
        .unwrap();
    let alpha_draws = [draw(&surface, [0.0, 0.0, 4.0, 4.0])];
    let alpha_srgb = render_into(&gpu, &mut srgb_renderer, &alpha_draws, (4, 4), rune_gpu::TextureFormat::Rgba8Unorm);
    let alpha_lin = render_into(&gpu, &mut lin_renderer, &alpha_draws, (4, 4), rune_gpu::TextureFormat::Rgba8UnormSrgb);
    let a_lin = 0.5 * (1.0 + 128.0 / 255.0);
    let rgb_lin = 0.5 * (128.0 / 255.0);
    let want_lin_rgb = srgb_u8(rgb_lin);
    let want_srgb_rgb = (srgb_u8(rgb_lin / a_lin) as f32 * a_lin).round() as u8;
    let want_a = (a_lin * 255.0).round() as u8;
    let pa_srgb = pixel(&alpha_srgb, 4, 1, 1);
    let pa_lin = pixel(&alpha_lin, 4, 1, 1);
    assert!(
        pa_srgb[0].abs_diff(want_srgb_rgb) <= 3 && pa_srgb[3].abs_diff(want_a) <= 2,
        "partial-alpha srgb_blend mismatch (want rgb~{want_srgb_rgb}, a~{want_a}): {pa_srgb:?}"
    );
    assert!(
        pa_lin[0].abs_diff(want_lin_rgb) <= 3 && pa_lin[3].abs_diff(want_a) <= 2,
        "partial-alpha linear mismatch (want rgb~{want_lin_rgb}, a~{want_a}): {pa_lin:?}"
    );

    // HDR downscale (Rgba16Float linear, 8x8 -> 4x4): EDR values > 1.0 must average without clamping.
    let f32_to_f16 = |v: f32| -> u16 {
        let bits = v.to_bits();
        let sign = ((bits >> 16) & 0x8000) as u16;
        let exp = ((bits >> 23) & 0xff) as i32;
        let mant = bits & 0x007f_ffff;
        let unbiased = exp - 127 + 15;
        if exp == 0 || unbiased <= 0 {
            return sign;
        }
        if exp == 0xff || unbiased >= 31 {
            return sign | 0x7c00;
        }
        sign | ((unbiased as u16) << 10) | ((mant >> 13) as u16)
    };
    let mut hdr_checker = Vec::with_capacity(8 * 8 * 8);
    for y in 0..8u32 {
        for x in 0..8u32 {
            let rgba = if (x + y) % 2 == 0 { [0.0f32, 0.0, 0.0, 1.0] } else { [4.0, 2.0, 1.0, 1.0] };
            for ch in rgba {
                hdr_checker.extend_from_slice(&f32_to_f16(ch).to_le_bytes());
            }
        }
    }
    surface
        .push_bytes(
            ByteFrame {
                width: 8,
                height: 8,
                format: Format::Rgba16Float,
                color: ColorInfo { transfer: Transfer::Linear, ..ColorInfo::default() },
                planes: [hdr_checker, Vec::new()],
            },
            6,
        )
        .unwrap();
    let mut hdr_renderer = SurfaceRenderer::new(&gpu.device, rune_gpu::TextureFormat::Rgba16Float);
    let hdr_draws = [draw(&surface, [0.0, 0.0, 4.0, 4.0])];
    let hdr_px = render_into(&gpu, &mut hdr_renderer, &hdr_draws, (4, 4), rune_gpu::TextureFormat::Rgba16Float);
    let hp = pixel_f16(&hdr_px, 4, 1, 1);
    assert!(
        (hp[0] - 2.0).abs() <= 0.05
            && (hp[1] - 1.0).abs() <= 0.05
            && (hp[2] - 0.5).abs() <= 0.05
            && (hp[3] - 1.0).abs() <= 0.02,
        "HDR linear downscale must preserve EDR > 1.0 (~[2.0, 1.0, 0.5, 1.0]), got {hp:?}"
    );
}
