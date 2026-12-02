// The overview's picture: each connection a line from its place on the left, easing into the
// meeting point, then running on beside the others towards the combined speed.
//
// Everything drawn follows a measurement:
//   level   a connection's speed as a fraction of the session's busiest moment. The line is
//           thicker and glows wider with it; at zero it is a thin, dim thread.
//   phase   how far its packets have travelled. They advance faster the more it carries and
//           stand still when nothing flows.
//   the meeting point shines as brightly as all the connections together.
//
// Parameters (vec4 slots): 0 = [count, dark, on, join], 1..8 = colours (linear),
// 9..10 = levels, 11..12 = phases. Coordinates are the element's own points.

const PACKETS: f32 = 6.0;   // packets along a line at once
const GAP: f32 = 1.5;       // between lines after they meet

// Colours arrive linear; the layer is in sRGB only when the renderer blends that way.
fn colour(i: u32) -> vec3<f32> {
    let c = u_rune.params[1u + i].rgb;
    if (u_rune.srgb_blend != 0u) {
        return rune_linear_to_srgb(c);
    }
    return c;
}

fn level(i: u32) -> f32 {
    return rune_param(36u + i);
}

fn phase(i: u32) -> f32 {
    return rune_param(44u + i);
}

fn thickness(m: f32) -> f32 {
    return 1.25 + 5.0 * m;
}

// Smootherstep and its slope, for the curve into the meeting point.
fn ease(t: f32) -> f32 {
    let u = clamp(t, 0.0, 1.0);
    return u * u * u * (u * (u * 6.0 - 15.0) + 10.0);
}

fn slope(t: f32) -> f32 {
    let u = clamp(t, 0.0, 1.0);
    return 30.0 * u * u * (u - 1.0) * (u - 1.0);
}

@fragment
fn fs_main(in: RuneShaderIn) -> @location(0) vec4<f32> {
    let size = u_rune.size;
    let p = in.uv * size;
    let px = 1.0 / max(u_rune.scale, 1.0);
    let count = min(u32(rune_param(0u)), 8u);
    let dark = rune_param(1u) > 0.5;
    let on = rune_param(2u);
    let x0 = 6.0;
    let xj = size.x * rune_param(3u);
    let xe = size.x;
    let yc = size.y * 0.5;
    let lane = size.y / f32(max(count, 1u));

    // After the meeting point the lines lie side by side, each as wide as it is thick.
    var joined = 0.0;
    var total = 0.0;
    var mixed = vec3<f32>(0.0);
    for (var i = 0u; i < count; i = i + 1u) {
        joined = joined + thickness(level(i)) + select(GAP, 0.0, i == 0u);
        total = total + level(i);
        mixed = mixed + colour(i) * level(i);
    }

    var glow = vec3<f32>(0.0);
    var ink = vec3<f32>(0.0);
    var cover = 0.0;
    var top = yc - joined * 0.5;
    for (var i = 0u; i < count; i = i + 1u) {
        let m = level(i);
        let w = thickness(m);
        let c = colour(i);
        let y0 = lane * (f32(i) + 0.5);
        let y1 = top + w * 0.5;
        top = top + w + GAP;

        let u = (p.x - x0) / (xj - x0);
        let y = mix(y0, y1, ease(u));
        let s = (y1 - y0) * slope(u) / (xj - x0);
        let d = abs(p.y - y) / sqrt(1.0 + s * s);
        let along = (p.x - x0) / (xe - x0);
        let span = smoothstep(-0.004, 0.006, along) * (1.0 - smoothstep(0.8, 1.0, along));

        // The line itself, edges antialiased to the device pixel.
        let core = clamp((w * 0.5 + px * 0.5 - d) / px, 0.0, 1.0);
        let lit = mix(0.35, 0.55 + 0.45 * m, on);
        // Glow only as wide and bright as the connection is busy.
        let halo = exp(-d / (2.0 + 9.0 * m)) * 0.55 * m * on;
        // Packets: a soft head with a fading tail behind it.
        let k = (along - phase(i)) * PACKETS;
        let f = fract(k);
        let h = (f - 0.9) / 0.03;
        let head = exp(-h * h);
        let trail = exp(-(0.9 - f) * 5.0) * step(f, 0.9) * 0.4;
        let width = max(w * 0.5, 0.75);
        let packet = (head + trail) * exp(-d * d / (width * width * 2.0)) * step(0.01, m) * on;

        glow = glow + (c * (core * lit + halo) + mix(c, vec3<f32>(1.0), 0.35) * packet) * span;
        ink = ink + c * max(core * lit, packet) * span;
        cover = max(cover, max(core * lit, packet) * span);

        // Where the connection starts.
        let r = length(p - vec2<f32>(x0, y0));
        let dot = clamp((3.5 + px * 0.5 - r) / px, 0.0, 1.0);
        glow = glow + c * dot;
        ink = ink + c * dot;
        cover = max(cover, dot);
    }

    // The meeting point, as bright as everything combined.
    let q = p - vec2<f32>(xj, yc);
    let radius = 2.0 + 5.0 * total;
    let knot = exp(-dot(q, q) / (radius * radius)) * min(total, 1.0) * on;
    let blend = mix(mixed / max(total, 0.001), vec3<f32>(1.0), 0.4);
    glow = glow + blend * knot * 1.2;

    if (dark) {
        // Added to the panel: bright parts roll off instead of clipping.
        return vec4<f32>(vec3<f32>(1.0) - exp(-glow * 1.2), 0.0);
    }
    // On a light panel light can't be added, so the lines are laid over it.
    let a = clamp(cover, 0.0, 1.0);
    return vec4<f32>(min(ink, vec3<f32>(a)), a);
}
