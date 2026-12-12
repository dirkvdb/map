struct Draw {
    matrix: mat4x4<f32>,
    scale: vec2<f32>,
    next_scale: vec2<f32>,
    range: vec2<f32>,
    next_range: vec2<f32>,
    parameters: vec4<f32>,
    layers: vec4<u32>,
    extrusion: vec4<f32>,
    geometry: vec4<u32>,
    outgoing_scale: vec2<f32>,
    outgoing_range: vec2<f32>,
    outgoing: vec4<f32>,
    projection: ProjectionUniform,
};

@group(0) @binding(0) var<uniform> draw: Draw;
@group(0) @binding(1) var values: texture_2d_array<u32>;
@group(0) @binding(2) var next_values: texture_2d_array<u32>;
@group(0) @binding(3) var outgoing_values: texture_2d_array<u32>;
@group(0) @binding(4) var palette: texture_2d<f32>;

struct RasterSample {
    color: vec4<f32>,
    height: f32,
};

// Missing bands have no array layer. Reject nonfinite IEEE 754 bits before
// converting to float so invalid endpoints cannot contaminate interpolation.
fn sample_band(data: texture_2d_array<u32>, uv: vec2<f32>, layer: u32) -> vec2<f32> {
    let size = vec2<i32>(textureDimensions(data));
    let pixel = clamp(vec2<i32>(uv * vec2<f32>(size)), vec2(0), size - vec2(1));
    let present = layer != 255u; // u8::MAX in the packed window's layer map
    let bits = textureLoad(data, pixel, i32(select(0u, layer, present)), 0).r;
    let valid = present & ((bits & 0x7f800000u) != 0x7f800000u);
    return vec2(bitcast<f32>(select(0u, bits, valid)), select(0.0, 1.0, valid));
}

fn sample_color(value: f32, range: vec2<f32>, alpha: f32) -> RasterSample {
    let normalized = clamp((value - range.x) / max(range.y - range.x, 1e-30), 0.0, 1.0);
    let color = textureLoad(palette, vec2<i32>(i32(floor(normalized * 255.0 + 0.5)), 0), 0);
    let in_range = (value >= range.x) & (value <= range.y);
    let visible = (alpha > 0.0) & (in_range | (draw.layers.z != 0u));
    let opacity = select(0.0, color.a * alpha * draw.parameters.y, visible);
    return RasterSample(vec4(color.rgb * opacity, opacity), select(0.0, normalized * draw.extrusion.z, visible));
}

fn sample_endpoint(band: vec2<f32>, scale: vec2<f32>, range: vec2<f32>) -> RasterSample {
    return sample_color(band.x * scale.x + scale.y, range, band.y);
}

fn raster_sample(uv: vec2<f32>) -> RasterSample {
    let t = draw.parameters.x;
    if t <= 0.0 && (draw.parameters.w < 0.5 || draw.outgoing.x <= 0.0) {
        return sample_endpoint(sample_band(values, uv, draw.layers.x), draw.scale, draw.range);
    }
    if t >= 1.0 {
        return sample_endpoint(sample_band(next_values, uv, draw.layers.y), draw.next_scale, draw.next_range);
    }
    let a = sample_band(values, uv, draw.layers.x);
    let b = sample_band(next_values, uv, draw.layers.y);
    var c = vec2(0.0);
    if draw.parameters.w > 0.5 && draw.outgoing.x > 0.0 {
        c = sample_band(outgoing_values, uv, u32(draw.outgoing.y));
    }
    return sample_transition(a, b, c, t);
}

fn sample_transition(a: vec2<f32>, b: vec2<f32>, c: vec2<f32>, t: f32) -> RasterSample {
    if draw.parameters.w > 0.5 {
        var outgoing: RasterSample;
        if draw.outgoing.x > 0.0 {
            outgoing = sample_temporal(a, c, draw.outgoing.x, draw.outgoing_scale, draw.outgoing_range);
        } else {
            outgoing = sample_endpoint(a, draw.scale, draw.range);
        }
        let incoming = sample_endpoint(b, draw.next_scale, draw.next_range);
        let height = mix(outgoing.height, incoming.height, t);
        if draw.extrusion.z > 0.0 && (outgoing.color.a == 0.0 || incoming.color.a == 0.0) {
            return RasterSample(outgoing.color + incoming.color, height);
        }
        return RasterSample(mix(outgoing.color, incoming.color, t), height);
    }
    return sample_temporal(a, b, t, draw.next_scale, draw.next_range);
}

fn sample_temporal(a: vec2<f32>, b: vec2<f32>, t: f32, next_scale: vec2<f32>, next_range: vec2<f32>) -> RasterSample {
    // Apply EACH endpoint's physical conversion BEFORE temporal interpolation,
    // then perform exactly one palette lookup, never a blend of palette colors.
    let a_value = a.x * draw.scale.x + draw.scale.y;
    let b_value = b.x * next_scale.x + next_scale.y;
    // A fading full-height bar still writes depth and hides neighboring walls.
    // Animate geometry instead, keeping the valid endpoint's style and opacity.
    if draw.extrusion.z > 0.0 && a.y != b.y {
        if a.y > 0.0 {
            let bar = sample_color(a_value, draw.range, 1.0);
            return RasterSample(bar.color, bar.height * (1.0 - t));
        }
        let bar = sample_color(b_value, next_range, 1.0);
        return RasterSample(bar.color, bar.height * t);
    }
    // Flat rasters fade the lone valid endpoint.
    let single = select(b_value, a_value, a.y > 0.0);
    let value = select(single, mix(a_value, b_value, t), a.y == b.y);
    // Display ranges describe the temporal frame, not pixel validity. Keeping
    // this rule for single-invalid pixels avoids a style jump at mask edges
    // and converges to the next band's custom range as t approaches one.
    let range = mix(draw.range, next_range, t);
    let alpha = mix(a.y, b.y, t);
    return sample_color(value, range, alpha);
}

fn raster_color(uv: vec2<f32>) -> vec4<f32> {
    return raster_sample(uv).color;
}
