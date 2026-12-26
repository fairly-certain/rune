struct Uniforms {
    viewport: vec4<f32>, node: vec4<f32>, image: vec4<f32>, radii: vec4<f32>,
    clip: vec4<f32>, fade: vec4<u32>, color: vec4<f32>, sampling: vec4<f32>, orient: vec4<f32>,
    // [content_edr, target_edr, src_max_pq, dst_max_pq] (unused in SDR passthrough fast path).
    hdr: vec4<f32>,
    // Clean-aperture crop rectangle [x, y, width, height] in coded buffer pixels.
    crop: vec4<f32>,
};
@group(0) @binding(0) var<uniform> u: Uniforms;
@group(0) @binding(1) var plane0: texture_2d<f32>;
@group(0) @binding(2) var plane1: texture_2d<f32>;
@group(0) @binding(3) var filtering: sampler;
struct Out { @builtin(position) pos: vec4<f32> };

@vertex fn vs(@builtin(vertex_index) vi: u32) -> Out {
    let corner = vec2<f32>(f32(vi & 1u), f32(vi >> 1u));
    let p = u.node.xy + corner * u.node.zw;
    let local = p - u.viewport.zw;
    return Out(vec4<f32>(local.x / u.viewport.x * 2.0 - 1.0, 1.0 - local.y / u.viewport.y * 2.0, 0.0, 1.0));
}

// Lean SDR NV12 passthrough fragment shader: no HDR PQ/HLG/BT.2390 math, no gamut matrices,
// no 8x8 supersampling loop, no continuous-corner atan2, and no edge-fade/mask unpacking.
@fragment fn fs_sdr_nv12_passthrough(i: Out) -> @location(0) vec4<f32> {
    let p = i.pos.xy + u.viewport.zw;
    let local = p - u.image.xy;
    let unflipped = local / u.image.zw;
    if any(unflipped < vec2<f32>(0.0)) || any(unflipped >= vec2<f32>(1.0)) { discard; }
    // Match `video.wgsl`'s centre-relative rounding verbatim for identity `orient = [1, 0, 0, 1]`.
    let half_image = u.image.zw * 0.5;
    let buffer = (local - half_image) + half_image;
    let coded = vec2<f32>(textureDimensions(plane0));
    let crop_origin = u.crop.xy;
    let crop_size = u.crop.zw;
    let uv_crop = buffer / u.image.zw;
    let uv = (crop_origin + uv_crop * crop_size) / coded;
    let uv_lo = (crop_origin + vec2<f32>(0.5)) / coded;
    let uv_hi = (crop_origin + max(crop_size - vec2<f32>(0.5), vec2<f32>(0.5))) / coded;
    let suv = clamp(uv, uv_lo, uv_hi);
    var y = textureSampleLevel(plane0, filtering, suv, 0.0).r;
    var c = textureSampleLevel(plane1, filtering, suv, 0.0).rg;
    let fmt = u32(max(u.color.x, 0.0) + 0.5);
    if fmt == 1u {
        // 8-bit NV12 video range (Y: 16..235, CbCr: 128 ± 112).
        y = (y - 16.0 / 255.0) * (255.0 / 219.0);
        c = (c - vec2<f32>(128.0 / 255.0)) * (255.0 / 224.0);
    } else {
        // 8-bit NV12 full range (Y: 0..255, CbCr: 128 ± 127.5).
        c = c - vec2<f32>(128.0 / 255.0);
    }
    let color_flags = u32(max(u.color.y, 0.0) + 0.5);
    var kr = 0.299;
    var kb = 0.114;
    if (color_flags & 4u) != 0u {
        kr = 0.2627;
        kb = 0.0593;
    } else if (color_flags & 1u) != 0u {
        kr = 0.2126;
        kb = 0.0722;
    }
    let r = y + 2.0 * (1.0 - kr) * c.y;
    let b = y + 2.0 * (1.0 - kb) * c.x;
    let g = (y - kr * r - kb * b) / (1.0 - kr - kb);
    let rgb = clamp(vec3<f32>(r, g, b), vec3<f32>(0.0), vec3<f32>(1.0));
    let half = u.node.zw * 0.5;
    let dp = p - u.node.xy - half;
    var dist: f32;
    if any(u.radii > vec4<f32>(0.0)) {
        var rad = u.radii.x;
        if dp.x > 0.0 {
            rad = select(u.radii.y, u.radii.z, dp.y > 0.0);
        } else {
            rad = select(u.radii.x, u.radii.w, dp.y > 0.0);
        }
        rad = min(rad, min(half.x, half.y));
        let q = abs(dp) - half + vec2<f32>(rad);
        dist = min(max(q.x, q.y), 0.0) + length(max(q, vec2<f32>(0.0))) - rad;
    } else {
        let q = abs(dp) - half;
        dist = min(max(q.x, q.y), 0.0) + length(max(q, vec2<f32>(0.0)));
    }
    let hard = vec4<f32>(p - u.clip.xy, u.clip.zw - p);
    let clip = clamp(hard.x + 0.5, 0.0, 1.0)
        * clamp(hard.y + 0.5, 0.0, 1.0)
        * clamp(hard.z + 0.5, 0.0, 1.0)
        * clamp(hard.w + 0.5, 0.0, 1.0);
    return vec4<f32>(rgb, 1.0) * (clamp(0.5 - dist, 0.0, 1.0) * clip * u.color.w);
}
