use super::super::*;
#[cfg(not(target_arch = "wasm32"))]
use super::TimingPool;
use super::damage::{TrackedSurfaceDraw, insert_draw_slot};
use super::{Prepared, PreparedBinding, SurfaceRenderer};
use rune_core::Blend;
use rune_gpu::util::DeviceExt;

#[repr(C)]
#[derive(Clone, Copy)]
struct Uniforms {
    viewport: [f32; 4],
    node: [f32; 4],
    image: [f32; 4],
    radii: [f32; 4],
    clip: [f32; 4],
    fade: [u32; 4],
    // format (0 RGB [BGRA/Rgba16Float], 1 NV12 video, 2 NV12 full, 3 P010 video, 4 P010 full),
    // matrix+gamut+invert flags (bit 0 BT.709, bit 1 Display P3, bit 2 BT.2020 matrix, bit 3 BT.2020 gamut, bit 6 Smart Invert),
    // transfer (0/1 lin sRGB/BT.709, 2/3 srgb_blend sRGB/BT.709, 4/5 lin/srgb Linear, 6/7 lin/srgb PQ, 8/9 lin/srgb HLG),
    // alpha.
    color: [f32; 4],
    // Exact mapping flag, source dimensions, horizontal mirror flag.
    sampling: [f32; 4],
    // `Orient`: centred upright to centred buffer coordinates.
    orient: [f32; 4],
    // [content_edr, target_edr, src_max_pq, dst_max_pq] for PQ/HLG BT.2390 EETF tone mapping.
    hdr: [f32; 4],
    // Clean-aperture crop rectangle [x, y, width, height] in coded buffer pixels.
    crop: [f32; 4],
}

impl Uniforms {
    #[inline]
    const fn to_words(&self) -> [u32; 44] {
        [
            self.viewport[0].to_bits(), self.viewport[1].to_bits(), self.viewport[2].to_bits(), self.viewport[3].to_bits(),
            self.node[0].to_bits(), self.node[1].to_bits(), self.node[2].to_bits(), self.node[3].to_bits(),
            self.image[0].to_bits(), self.image[1].to_bits(), self.image[2].to_bits(), self.image[3].to_bits(),
            self.radii[0].to_bits(), self.radii[1].to_bits(), self.radii[2].to_bits(), self.radii[3].to_bits(),
            self.clip[0].to_bits(), self.clip[1].to_bits(), self.clip[2].to_bits(), self.clip[3].to_bits(),
            self.fade[0], self.fade[1], self.fade[2], self.fade[3],
            self.color[0].to_bits(), self.color[1].to_bits(), self.color[2].to_bits(), self.color[3].to_bits(),
            self.sampling[0].to_bits(), self.sampling[1].to_bits(), self.sampling[2].to_bits(), self.sampling[3].to_bits(),
            self.orient[0].to_bits(), self.orient[1].to_bits(), self.orient[2].to_bits(), self.orient[3].to_bits(),
            self.hdr[0].to_bits(), self.hdr[1].to_bits(), self.hdr[2].to_bits(), self.hdr[3].to_bits(),
            self.crop[0].to_bits(), self.crop[1].to_bits(), self.crop[2].to_bits(), self.crop[3].to_bits(),
        ]
    }
}

const _: () = {
    assert!(std::mem::size_of::<Uniforms>() == 176);
    assert!(std::mem::offset_of!(Uniforms, viewport) == 0);
    assert!(std::mem::offset_of!(Uniforms, node) == 16);
    assert!(std::mem::offset_of!(Uniforms, image) == 32);
    assert!(std::mem::offset_of!(Uniforms, radii) == 48);
    assert!(std::mem::offset_of!(Uniforms, clip) == 64);
    assert!(std::mem::offset_of!(Uniforms, fade) == 80);
    assert!(std::mem::offset_of!(Uniforms, color) == 96);
    assert!(std::mem::offset_of!(Uniforms, sampling) == 112);
    assert!(std::mem::offset_of!(Uniforms, orient) == 128);
    assert!(std::mem::offset_of!(Uniforms, hdr) == 144);
    assert!(std::mem::offset_of!(Uniforms, crop) == 160);
};

pub(super) const UNIFORM_BYTES: usize = std::mem::size_of::<Uniforms>();

/// Whether `rect` (`[x, y, w, h]`), intersected with `clip` (`[x0, y0, x1, y1]`) and `viewport`
/// (`[vx, vy, vw, vh]`), covers a non-empty area (`width > 0` and `height > 0`).
#[inline]
pub(super) fn surface_draw_visible(rect: [f32; 4], clip: [f32; 4], viewport: [f32; 4]) -> bool {
    if !rect.iter().all(|v| v.is_finite())
        || !clip.iter().all(|v| v.is_finite())
        || !viewport.iter().all(|v| v.is_finite())
        || rect[2] <= 0.0
        || rect[3] <= 0.0
        || viewport[2] <= 0.0
        || viewport[3] <= 0.0
    {
        return false;
    }
    let x0 = rect[0].max(clip[0]).max(viewport[0]);
    let y0 = rect[1].max(clip[1]).max(viewport[1]);
    let x1 = (rect[0] + rect[2]).min(clip[2]).min(viewport[0] + viewport[2]);
    let y1 = (rect[1] + rect[3]).min(clip[3]).min(viewport[1] + viewport[3]);
    x1 > x0 && y1 > y0
}

pub(super) fn color_uniform(
    format: Format,
    color: ColorInfo,
    srgb_blend: bool,
    opacity: f32,
) -> [f32; 4] {
    let invert = if opacity.is_sign_negative() {
        SURFACE_FLAG_INVERT as f32
    } else {
        0.0
    };
    [
        match format {
            Format::Bgra | Format::Rgbx | Format::Bgrx | Format::Rgba16Float => 0.0,
            Format::Nv12Video => 1.0,
            Format::Nv12Full => 2.0,
            Format::P010Video => 3.0,
            Format::P010Full => 4.0,
        },
        match color.matrix {
            Matrix::Bt601 => 0.0,
            Matrix::Bt709 => 1.0,
            Matrix::Bt2020 => 4.0,
        } + match color.gamut {
            ColorGamut::DisplayP3 => 2.0,
            ColorGamut::Bt2020 => 8.0,
            _ => 0.0,
        } + invert,
        match (srgb_blend, color.transfer) {
            (false, Transfer::Srgb) => 0.0,
            (false, Transfer::Bt709) => 1.0,
            (true, Transfer::Srgb) => 2.0,
            (true, Transfer::Bt709) => 3.0,
            (false, Transfer::Linear) => 4.0,
            (true, Transfer::Linear) => 5.0,
            (false, Transfer::Pq) => 6.0,
            (true, Transfer::Pq) => 7.0,
            (false, Transfer::Hlg) => 8.0,
            (true, Transfer::Hlg) => 9.0,
        },
        opacity.abs(),
    ]
}

/// Tracks the uniform bytes last uploaded to `Prepared::uniform` alongside the
/// `Staging::lost()` counter at upload time so identical frames skip redundant GPU writes
/// while staying coherent with `SurfaceRenderer::target` viewport updates and dropped staging
/// encoders.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct UniformCache {
    bytes: [u8; UNIFORM_BYTES],
    dirty: bool,
    staging_lost: u64,
}

