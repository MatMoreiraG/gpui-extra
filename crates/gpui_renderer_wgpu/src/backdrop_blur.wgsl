// Shared by the storage buffer and WebGL renderers. See BackdropBlur::shader_passes.
struct BlurParams {
    bounds: vec4<f32>,
    clip: vec4<f32>,
    corners: vec4<f32>,
    // Normalization, pair count, opacity, vertical pass flag.
    kernel: vec4<f32>,
    taps: array<vec4<f32>, 96>,
}

@group(0) @binding(0) var<uniform> blur: BlurParams;
@group(0) @binding(1) var input_color: texture_2d<f32>;
@group(0) @binding(2) var original: texture_2d<f32>;
@group(0) @binding(3) var linear_clamp: sampler;

@vertex
fn vs_blur(@builtin(vertex_index) vertex: u32) -> @builtin(position) vec4<f32> {
    let corner = vec2<f32>(f32((vertex << 1u) & 2u), f32(vertex & 2u));
    return vec4<f32>(corner * 2.0 - 1.0, 0.0, 1.0);
}

fn coverage(p: vec2<f32>) -> f32 {
    let half_size = blur.bounds.zw * 0.5;
    let delta = p - blur.bounds.xy - half_size;
    let radii = select(blur.corners.xy, blur.corners.wz, delta.y > 0.0);
    let radius = select(radii.x, radii.y, delta.x > 0.0);
    let q = abs(delta) - half_size + radius;
    let distance = length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - radius;
    return saturate(0.5 - distance);
}

@fragment
fn fs_blur(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let p = position.xy;
    let vertical = blur.kernel.w != 0.0;
    var source = vec4<f32>(0.0);
    if vertical {
        source = textureLoad(original, vec2<i32>(p), 0);
    }
    if any(p < blur.clip.xy) || any(p >= blur.clip.zw) {
        return source;
    }
    let texel = 1.0 / vec2<f32>(textureDimensions(input_color));
    let uv = p * texel;
    var color = textureSampleLevel(input_color, linear_clamp, uv, 0.0);
    for (var i = 0u; i < u32(blur.kernel.y); i++) {
        let tap = blur.taps[i];
        let offset = tap.xy * texel;
        color += tap.z * (textureSampleLevel(input_color, linear_clamp, uv - offset, 0.0)
                       + textureSampleLevel(input_color, linear_clamp, uv + offset, 0.0));
    }
    color *= blur.kernel.x;
    if vertical {
        return mix(source, color, blur.kernel.z * coverage(p));
    }
    return color;
}
