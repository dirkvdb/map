// Keep the first tile's grid even when the providers have different tile sizes.
fn difference_bits(first: u32, other: texture_2d<u32>, center: vec2<f32>, scale_offset: vec2<f32>, diff: vec4<f32>) -> u32 {
    let pixel = vec2<i32>(center * vec2<f32>(textureDimensions(other)));
    let second = textureLoad(other, pixel, 0).r;
    if is_nodata(second) { return second; }
    let a = bitcast<f32>(first) * scale_offset.x + scale_offset.y;
    let b = bitcast<f32>(second) * diff.x + diff.y;
    return bitcast<u32>(a - b);
}

fn sample_bits(values: texture_2d<u32>, other: texture_2d<u32>, uv: vec2<f32>, scale_offset: vec2<f32>, diff: vec4<f32>) -> u32 {
    let size = vec2<i32>(textureDimensions(values));
    let pixel = clamp(vec2<i32>(uv * vec2<f32>(size)), vec2(0), size - vec2(1));
    let bits = textureLoad(values, pixel, 0).r;
    if diff.z == 0.0 || is_nodata(bits) { return bits; }
    let center = (vec2<f32>(pixel) + vec2(0.5)) / vec2<f32>(size);
    return difference_bits(bits, other, center, scale_offset, diff);
}

// Ordinary tiles stay raw through averaging. Differences are already in display units.
fn display_value(value: f32, scale_offset: vec2<f32>, diff: vec4<f32>) -> f32 {
    if diff.z != 0.0 { return value; }
    return value * scale_offset.x + scale_offset.y;
}