impl UniformCache {
    pub(super) const fn initialized(bytes: [u8; UNIFORM_BYTES], staging_lost: u64) -> Self {
        Self { bytes, dirty: false, staging_lost }
    }

    pub(super) fn invalidate(&mut self) {
        self.dirty = true;
    }

    /// Returns `true` when `next` must be written to the GPU uniform buffer.
    pub(super) fn update_full(&mut self, next: [u8; UNIFORM_BYTES], staging_lost: u64) -> bool {
        if !self.dirty && self.bytes == next && self.staging_lost == staging_lost {
            return false;
        }
        self.bytes = next;
        self.dirty = false;
        self.staging_lost = staging_lost;
        true
    }

    /// Updates the leading 16-byte `viewport` slice written by `SurfaceRenderer::target`,
    /// returning `true` when those bytes must be uploaded. When `staging_lost` grew since the
    /// last full upload, keeps the prior `staging_lost` so the next `update_full` still resends
    /// bytes `16..UNIFORM_BYTES`.
    pub(super) fn update_viewport(&mut self, viewport: [u8; 16], staging_lost: u64) -> bool {
        if !self.dirty && self.staging_lost == staging_lost && self.bytes[..16] == viewport {
            return false;
        }
        self.bytes[..16].copy_from_slice(&viewport);
        true
    }
}

/// Bind groups a draw keeps for textures it may show again (a video decoder's ring).
const KEPT_BINDS: usize = 8;

fn create_uniform_buffer(device: &rune_gpu::Device, contents: &[u8]) -> rune_staging::OwnedBuffer {
    rune_staging::OwnedBuffer::from(device.create_buffer_init(&rune_gpu::util::BufferInitDescriptor {
        label: Some("video node"),
        contents,
        usage: rune_gpu::BufferUsages::UNIFORM | rune_gpu::BufferUsages::COPY_DST,
    }))
}

const UNENCODED_EPOCH: u64 = u64::MAX;

/// Returns `true` when `u` qualifies for the lean SDR NV12 1-tap passthrough shader
/// (`video_sdr_nv12.wgsl`), producing pixel-identical output to `video.wgsl::fs`.
#[inline]
fn sdr_nv12_fast_path_eligible(u: &Uniforms, filter: ImageFilter) -> bool {
    if filter != ImageFilter::Linear {
        return false;
    }
    let fmt = (u.color[0].max(0.0) + 0.5) as u32;
    if fmt != 1 && fmt != 2 {
        return false;
    }
    let color_flags = (u.color[1].max(0.0) + 0.5) as u32;
    let mode = (u.color[2].max(0.0) + 0.5) as u32;
    // Require `passthrough_ok` (`srgb_blend && Transfer::Srgb && ColorGamut::Srgb`) and no invert.
    if mode != 2 || (color_flags & (2 | 8 | 64)) != 0 {
        return false;
    }
    // Non-exact bilinear sampling, no horizontal mirror, identity orientation.
    if u.sampling[0] > 0.5 || u.sampling[3] > 0.5 || u.orient != [1.0, 0.0, 0.0, 1.0] {
        return false;
    }
    // 1-tap hardware bilinear only (shrink ratio <= 1.5x per axis, rejecting NaN).
    let w = u.image[2];
    let h = u.image[3];
    if !(w > 0.0 && h > 0.0) || !(u.sampling[1] / w <= 1.5 && u.sampling[2] / h <= 1.5) {
        return false;
    }
    // No edge fade, fade offsets, or rounded clip mask.
    if u.fade != [0; 4] {
        return false;
    }
    // Standard circular or sharp corners only (no continuous `atan2` corners or NaN).
    u.radii.iter().all(|&r| r >= 0.0)
}

#[inline]
const fn should_replace_uniform(encoded_epoch: u64, submit_epoch: u64, uniform_changed: bool) -> bool {
    encoded_epoch == submit_epoch && uniform_changed
}

fn write_uniform(
    staging: Option<&rune_staging::Staging>,
    queue: &rune_gpu::Queue,
    buffer: &rune_gpu::Buffer,
    data: &[u8],
    #[cfg(test)] writes: &std::sync::atomic::AtomicUsize,
) {
    #[cfg(test)]
    writes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    match staging {
        Some(s) => s.write_buffer(buffer, 0, data),
        None => queue.write_buffer(buffer, 0, data),
    }
}

impl SurfaceRenderer {
    #[inline]
    fn current_submit_epoch(&self) -> u64 {
        self.staging.as_deref().map_or(0, |e| e.damage.submit_epoch())
    }

    #[inline]
    fn bind_and_draw(&self, pass: &mut rune_gpu::RenderPass<'_>, index: usize) {
        let p = &self.draws[index];
        let epoch = self.current_submit_epoch();
        p.drawn.store(true, std::sync::atomic::Ordering::Relaxed);
        let binding = p.binding.lock().unwrap_or_else(|e| e.into_inner());
        p.uniform_encoded_epoch.store(epoch, std::sync::atomic::Ordering::Relaxed);
        pass.set_bind_group(0, &binding.bind, &[]);
        drop(binding);
        self.record_sampled_surface(index);
        pass.draw(0..4, 0..1);
    }

