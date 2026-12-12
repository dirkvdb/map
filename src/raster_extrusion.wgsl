struct Vertex {
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(flat) color: vec4<f32>,
    // Face coordinates only identify the normal. Perspective extrapolation in
    // derivative helper lanes can flip it on subpixel triangles.
    @location(1) @interpolate(linear) local_position: vec3<f32>,
    @location(2) horizon: f32,
};

fn cell_sample(cell: vec2<u32>, stride: vec2<u32>, grid: vec2<u32>) -> RasterSample {
    let start = vec2<f32>(cell * stride);
    let end = vec2<f32>(min((cell + vec2(1u)) * stride, grid));
    // Aligned nearest samples keep LOD deterministic, with no raw-tile reload.
    return extrusion_sample((start + end) * 0.5 / vec2<f32>(grid));
}

// Height of a drawn neighboring column; zero beyond this tile or for nodata,
// whose collapsed column hides nothing.
fn neighbor_height(cell: vec2<u32>, offset: vec2<i32>, cells: vec2<u32>, stride: vec2<u32>, grid: vec2<u32>) -> f32 {
    let neighbor = vec2<i32>(cell) + offset;
    if any(neighbor < vec2(0)) || any(neighbor >= vec2<i32>(cells)) { return 0.0; }
    let sample = cell_sample(vec2<u32>(neighbor), stride, grid);
    return select(0.0, sample.height, sample.color.a > 0.0);
}

// One instance per displayed cell: eight indexed corners, top and four walls.
@vertex
fn extruded_vertex(@builtin(vertex_index) ix: u32, @builtin(instance_index) instance: u32) -> Vertex {
    let grid = vec2<u32>(draw.extrusion.xy);
    let stride = max(draw.geometry.xy, vec2(1u));
    let cells = (grid + stride - vec2(1u)) / stride;
    var cell = vec2(instance % cells.x, instance / cells.x);
    if (draw.geometry.z & 4u) != 0u {
        cell = vec2(instance / cells.y, instance % cells.y);
    }
    if (draw.geometry.z & 1u) != 0u { cell.x = cells.x - 1u - cell.x; }
    if (draw.geometry.z & 2u) != 0u { cell.y = cells.y - 1u - cell.y; }
    let sample = cell_sample(cell, stride, grid);
    var out: Vertex;
    // A transparent column cannot contribute color or depth. Collapse it before
    // sampling its neighbors or projecting any of its corners.
    if sample.color.a <= 0.0 {
        out.position = vec4(2.0, 2.0, 2.0, 1.0);
        return out;
    }
    let start = vec2<f32>(cell * stride);
    let end = vec2<f32>(min((cell + vec2(1u)) * stride, grid));
    let size = vec2<f32>(grid);
    // Bits 0/1 choose x/y; bit 2 chooses ground (0) or sampled height (1).
    let local = vec3(f32(ix & 1u), f32((ix >> 1u) & 1u), f32((ix >> 2u) & 1u));
    let uv = mix(start, end, local.xy) / size;
    var height = sample.height;
    if ix < 4u {
        // A wall is hidden inside its neighbor's column below that column's top.
        // Lift each ground corner to the lowest of the four columns sharing it,
        // so walls cover only exposed height differences instead of rasterizing
        // buried area. Every wall on that vertical edge then shares the bottom,
        // as all of them once shared the ground, so their T-junctions stay closed.
        // A 1% margin overlaps the neighbor's top by far more than float rounding.
        let side = vec2<i32>(vec2(ix & 1u, (ix >> 1u) & 1u)) * 2 - vec2(1);
        let x = neighbor_height(cell, vec2(side.x, 0), cells, stride, grid);
        let y = neighbor_height(cell, vec2(0, side.y), cells, stride, grid);
        let diagonal = neighbor_height(cell, side, cells, stride, grid);
        height = 0.99 * min(min(height, diagonal), min(x, y));
    }
    out.position = project_volume(uv, height);
    out.horizon = globe_horizon(uv, height);
    out.color = sample.color;
    out.local_position = local;
    return out;
}

fn extruded_color(in: Vertex) -> vec4<f32> {
    // Derivatives recover a constant face normal without duplicating the eight
    // shared corners for per-face vertex normals. Evaluate before any discard.
    let normal = normalize(cross(dpdx(in.local_position), dpdy(in.local_position)));
    // Wrapped northwest light keeps every wall readable and distinct, including
    // the sides facing away from the light. Upward faces retain exact LUT colors.
    let light = vec3(-0.45, -0.7, 1.0);
    let illumination = clamp(0.6 + 0.4 * dot(normal, light), 0.0, 1.0);
    // Shade premultiplied RGB only; opacity and nodata depth behavior are unchanged.
    return vec4(in.color.rgb * illumination, in.color.a);
}

// Mercator volumes never discard: transparent cells are already collapsed by
// the vertex shader, and without discard early depth tests reject hidden walls.
@fragment
fn extruded_fragment(in: Vertex) -> @location(0) vec4<f32> {
    return extruded_color(in);
}

@fragment
fn extruded_globe_fragment(in: Vertex) -> @location(0) vec4<f32> {
    let color = extruded_color(in);
    if globe_hidden(in.horizon) { discard; }
    return color;
}