    pub fn prepare(
        &mut self,
        device: &rune_gpu::Device,
        queue: &rune_gpu::Queue,
        draws: &[SurfaceDraw],
        viewport: (u32, u32),
    ) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            *self.queries_used.get_mut() = false;
            // Release an unsubmitted preparation before acquiring its replacement. Submitted
            // slots stay leased by their completion callbacks, including the deferred resolve.
            self.queries = None;
            // GPU times only for a surface requesting them (`set_observer`): resolving them costs a submission a frame.
            if draws.iter().any(|d| d.surface.wants_gpu_timestamps()) {
                self.queries = self.timing_pool.as_ref().and_then(TimingPool::take);
            }
        }
        if !draws.is_empty() {
            self.ensure_format(device, self.target_format);
        }
        let effective_headroom =
            hdr::effective_headroom(self.target_format, self.srgb_blend, self.edr_headroom);
        let use_live_keys = draws.len() > super::LIVE_KEY_SET_THRESHOLD;
        let (staging_lost, submit_epoch, mut tracked) = {
            let extras = self.staging.get_or_insert_with(Default::default);
            let live_keys = if use_live_keys {
                extras.live_keys.clear();
                extras.live_keys.extend(draws.iter().map(|d| d.surface.key()));
                Some(&extras.live_keys)
            } else {
                None
            };
            self.importer.prepare_retain(draws, live_keys);
            let importer = &self.importer;
            extras.byte_rings.retain(|key| {
                super::key_in_draws(draws, live_keys, key) || importer.has_cached_key(key)
            });
            // Keep uniforms/bindings on unchanged frames. The source is latched here, after scene build.
            let staging_lost = extras.staging.as_ref().map_or(0, rune_staging::Staging::lost);
            (staging_lost, extras.damage.submit_epoch(), extras.damage.take_scratch(draws.len()))
        };
        let mut slot_index_built = false;
        let mut count = 0;
        for (draw_idx, d) in draws.iter().enumerate() {
            let Some((frame, mirrored, revision, byte_delta)) = d.surface.latest_draw_snapshot()
            else {
                let key = d.surface.key();
                self.importer.remove_for_draw(key);
                self.staging
                    .as_deref_mut()
                    .expect("initialized")
                    .byte_rings
                    .remove(key);
                continue;
            };
            if d.rect[2] <= 0.0 || d.rect[3] <= 0.0 {
                continue;
            }
            let key = d.surface.key();
            let imported = {
                let ex = self.staging.as_deref_mut().expect("initialized");
                self.importer.import_for_draw_with_pool(
                    queue,
                    ex.staging.as_ref(),
                    &mut ex.byte_rings,
                    &d.surface,
                    frame,
                    revision,
                    byte_delta.as_ref(),
                )
            };
            let Ok(Some((imported, imported_revision, retired_tex))) = imported else {
                continue;
            };
            if let Some(retired) = &retired_tex {
                for p in &mut self.draws {
                    p.binding.get_mut().unwrap_or_else(|e| e.into_inner()).binds.retain(|(tex, _, _)| &tex[0] != retired);
                }
            }
            let f = &imported.frame;
            let display = f.meta.display;
            let upright = display.display_size();
            let crop = display.crop();
            let image = super::super::place::image_rect(d.rect, upright, d.fit, d.place);
            let filter = d.filter;
            let sampler = match filter { ImageFilter::Linear => &self.sampler, ImageFilter::Nearest => &self.sampler_nearest };
            let exact = display.sample_aspect().is_square()
                && (image[2] - upright[0] as f32).abs() < 0.001
                && (image[3] - upright[1] as f32).abs() < 0.001
                && (image[0] - image[0].round()).abs() < 0.001
                && (image[1] - image[1].round()).abs() < 0.001;
            // Under Nearest, zero source dimensions keep `video.wgsl`'s tap count at 1x1 so
            // downscaling also point-samples once at mip level 0 instead of averaging taps.
            let sampling_dims = match filter {
                ImageFilter::Linear => [crop.width as f32, crop.height as f32],
                ImageFilter::Nearest => [0.0, 0.0],
            };
            let u = Uniforms {
                viewport: [viewport.0 as f32, viewport.1 as f32, 0.0, 0.0],
                node: d.rect,
                image,
                radii: d.radii,
                clip: d.clip,
                fade: d.fade,
                color: color_uniform(f.format, f.color, self.srgb_blend, d.opacity),
                sampling: [
                    if exact { 1.0 } else { 0.0 },
                    sampling_dims[0],
                    sampling_dims[1],
                    if mirrored { 1.0 } else { 0.0 },
                ],
                orient: f.orient.0.map(f32::from),
                hdr: hdr::hdr_uniform(f.color.transfer, f.hdr_peak_nits, effective_headroom),
                crop: display.crop_pixel_rect(),
            };
            let sdr_nv12_fast = sdr_nv12_fast_path_eligible(&u, filter);
            let uniform_bytes: [u8; UNIFORM_BYTES] = bytemuck::cast(u.to_words());
            // The same draw with a new picture keeps its uniform buffer, and its bind group too
            // when the picture is in textures it bound before with the same filter.
            let matched = self.staging.as_deref_mut().expect("initialized").slot_index.match_slot(
                &mut slot_index_built,
                &self.draws,
                count,
                (key, Arc::as_ptr(&imported).addr()),
                |p| (p.surface.key(), Arc::as_ptr(&p.imported).addr()),
            );
            if let Some(rel) = matched {
                if rel > 0 {
                    self.draws.swap(count, count + rel);
                    if slot_index_built {
                        self.staging.as_deref_mut().expect("initialized").slot_index.on_swap(count, count + rel);
                    }
                }
                let p = &mut self.draws[count];
                *p.drawn.get_mut() = false;
                #[cfg(any(target_os = "macos", target_os = "ios"))]
                { *p.wait_encoded.get_mut() = false; }
                let binding = p.binding.get_mut().unwrap_or_else(|e| e.into_inner());
                let uniform_changed = binding.uniform_cache.update_full(uniform_bytes, staging_lost);
                if should_replace_uniform(*p.uniform_encoded_epoch.get_mut(), submit_epoch, uniform_changed) {
                    binding.uniform = create_uniform_buffer(device, &uniform_bytes);
                    binding.bind = bind_group(device, &self.layout, sampler, &binding.uniform, &imported.textures);
                    binding.binds.clear();
                    *p.uniform_encoded_epoch.get_mut() = UNENCODED_EPOCH;
                } else {
                    if uniform_changed {
                        let staging_ref = self.staging.as_deref().and_then(|e| e.staging.as_ref());
                        write_uniform(
                            staging_ref, queue, &binding.uniform, &uniform_bytes,
                            #[cfg(test)] &self.uniform_writes,
                        );
                    }
                    let prev_filter = p.filter;
                    let textures_changed = !Arc::ptr_eq(&p.imported, &imported) && p.imported.textures != imported.textures;
                    if prev_filter != filter || textures_changed {
                        let same_stream = p.imported.frame.size == imported.frame.size
                            && p.imported.frame.format == imported.frame.format
                            && std::mem::discriminant(&p.imported.frame.source) == std::mem::discriminant(&imported.frame.source);
                        if !same_stream { binding.binds.clear(); }
                        let next_bind = if same_stream && imported.reusable {
                            binding.binds
                                .iter()
                                .position(|(t, flt, _)| *flt == filter && *t == imported.textures)
                                .and_then(|i| binding.binds.remove(i))
                                .map(|entry| entry.2)
                                .unwrap_or_else(|| bind_group(device, &self.layout, sampler, &binding.uniform, &imported.textures))
                        } else {
                            bind_group(device, &self.layout, sampler, &binding.uniform, &imported.textures)
                        };
                        let prev_exported = self.staging.as_deref().is_some_and(|e| e.byte_rings.is_exported(key, &p.imported.textures[0]));
                        let old = std::mem::replace(&mut binding.bind, next_bind);
                        if same_stream && p.imported.reusable && !prev_exported {
                            binding.binds.push_back((p.imported.textures.clone(), prev_filter, old));
                            if binding.binds.len() > KEPT_BINDS { binding.binds.pop_front(); }
                        }
                    }
                }
                if p.surface.key() != d.surface.key() { p.surface_id = d.surface.id(); }
                p.imported = imported;
                p.before = d.before_instance;
                p.surface = d.surface.clone();
                p.filter = filter;
            } else {
                let uniform = create_uniform_buffer(device, &uniform_bytes);
                let bind = bind_group(device, &self.layout, sampler, &uniform, &imported.textures);
                let p = Prepared {
                    drawn: std::sync::atomic::AtomicBool::new(false),
                    #[cfg(any(target_os = "macos", target_os = "ios"))]
                    wait_encoded: std::sync::atomic::AtomicBool::new(false),
                    before: d.before_instance,
                    binding: std::sync::Mutex::new(PreparedBinding {
                        bind,
                        uniform,
                        uniform_cache: UniformCache::initialized(uniform_bytes, staging_lost),
                        binds: std::collections::VecDeque::new(),
                    }),
                    imported,
                    surface: d.surface.clone(),
                    surface_id: d.surface.id(),
                    rect: d.rect,
                    clip: d.clip,
                    visible: std::sync::atomic::AtomicBool::new(false),
                    filter,
                    uniform_encoded_epoch: std::sync::atomic::AtomicU64::new(UNENCODED_EPOCH),
                    punch: false,
                    isolated: std::sync::atomic::AtomicBool::new(false),
                    sdr_nv12_fast,
                };
                let last = self.draws.len();
                let keep_displaced = count < last && super::key_in_draws(
                    &draws[draw_idx + 1..],
                    self.staging.as_deref().filter(|_| use_live_keys).map(|e| &e.live_keys),
                    self.draws[count].surface.key(),
                );
                insert_draw_slot(&mut self.draws, count, p, keep_displaced);
                if slot_index_built {
                    self.staging.as_deref_mut().expect("initialized").slot_index.on_insert(count, last, keep_displaced);
                }
            }
            let punch = self.punch_for(self.target_format).is_some() && self.punched.contains(&key);
            let p = &mut self.draws[count];
            p.punch = punch;
            p.sdr_nv12_fast = sdr_nv12_fast;
            *p.isolated.get_mut() = false;
            p.rect = d.rect;
            p.clip = d.clip;
            *p.visible.get_mut() = surface_draw_visible(
                d.rect,
                d.clip,
                [0.0, 0.0, viewport.0 as f32, viewport.1 as f32],
            );
            let effective_delta = (imported_revision == revision)
                .then_some(byte_delta)
                .flatten();
            tracked.push(TrackedSurfaceDraw::from_prepared(
                key,
                count,
                d,
                &p.imported.frame,
                imported_revision,
                mirrored,
                punch,
                image,
                exact,
                viewport,
                effective_delta,
            ));
            count += 1;
        }
        self.draws.truncate(count);
        #[cfg(not(target_arch = "wasm32"))]
        for (key, err) in self
            .importer
            .finish_prepare(Some(queue), Some(&self.completion))
        {
            if let Some(d) = draws.iter().find(|d| d.surface.key() == key) {
                d.surface.set_error(Some(err));
            }
            self.importer.remove_for_draw(key);
            if let Some(ex) = self.staging.as_deref_mut() {
                ex.byte_rings.remove(key);
            }
            self.draws.retain(|p| p.surface.key() != key);
            tracked.retain(|t| t.key != key);
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.draws.is_empty() && !self.importer.has_pending_submit() {
            self.completion.retire_when_idle();
        }
        let should_trim = {
            let ex = self.staging.get_or_insert_with(Default::default);
            let quiet = ex
                .damage
                .update(tracked, self.srgb_blend, effective_headroom, viewport);
            if quiet && !self.draws.is_empty() {
                ex.quiet_prepares = ex.quiet_prepares.saturating_add(1);
                ex.quiet_prepares == 180
            } else {
                ex.quiet_prepares = 0;
                false
            }
        };
        if should_trim {
            self.trim_unused();
        }
    }

    /// Encodes producer acquire-fence waits onto `encoder` ahead of the first pass sampling any
    /// prepared or direct-imported frame (Rune's native Metal backend on macOS; idempotent per
    /// frame, no-op when no fence is attached or on queue-wait backends).
    pub fn encode_waits(&self, encoder: &mut rune_gpu::CommandEncoder) {
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        {
            let mut seen: Vec<usize> = Vec::new();
            for p in &self.draws {
                if p.wait_encoded.load(std::sync::atomic::Ordering::Relaxed) {
                    continue;
                }
                let ptr = Arc::as_ptr(&p.imported.frame).addr();
                if seen.contains(&ptr) {
                    p.wait_encoded
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    continue;
                }
                if let Source::PixelBuffer(b) = &p.imported.frame.source
                    && b.encode_native_wait(encoder)
                {
                    p.wait_encoded
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    seen.push(ptr);
                }
            }
        }
        self.importer.encode_waits(encoder);
    }

    pub fn len(&self) -> usize {
        self.draws.len()
    }
    pub fn is_empty(&self) -> bool {
        self.draws.is_empty()
    }
    #[doc(hidden)]
    pub fn draws_nothing(&self) -> bool {
        self.draws.is_empty() && !self.importer.has_pending_submit()
    }

    /// Include this in the containing render pass for hardware GPU timing.
    /// Submit that encoder through [`Self::submit`] before the next [`Self::prepare`].
    /// Plain `Queue::submit` does not retain the timing slot and may let it be reused
    /// while the recorded pass is still in flight.
    pub fn timestamp_writes(&self) -> Option<rune_gpu::RenderPassTimestampWrites<'_>> {
        #[cfg(target_arch = "wasm32")]
        {
            None
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if self.draws.is_empty() {
                return None;
            }
            self.queries.as_ref().map(|slot| {
                self.queries_used
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                rune_gpu::RenderPassTimestampWrites {
                    query_set: &slot.pool.queries,
                    beginning_of_pass_write_index: Some(slot.start),
                    end_of_pass_write_index: Some(slot.start + 1),
                }
            })
        }
    }

    #[cfg(target_os = "windows")]
    #[doc(hidden)]
    /// Whether the last frame drew surface `key` inside an isolated layer, where a punch
    /// can't reach the window; None when it didn't draw it.
    pub fn drew_isolated(&self, key: usize) -> Option<bool> {
        self.draws
            .iter()
            .find(|d| d.surface.key() == key)
            .map(|d| d.isolated.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Draws `index` in the window's own pass: punched out when asked, else as any other.
    #[doc(hidden)]
    pub fn draw_main(
        &self,
        pass: &mut rune_gpu::RenderPass<'_>,
        index: usize,
        format: rune_gpu::TextureFormat,
        blend: Blend,
    ) {
        match (self.punch_for(format), self.draws[index].punch && format == self.target_format) {
            (Some(punch), true) => {
                pass.set_pipeline(punch);
                self.bind_and_draw(pass, index);
            }
            _ => self.draw_blended(pass, index, format, blend),
        }
    }

    /// Draws `index` inside an isolated layer.
    #[doc(hidden)]
    pub fn draw_isolated(
        &self,
        pass: &mut rune_gpu::RenderPass<'_>,
        index: usize,
        format: rune_gpu::TextureFormat,
        blend: Blend,
    ) {
        self.draws[index]
            .isolated
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.draw_blended(pass, index, format, blend);
    }

    pub fn before_instance(&self, index: usize) -> u32 {
        self.draws[index].before
    }
    /// Reproject one draw into a bounded layer without moving its screen-space clip or UVs.
    #[doc(hidden)]
    pub fn target(&self, queue: &rune_gpu::Queue, index: usize, bounds: [f32; 4]) {
        let viewport: [u8; 16] = bytemuck::cast([bounds[2], bounds[3], bounds[0], bounds[1]]);
        let staging_ref = self.staging_handle();
        let staging_lost = staging_ref.map_or(0, rune_staging::Staging::lost);
        let p = &self.draws[index];
        p.visible.store(
            surface_draw_visible(p.rect, p.clip, bounds),
            std::sync::atomic::Ordering::Relaxed,
        );
        let submit_epoch = self.current_submit_epoch();
        let mut retired = None;
        {
            let mut guard = p.binding.lock().unwrap_or_else(|e| e.into_inner());
            let binding = &mut *guard;
            if binding.uniform_cache.update_viewport(viewport, staging_lost) {
                let encoded = p.uniform_encoded_epoch.load(std::sync::atomic::Ordering::Relaxed);
                if encoded == submit_epoch {
                    let device = self.importer.device();
                    let next_uniform = create_uniform_buffer(device, &binding.uniform_cache.bytes);
                    let sampler = match p.filter { ImageFilter::Linear => &self.sampler, ImageFilter::Nearest => &self.sampler_nearest };
                    let next_bind = bind_group(device, &self.layout, sampler, &next_uniform, &p.imported.textures);
                    retired = Some((
                        std::mem::replace(&mut binding.uniform, next_uniform),
                        std::mem::replace(&mut binding.bind, next_bind),
                        std::mem::take(&mut binding.binds),
                    ));
                    binding.uniform_cache.dirty = false;
                    binding.uniform_cache.staging_lost = staging_lost;
                    p.uniform_encoded_epoch.store(UNENCODED_EPOCH, std::sync::atomic::Ordering::Relaxed);
                } else {
                    write_uniform(
                        staging_ref, queue, &binding.uniform, &viewport,
                        #[cfg(test)] &self.uniform_writes,
                    );
                }
            }
        }
        drop(retired);
    }
    pub fn draw(&self, pass: &mut rune_gpu::RenderPass<'_>, index: usize) {
        self.draw_format(pass, index, self.target_format);
    }
    #[doc(hidden)]
    pub fn draw_format(
        &self,
        pass: &mut rune_gpu::RenderPass<'_>,
        index: usize,
        format: rune_gpu::TextureFormat,
    ) {
        self.draw_blended(pass, index, format, Blend::SourceOver);
    }
    #[doc(hidden)]
    pub fn draw_blended(
        &self,
        pass: &mut rune_gpu::RenderPass<'_>,
        index: usize,
        format: rune_gpu::TextureFormat,
        blend: Blend,
    ) {
        pass.set_pipeline(if blend == Blend::PlusLighter {
            let (f, pipeline) = self.additive.as_ref().expect("prepared dissolve surface");
            assert_eq!(*f, format);
            pipeline
        } else if self.draws[index].sdr_nv12_fast
            && let Some(fast) = self.fast_pipeline_for(format)
        {
            fast
        } else if format == self.format {
            &self.pipeline
        } else {
            &self
                .extra
                .iter()
                .find(|(f, _)| *f == format)
                .expect("SurfaceRenderer::add_format first")
                .1
        });
        self.bind_and_draw(pass, index);
    }
}

fn bind_group(
    device: &rune_gpu::Device,
    layout: &rune_gpu::BindGroupLayout,
    sampler: &rune_gpu::Sampler,
    uniform: &rune_gpu::Buffer,
    textures: &[rune_gpu::Texture; 2],
) -> rune_gpu::BindGroup {
    let views = textures
        .each_ref()
        .map(|t| t.create_view(&Default::default()));
    device.create_bind_group(&rune_gpu::BindGroupDescriptor {
        label: Some("video frame"),
        layout,
        entries: &[
            rune_gpu::BindGroupEntry {
                binding: 0,
                resource: uniform.as_entire_binding(),
            },
            rune_gpu::BindGroupEntry {
                binding: 1,
                resource: rune_gpu::BindingResource::TextureView(&views[0]),
            },
            rune_gpu::BindGroupEntry {
                binding: 2,
                resource: rune_gpu::BindingResource::TextureView(&views[1]),
            },
            rune_gpu::BindGroupEntry {
                binding: 3,
                resource: rune_gpu::BindingResource::Sampler(sampler),
            },
        ],
    })
}

#[cfg(all(test, feature = "wgsl-compiler", not(target_arch = "wasm32")))]
mod abi_tests {
    use super::Uniforms;

    #[test]
    fn wgsl_video_uniforms_layout_matches_rust() {
        let source = include_str!("../video.wgsl");
        let module = rune_wgsl::parse_and_validate(source).expect("validate video.wgsl");
        let layout = rune_wgsl::struct_layout(&module, "Uniforms")
            .expect("WGSL struct Uniforms not found");
        assert_eq!(layout.size as usize, std::mem::size_of::<Uniforms>());
        let expected: &[(&str, usize)] = &[
            ("viewport", std::mem::offset_of!(Uniforms, viewport)),
            ("node", std::mem::offset_of!(Uniforms, node)),
            ("image", std::mem::offset_of!(Uniforms, image)),
            ("radii", std::mem::offset_of!(Uniforms, radii)),
            ("clip", std::mem::offset_of!(Uniforms, clip)),
            ("fade", std::mem::offset_of!(Uniforms, fade)),
            ("color", std::mem::offset_of!(Uniforms, color)),
            ("sampling", std::mem::offset_of!(Uniforms, sampling)),
            ("orient", std::mem::offset_of!(Uniforms, orient)),
            ("hdr", std::mem::offset_of!(Uniforms, hdr)),
            ("crop", std::mem::offset_of!(Uniforms, crop)),
        ];
        assert_eq!(layout.fields.len(), expected.len());
        for (member, &(field, offset)) in layout.fields.iter().zip(expected) {
            assert_eq!(member.name.as_str(), field, "Uniforms.{field} name");
            assert_eq!(member.offset as usize, offset, "Uniforms.{field} offset");
        }
    }

    #[test]
    fn wgsl_sdr_nv12_uniforms_layout_matches_rust() {
        let source = include_str!("../video_sdr_nv12.wgsl");
        let module = rune_wgsl::parse_and_validate(source).expect("validate video_sdr_nv12.wgsl");
        let layout = rune_wgsl::struct_layout(&module, "Uniforms")
            .expect("WGSL struct Uniforms not found");
        assert_eq!(layout.size as usize, std::mem::size_of::<Uniforms>());
        let expected: &[(&str, usize)] = &[
            ("viewport", std::mem::offset_of!(Uniforms, viewport)),
            ("node", std::mem::offset_of!(Uniforms, node)),
            ("image", std::mem::offset_of!(Uniforms, image)),
            ("radii", std::mem::offset_of!(Uniforms, radii)),
            ("clip", std::mem::offset_of!(Uniforms, clip)),
            ("fade", std::mem::offset_of!(Uniforms, fade)),
            ("color", std::mem::offset_of!(Uniforms, color)),
            ("sampling", std::mem::offset_of!(Uniforms, sampling)),
            ("orient", std::mem::offset_of!(Uniforms, orient)),
            ("hdr", std::mem::offset_of!(Uniforms, hdr)),
            ("crop", std::mem::offset_of!(Uniforms, crop)),
        ];
        assert_eq!(layout.fields.len(), expected.len());
        for (member, &(field, offset)) in layout.fields.iter().zip(expected) {
            assert_eq!(member.name.as_str(), field, "Uniforms.{field} name");
            assert_eq!(member.offset as usize, offset, "Uniforms.{field} offset");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{UNENCODED_EPOCH, should_replace_uniform};

    #[test]
    fn should_replace_uniform_matches_current_submit_epoch_and_change() {
        assert!(!should_replace_uniform(UNENCODED_EPOCH, 0, true));
        assert!(!should_replace_uniform(0, 1, true));
        assert!(!should_replace_uniform(1, 1, false));
        assert!(should_replace_uniform(0, 0, true));
        assert!(should_replace_uniform(1, 1, true));
    }

    #[cfg(not(target_arch = "wasm32"))]
    mod gpu_uniform_lifetime_tests {
        use super::super::super::super::gpu_tests::{Gpu, OFFSCREEN_FORMAT, Offscreen, draw, pixel};
        use super::super::super::super::{ByteFrame, ColorInfo, Format, NativeSurface};
        use super::super::SurfaceRenderer;

        fn make_surface(bgra: [u8; 4]) -> NativeSurface {
            let s = NativeSurface::new();
            let mut plane = Vec::with_capacity(4 * 4 * 4);
            for _ in 0..16 {
                plane.extend_from_slice(&bgra);
            }
            s.push_bytes(
                ByteFrame {
                    width: 4,
                    height: 4,
                    format: Format::Bgra,
                    color: ColorInfo::default(),
                    planes: [plane, Vec::new()],
                },
                1,
            )
            .unwrap();
            s
        }

        fn encode_one(r: &SurfaceRenderer, enc: &mut rune_gpu::CommandEncoder, target: &Offscreen, idx: usize) {
            let mut pass = enc.begin_render_pass(&rune_gpu::RenderPassDescriptor {
                color_attachments: &[Some(rune_gpu::RenderPassColorAttachment {
                    view: &target.view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: rune_gpu::Operations {
                        load: rune_gpu::LoadOp::Clear(rune_gpu::Color::TRANSPARENT),
                        store: rune_gpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            r.draw(&mut pass, idx);
        }

        fn uniform_handle(r: &SurfaceRenderer, idx: usize) -> rune_gpu::Buffer {
            r.draws[idx].binding.lock().unwrap_or_else(|e| e.into_inner()).uniform.clone_handle()
        }

        #[test]
        fn shifted_reprepare_before_submit_preserves_unsubmitted_uniforms() {
            let Some(gpu) = Gpu::headless_wgpu() else { return };
            let (a, b) = (make_surface([255, 0, 0, 255]), make_surface([0, 255, 0, 255]));
            let mut renderer = SurfaceRenderer::new(&gpu.device, OFFSCREEN_FORMAT);
            let (t1, t2) = (Offscreen::new(&gpu.device, 16, 16), Offscreen::new(&gpu.device, 16, 16));
            let mut enc = gpu.device.create_command_encoder(&Default::default());

            renderer.prepare(
                &gpu.device, &gpu.queue,
                &[draw(&a, [0.0, 8.0, 8.0, 8.0]), draw(&b, [0.0, 0.0, 8.0, 8.0])],
                (16, 16),
            );
            let b_buf_first = uniform_handle(&renderer, 1);
            encode_one(&renderer, &mut enc, &t1, 1);

            renderer.prepare(&gpu.device, &gpu.queue, &[draw(&b, [8.0, 0.0, 8.0, 8.0])], (16, 16));
            assert_ne!(uniform_handle(&renderer, 0), b_buf_first);
            assert_eq!(renderer.uniform_writes(), 0);
            encode_one(&renderer, &mut enc, &t2, 0);

            t1.copy(&mut enc);
            t2.copy(&mut enc);
            renderer.submit(&gpu.queue, enc);
            let (p1, p2) = (t1.read(&gpu.device), t2.read(&gpu.device));
            assert_eq!(pixel(&p1, 16, 2, 2), [0, 255, 0, 255]);
            assert_eq!(pixel(&p1, 16, 10, 2), [0, 0, 0, 0]);
            assert_eq!(pixel(&p2, 16, 2, 2), [0, 0, 0, 0]);
            assert_eq!(pixel(&p2, 16, 10, 2), [0, 255, 0, 255]);

            // Post-submit shifts (0 -> 1 and 1 -> 0) reuse B's buffer in place.
            let b_buf_committed = uniform_handle(&renderer, 0);
            renderer.prepare(
                &gpu.device, &gpu.queue,
                &[draw(&a, [0.0, 8.0, 8.0, 8.0]), draw(&b, [8.0, 8.0, 8.0, 8.0])],
                (16, 16),
            );
            assert_eq!(uniform_handle(&renderer, 1), b_buf_committed);
            assert_eq!(renderer.uniform_writes(), 1);

            renderer.note_frame_submitted();
            renderer.prepare(&gpu.device, &gpu.queue, &[draw(&b, [0.0, 0.0, 8.0, 8.0])], (16, 16));
            assert_eq!(uniform_handle(&renderer, 0), b_buf_committed);
            assert_eq!(renderer.uniform_writes(), 2);
        }

        #[test]
        fn redraw_after_submit_without_reprepare_guards_next_reprepare() {
            let Some(gpu) = Gpu::headless_wgpu() else { return };
            let (a, b) = (make_surface([255, 0, 0, 255]), make_surface([0, 255, 0, 255]));
            let mut renderer = SurfaceRenderer::new(&gpu.device, OFFSCREEN_FORMAT);
            let t1 = Offscreen::new(&gpu.device, 16, 16);
            let t2 = Offscreen::new(&gpu.device, 16, 16);
            let t3 = Offscreen::new(&gpu.device, 16, 16);

            renderer.prepare(
                &gpu.device, &gpu.queue,
                &[draw(&a, [0.0, 8.0, 8.0, 8.0]), draw(&b, [0.0, 0.0, 8.0, 8.0])],
                (16, 16),
            );
            let mut enc1 = gpu.device.create_command_encoder(&Default::default());
            encode_one(&renderer, &mut enc1, &t1, 1);
            renderer.submit(&gpu.queue, enc1);

            // Draw B a second time without another prepare; committed_flag is still true, yet
            // the new unsubmitted draw must not be overwritten by the upcoming prepare([B]).
            let mut enc2 = gpu.device.create_command_encoder(&Default::default());
            let b_buf_before = uniform_handle(&renderer, 1);
            encode_one(&renderer, &mut enc2, &t2, 1);

            renderer.prepare(&gpu.device, &gpu.queue, &[draw(&b, [8.0, 0.0, 8.0, 8.0])], (16, 16));
            assert_ne!(uniform_handle(&renderer, 0), b_buf_before);
            assert_eq!(renderer.uniform_writes(), 0);
            encode_one(&renderer, &mut enc2, &t3, 0);

            t2.copy(&mut enc2);
            t3.copy(&mut enc2);
            renderer.submit(&gpu.queue, enc2);
            let (p2, p3) = (t2.read(&gpu.device), t3.read(&gpu.device));
            assert_eq!(pixel(&p2, 16, 2, 2), [0, 255, 0, 255]);
            assert_eq!(pixel(&p2, 16, 10, 2), [0, 0, 0, 0]);
            assert_eq!(pixel(&p3, 16, 2, 2), [0, 0, 0, 0]);
            assert_eq!(pixel(&p3, 16, 10, 2), [0, 255, 0, 255]);
        }

        #[test]
        fn target_viewport_change_before_submit_allocates_fresh_uniform_buffer() {
            let Some(gpu) = Gpu::headless_wgpu() else { return };
            let (a, b) = (make_surface([255, 0, 0, 255]), make_surface([0, 255, 0, 255]));
            let mut renderer = SurfaceRenderer::new(&gpu.device, OFFSCREEN_FORMAT);
            let (t1, t2) = (Offscreen::new(&gpu.device, 16, 16), Offscreen::new(&gpu.device, 16, 16));
            let mut enc = gpu.device.create_command_encoder(&Default::default());

            renderer.prepare(
                &gpu.device, &gpu.queue,
                &[draw(&a, [0.0, 8.0, 8.0, 8.0]), draw(&b, [8.0, 0.0, 8.0, 8.0])],
                (16, 16),
            );
            let b_buf_first = uniform_handle(&renderer, 1);
            encode_one(&renderer, &mut enc, &t1, 1);

            // Identical uniforms keep the encoded buffer; shifting viewport via target() replaces it.
            renderer.prepare(&gpu.device, &gpu.queue, &[draw(&b, [8.0, 0.0, 8.0, 8.0])], (16, 16));
            assert_eq!(uniform_handle(&renderer, 0), b_buf_first);
            renderer.target(&gpu.queue, 0, [8.0, 0.0, 16.0, 16.0]);
            assert_ne!(uniform_handle(&renderer, 0), b_buf_first);
            assert_eq!(renderer.uniform_writes(), 0);
            encode_one(&renderer, &mut enc, &t2, 0);

            t1.copy(&mut enc);
            t2.copy(&mut enc);
            renderer.submit(&gpu.queue, enc);
            let (p1, p2) = (t1.read(&gpu.device), t2.read(&gpu.device));
            assert_eq!(pixel(&p1, 16, 10, 2), [0, 255, 0, 255]);
            assert_eq!(pixel(&p1, 16, 2, 2), [0, 0, 0, 0]);
            assert_eq!(pixel(&p2, 16, 2, 2), [0, 255, 0, 255]);
            assert_eq!(pixel(&p2, 16, 10, 2), [0, 0, 0, 0]);
        }

        #[test]
        fn sdr_nv12_fast_path_eligibility_gates_all_fallbacks() {
            use super::super::{ImageFilter, Uniforms, sdr_nv12_fast_path_eligible};
            let base = Uniforms {
                viewport: [64.0, 64.0, 0.0, 0.0],
                node: [0.0, 0.0, 64.0, 64.0],
                image: [0.0, 0.0, 64.0, 64.0],
                radii: [0.0; 4],
                clip: [0.0, 0.0, 64.0, 64.0],
                fade: [0; 4],
                color: [1.0, 1.0, 2.0, 1.0], // NV12 video, BT.709, srgb_blend+Srgb, opacity 1.0
                sampling: [0.0, 96.0, 96.0, 0.0], // 1.5x shrink ratio (borderline eligible)
                orient: [1.0, 0.0, 0.0, 1.0],
                hdr: [1.0, 1.0, 0.0, 0.0],
                crop: [0.0, 0.0, 96.0, 96.0],
            };
            assert!(sdr_nv12_fast_path_eligible(&base, ImageFilter::Linear));
            let mut full = base;
            full.color[0] = 2.0; // NV12 full
            full.radii = [4.0, 8.0, 2.0, 6.0]; // standard circular corners
            assert!(sdr_nv12_fast_path_eligible(&full, ImageFilter::Linear));
            assert!(!sdr_nv12_fast_path_eligible(&base, ImageFilter::Nearest));

            let mut u = base; u.color[0] = 0.0; // BGRA
            assert!(!sdr_nv12_fast_path_eligible(&u, ImageFilter::Linear));
            u = base; u.color[0] = 3.0; // P010
            assert!(!sdr_nv12_fast_path_eligible(&u, ImageFilter::Linear));
            u = base; u.color[1] = 1.0 + 2.0; // Display P3 gamut
            assert!(!sdr_nv12_fast_path_eligible(&u, ImageFilter::Linear));
            u = base; u.color[1] = 1.0 + 8.0; // BT.2020 gamut
            assert!(!sdr_nv12_fast_path_eligible(&u, ImageFilter::Linear));
            u = base; u.color[1] = 1.0 + 64.0; // Smart Invert
            assert!(!sdr_nv12_fast_path_eligible(&u, ImageFilter::Linear));
            u = base; u.color[2] = 0.0; // linear blend
            assert!(!sdr_nv12_fast_path_eligible(&u, ImageFilter::Linear));
            u = base; u.color[2] = 3.0; // BT.709 transfer
            assert!(!sdr_nv12_fast_path_eligible(&u, ImageFilter::Linear));
            u = base; u.color[2] = 7.0; // PQ transfer
            assert!(!sdr_nv12_fast_path_eligible(&u, ImageFilter::Linear));
            u = base; u.sampling[0] = 1.0; // exact 1:1
            assert!(!sdr_nv12_fast_path_eligible(&u, ImageFilter::Linear));
            u = base; u.sampling[3] = 1.0; // mirror
            assert!(!sdr_nv12_fast_path_eligible(&u, ImageFilter::Linear));
            u = base; u.sampling[1] = 97.0; // > 1.5x shrink
            assert!(!sdr_nv12_fast_path_eligible(&u, ImageFilter::Linear));
            u = base; u.orient = [0.0, -1.0, 1.0, 0.0]; // rotated
            assert!(!sdr_nv12_fast_path_eligible(&u, ImageFilter::Linear));
            u = base; u.fade = [1, 0, 0, 0]; // edge fade
            assert!(!sdr_nv12_fast_path_eligible(&u, ImageFilter::Linear));
            u = base; u.fade = [0, 0, 0, 1]; // rounded clip mask
            assert!(!sdr_nv12_fast_path_eligible(&u, ImageFilter::Linear));
            u = base; u.radii = [0.0, -4.0, 0.0, 0.0]; // continuous corner (atan2)
            assert!(!sdr_nv12_fast_path_eligible(&u, ImageFilter::Linear));
        }

        #[cfg(any(
            all(target_vendor = "apple", any(feature = "metal-backend", feature = "metal-wgsl-compiler")),
            all(not(target_vendor = "apple"), feature = "wgsl-compiler"),
        ))]
        #[test]
        fn sdr_nv12_fast_path_matches_full_video_shader_pixel_for_pixel() {
            use super::super::super::super::{ColorGamut, Matrix, Transfer, synthetic};
            use super::super::SurfaceRenderer;

            let Some(gpu) = Gpu::headless_wgpu() else { return };
            let primary_fmt = rune_gpu::TextureFormat::Bgra8Unorm;
            let secondary_fmt = rune_gpu::TextureFormat::Bgra8UnormSrgb;
            let mut full_renderer = SurfaceRenderer::new(&gpu.device, primary_fmt);
            let mut fast_renderer = SurfaceRenderer::new(&gpu.device, primary_fmt);
            full_renderer.ensure_format(&gpu.device, secondary_fmt);
            fast_renderer.ensure_format(&gpu.device, secondary_fmt);
            assert!(fast_renderer.fast_pipeline.is_some());
            assert!(
                fast_renderer.fast_pipeline_for(secondary_fmt).is_some(),
                "secondary format {secondary_fmt:?} must compile fast_extra pipeline"
            );
            // Disable the fast pipelines on `full_renderer` so it always executes `video.wgsl::fs`.
            full_renderer.fast_pipeline = None;
            full_renderer.fast_extra.clear();

            // (name, target_fmt, src_dims, format, matrix, radii, rect, clip, opacity, cropped)
            let cases = [
                ("nv12_video_bt709_upscale", primary_fmt, (16u32, 16u32), Format::Nv12Video, Matrix::Bt709, [0.0; 4], [0.0, 0.0, 32.0, 32.0], [0.0, 0.0, 32.0, 32.0], 1.0, false),
                ("nv12_full_bt601_mild_downscale_rounded", primary_fmt, (24, 24), Format::Nv12Full, Matrix::Bt601, [4.0, 7.0, 2.0, 5.0], [0.0, 0.0, 16.0, 16.0], [1.0, 1.0, 15.0, 15.0], 0.75, false),
                ("nv12_video_bt2020_crop_clip", primary_fmt, (16, 16), Format::Nv12Video, Matrix::Bt2020, [4.0; 4], [0.0, 0.0, 32.0, 32.0], [3.0, 4.0, 29.0, 28.0], 0.85, true),
                ("nv12_video_fractional_node", primary_fmt, (16, 16), Format::Nv12Video, Matrix::Bt709, [0.0; 4], [0.25, 0.5, 23.5, 22.5], [0.0, 0.0, 32.0, 32.0], 1.0, false),
                ("nv12_video_large_fractional_origin", primary_fmt, (16, 16), Format::Nv12Video, Matrix::Bt709, [0.0; 4], [0.125, 0.375, 4096.25, 4096.75], [0.0, 0.0, 32.0, 32.0], 1.0, false),
                ("nv12_video_secondary_bgra8_unorm_srgb", secondary_fmt, (24, 24), Format::Nv12Video, Matrix::Bt709, [3.0; 4], [0.25, 0.5, 16.0, 16.0], [0.0, 0.0, 32.0, 32.0], 0.9, false),
            ];
            for (name, target_fmt, (src_w, src_h), format, matrix, radii, rect, clip, opacity, cropped) in cases {
                let mut frame = synthetic(src_w, src_h, 3);
                frame.format = format;
                frame.color = ColorInfo {
                    matrix,
                    transfer: Transfer::Srgb,
                    gamut: ColorGamut::Srgb,
                };
                let s = NativeSurface::new();
                if cropped {
                    let vf = crate::frame::VideoFrame::builder_from_bytes(frame, 1)
                        .unwrap()
                        .crop(crate::frame::CropRect::new(2, 2, src_w - 4, src_h - 4))
                        .unwrap()
                        .build();
                    s.push_video_frame(&vf);
                } else {
                    s.push_bytes(frame, 1).unwrap();
                }
                let mut d = draw(&s, rect);
                d.radii = radii;
                d.clip = clip;
                d.opacity = opacity;
                let vp = (32, 32);

                let render_with = |r: &mut SurfaceRenderer| {
                    r.prepare(&gpu.device, &gpu.queue, &[d.clone()], vp);
                    assert!(
                        r.draws[0].sdr_nv12_fast,
                        "case {name} must qualify for sdr_nv12_fast"
                    );
                    let tex = gpu.device.create_texture(&rune_gpu::TextureDescriptor {
                        label: Some("oracle"),
                        size: rune_gpu::Extent3d { width: vp.0, height: vp.1, depth_or_array_layers: 1 },
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: rune_gpu::TextureDimension::D2,
                        format: target_fmt,
                        usage: rune_gpu::TextureUsages::RENDER_ATTACHMENT | rune_gpu::TextureUsages::COPY_SRC,
                        view_formats: &[],
                    });
                    let view = tex.create_view(&Default::default());
                    let bpr = (vp.0 * 4).div_ceil(256) * 256;
                    let readback = gpu.device.create_buffer(&rune_gpu::BufferDescriptor {
                        label: Some("oracle readback"),
                        size: u64::from(bpr * vp.1),
                        usage: rune_gpu::BufferUsages::MAP_READ | rune_gpu::BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    });
                    let mut enc = gpu.device.create_command_encoder(&Default::default());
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
                        if target_fmt == primary_fmt {
                            r.draw(&mut pass, 0);
                        } else {
                            r.draw_format(&mut pass, 0, target_fmt);
                        }
                    }
                    enc.copy_texture_to_buffer(
                        rune_gpu::TexelCopyTextureInfo { texture: &tex, mip_level: 0, origin: rune_gpu::Origin3d::ZERO, aspect: rune_gpu::TextureAspect::All },
                        rune_gpu::TexelCopyBufferInfo {
                            buffer: &readback,
                            layout: rune_gpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(bpr), rows_per_image: Some(vp.1) },
                        },
                        rune_gpu::Extent3d { width: vp.0, height: vp.1, depth_or_array_layers: 1 },
                    );
                    r.submit(&gpu.queue, enc);
                    gpu.device.poll(rune_gpu::PollType::wait_indefinitely()).unwrap();
                    let slice = readback.slice(..);
                    let (tx, rx) = std::sync::mpsc::channel();
                    slice.map_async(rune_gpu::MapMode::Read, move |res| { tx.send(res).ok(); });
                    gpu.device.poll(rune_gpu::PollType::wait_indefinitely()).unwrap();
                    rx.recv().unwrap().unwrap();
                    let mapped = slice.get_mapped_range().unwrap();
                    let mut out = Vec::with_capacity((vp.0 * vp.1 * 4) as usize);
                    for row in 0..vp.1 as usize {
                        let start = row * bpr as usize;
                        out.extend_from_slice(&mapped[start..start + (vp.0 * 4) as usize]);
                    }
                    drop(mapped);
                    readback.unmap();
                    out
                };

                let full_px = render_with(&mut full_renderer);
                let fast_px = render_with(&mut fast_renderer);
                assert_eq!(full_px.len(), fast_px.len());
                for y in 0..vp.1 {
                    for x in 0..vp.0 {
                        let i = ((y * vp.0 + x) * 4) as usize;
                        assert_eq!(
                            &fast_px[i..i + 4],
                            &full_px[i..i + 4],
                            "pixel mismatch in case {name} at ({x}, {y}): fast={:?} full={:?}",
                            &fast_px[i..i + 4],
                            &full_px[i..i + 4],
                        );
                    }
                }
            }
        }
    }
}
