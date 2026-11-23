#version 300 es
precision highp float;
precision highp int;

// One instance is mygo's fourteen vec4s, in the same order as
// target/mygo-ref/internal/gpu/gpu.go:
//   Rect, Radii, Inner, Color, Color2, Border, Grad, UV,
//   Clip, ClipRadii, Params, Transform0, Transform1, Transform2.
// The three transform rows map local pixels to the frame:
//   frame = (dot(T0.xyz, (x,y,1)), dot(T1.xyz, (x,y,1))) / w
// with w = dot(T2.xy, (x,y)) + 1 - 2*T2.z. Our transforms are affine, so
// T2 is zero and w stays one.

#ifdef VERTEX_STAGE
layout(location = 0) in vec4 a_rect;
layout(location = 1) in vec4 a_radii;
layout(location = 2) in vec4 a_inner;
layout(location = 3) in vec4 a_color;
layout(location = 4) in vec4 a_color2;
layout(location = 5) in vec4 a_border;
layout(location = 6) in vec4 a_grad;
layout(location = 7) in vec4 a_uv;
layout(location = 8) in vec4 a_clip;
layout(location = 9) in vec4 a_clip_radii;
layout(location = 10) in vec4 a_params;
layout(location = 11) in vec4 a_transform0;
layout(location = 12) in vec4 a_transform1;
layout(location = 13) in vec4 a_transform2;

uniform vec2 u_size;

out vec2 v_local;
out vec4 v_rect;
out vec4 v_radii;
out vec4 v_inner;
out vec4 v_color;
out vec4 v_color2;
out vec4 v_border;
out vec4 v_grad;
out vec4 v_uv;
out vec4 v_clip;
out vec4 v_clip_radii;
out vec4 v_params;
out vec2 v_point;
out vec2 v_line_a;
out vec2 v_line_b;
out float v_line_half;

vec3 frameH(vec2 p) {
    return vec3(
        dot(a_transform0.xyz, vec3(p, 1.0)),
        dot(a_transform1.xyz, vec3(p, 1.0)),
        dot(a_transform2.xy, p) + 1.0 - 2.0 * a_transform2.z
    );
}

vec2 framePoint(vec2 p) {
    vec3 h = frameH(p);
    return h.xy / max(h.z, 0.000001);
}

void main() {
    vec2 corner = vec2(float(gl_VertexID & 1), float(gl_VertexID >> 1));
    float kind = a_params.x;
    float local_scale = max(max(length(a_transform0.xy), length(a_transform1.xy)), 0.0001);

    vec2 local;
    vec2 device;
    if (kind > 6.5 && kind < 7.5) {
        // Lines keep their endpoints in Grad, in local pixels, and their
        // half width in Params.y. The quad follows the transformed segment.
        vec2 a = framePoint(a_grad.xy);
        vec2 b = framePoint(a_grad.zw);
        vec2 direction = normalize(b - a);
        vec2 normal = vec2(-direction.y, direction.x);
        vec2 delta = normal * (a_params.y * local_scale + 1.0);
        device = (corner.y < 0.5)
            ? (corner.x < 0.5 ? a + delta : b + delta)
            : (corner.x < 0.5 ? a - delta : b - delta);
        local = corner;
        v_line_a = a;
        v_line_b = b;
        v_line_half = a_params.y * local_scale;
    } else {
        // mygo grows fills and effects by one local pixel so the antialiased
        // fringe outside the shape is not cut off. Glyph, SVG-mask and image
        // quads stay exact; growing them samples the atlas fringe one texel
        // past the glyph and smears its antialiasing.
        float grow = (kind < 0.5 || (kind > 5.5 && kind < 6.5)) ? 1.0 : 0.0;
        vec4 quad = vec4(a_rect.xy - grow, a_rect.zw + 2.0 * grow);
        local = quad.xy + quad.zw * corner;
        device = framePoint(local);
        v_line_a = vec2(0.0);
        v_line_b = vec2(0.0);
        v_line_half = 0.0;
    }

    gl_Position = vec4(device.x / u_size.x * 2.0 - 1.0,
                       1.0 - device.y / u_size.y * 2.0,
                       0.0, 1.0);
    v_local = local;
    v_rect = a_rect;
    v_radii = a_radii;
    v_inner = a_inner;
    v_color = a_color;
    v_color2 = a_color2;
    v_border = a_border;
    v_grad = a_grad;
    v_uv = a_uv;
    v_clip = a_clip;
    v_clip_radii = a_clip_radii;
    v_params = a_params;
    v_point = device;
}
#endif

// The passes computing an effect's backdrop draw a full-target quad and
// address texels by their index in memory, as mygo's gl/shader.glsl does.
#ifdef PASS_VERTEX
void main() {
    vec2 corner = vec2(float(gl_VertexID & 1), float(gl_VertexID >> 1));
    gl_Position = vec4(corner * 2.0 - 1.0, 0.0, 1.0);
}
#endif

#ifdef DOWN
uniform sampler2D u_src;
uniform ivec2 u_origin;
uniform ivec2 u_limit;
uniform ivec2 u_shift;
uniform int u_down;
uniform int u_mode;
out vec4 pass_color;

void main() {
    ivec2 o = u_origin + ivec2(gl_FragCoord.xy) * u_down;
    vec4 c = vec4(0.0);
    for (int y = 0; y < u_down; y++) {
        for (int x = 0; x < u_down; x++) {
            ivec2 at = o + ivec2(x, y);
            if ((u_mode & 1) != 0 && (at.x > u_limit.x || at.y > u_limit.y)) {
                continue;
            }
            at = min(at, u_limit);
            int row = (u_mode & 2) != 0 ? at.y - u_shift.y : u_shift.y - at.y;
            c += texelFetch(u_src, ivec2(at.x - u_shift.x, row), 0);
        }
    }
    pass_color = c * (1.0 / float(u_down * u_down));
}
#endif

#ifdef BLUR
uniform sampler2D u_src;
uniform ivec2 u_limit;
uniform ivec2 u_dir;
uniform int u_radius;
uniform float u_sigma;
out vec4 pass_color;

void main() {
    ivec2 at = ivec2(gl_FragCoord.xy);
    vec4 c = vec4(0.0);
    float sum = 0.0;
    for (int o = -u_radius; o <= u_radius; o++) {
        float x = float(o);
        float weight = u_sigma > 0.0 ? exp(-(x * x) / (2.0 * u_sigma * u_sigma)) : 1.0;
        ivec2 q = at + u_dir * o;
        sum += weight;
        c += texelFetch(u_src, clamp(q, ivec2(0), u_limit), 0) * weight;
    }
    pass_color = c / sum;
}
#endif

#ifdef FRAGMENT_STAGE
uniform sampler2D u_atlas;
uniform sampler2D u_color_atlas;
uniform sampler2D u_lut;
uniform sampler2D u_image;
uniform sampler2D u_backdrop;
uniform float u_lut_rows;

in vec2 v_local;
in vec4 v_rect;
in vec4 v_radii;
in vec4 v_inner;
in vec4 v_color;
in vec4 v_color2;
in vec4 v_border;
in vec4 v_grad;
in vec4 v_uv;
in vec4 v_clip;
in vec4 v_clip_radii;
in vec4 v_params;
in vec2 v_point;
in vec2 v_line_a;
in vec2 v_line_b;
in float v_line_half;

out vec4 frag_color;
#ifdef DUAL
layout(location = 0, index = 1) out vec4 frag_alpha;
#endif

float sd_round_box(vec2 p, vec4 rect, vec4 radii) {
    vec2 half_size = rect.zw * 0.5;
    vec2 q = p - (rect.xy + half_size);
    float radius = radii.x;
    if (q.x > 0.0) radius = radii.y;
    if (q.y > 0.0) radius = q.x > 0.0 ? radii.z : radii.w;
    float r = clamp(radius, 0.0, min(half_size.x, half_size.y));
    vec2 d = abs(q) - (half_size - vec2(r));
    return length(max(d, vec2(0.0))) + min(max(d.x, d.y), 0.0) - r;
}

float corner_radius(vec2 p, vec4 rect, vec4 radii) {
    vec2 q = p - (rect.xy + rect.zw * 0.5);
    if (q.x > 0.0) return q.y > 0.0 ? radii.z : radii.y;
    return q.y > 0.0 ? radii.w : radii.x;
}

float rect_coverage(vec2 p, vec4 rect, vec4 radii) {
    if (corner_radius(p, rect, radii) > 0.0) {
        float aa = max(length(dFdx(p)), length(dFdy(p)));
        aa = max(aa, 0.0001);
        return clamp(0.5 - sd_round_box(p, rect, radii) / aa, 0.0, 1.0);
    }
    vec2 covered = clamp(min(rect.xy + rect.zw, p + 0.5)
                       - max(rect.xy, p - 0.5), 0.0, 1.0);
    return covered.x * covered.y;
}

vec4 backdrop_sample(vec2 p, vec2 size) {
    ivec2 q = clamp(ivec2(p), ivec2(0), ivec2(size) - 1);
    return texelFetch(u_backdrop, q, 0);
}

float sd_segment(vec2 p, vec2 a, vec2 b) {
    vec2 pa = p - a;
    vec2 ba = b - a;
    float h = clamp(dot(pa, ba) / max(dot(ba, ba), 0.000001), 0.0, 1.0);
    return length(pa - ba * h);
}

vec2 local_uv() {
    vec2 normalized = (v_local - v_rect.xy) / max(v_rect.zw, vec2(0.0001));
    return mix(v_uv.xy, v_uv.zw, clamp(normalized, vec2(0.0), vec2(1.0)));
}

vec4 gradient_color() {
    vec2 direction = v_grad.zw - v_grad.xy;
    float length_squared = max(dot(direction, direction), 0.000001);
    float t = clamp(dot(v_local - v_grad.xy, direction) / length_squared, 0.0, 1.0);
    float row = v_color2.x;
    return texture(u_lut, vec2(t, (row + 0.5) / max(u_lut_rows, 1.0)));
}

void main() {
    int kind = int(v_params.x + 0.5);
    float glyph_cov = 1.0;
    vec4 paint = v_color;
    if (kind == 0) {
        paint = v_params.z > 1.5 ? gradient_color() : v_color;
        float coverage = rect_coverage(v_local, v_rect, v_radii);
        // Every kind writes premultiplied color; mygo blends with ONE.
        frag_color = vec4(paint.rgb * paint.a, paint.a) * coverage;
#ifdef DUAL
        frag_alpha = frag_color.aaaa;
#endif
        return;
    }
    if (kind == 2) {
        float mask = texture(u_atlas, local_uv()).r;
        float alpha = v_color.a * mask;
        frag_color = vec4(v_color.rgb * alpha, alpha);
#ifdef DUAL
        frag_alpha = frag_color.aaaa;
#endif
        return;
    }
    if (kind == 3) {
        vec4 sampled = texture(u_color_atlas, local_uv());
        // The color atlas stores premultiplied RGBA, as mygo's uColor does.
        frag_color = sampled * v_color.a;
#ifdef DUAL
        frag_alpha = frag_color.aaaa;
#endif
        return;
    }
    if (kind == 4) {
        vec4 sampled = texture(u_image, local_uv());
        vec3 rgb = sampled.rgb;
        float alpha = sampled.a;
        if (v_params.y > 0.5) rgb = vec3(dot(rgb, vec3(0.2126, 0.7152, 0.0722)));
        if (v_params.y > 1.5) {
            rgb = vec3(sampled.r);
            alpha = 1.0;
        }
        float coverage = rect_coverage(v_local, v_rect, v_radii);
        frag_color = vec4(rgb, alpha) * coverage;
#ifdef DUAL
        frag_alpha = frag_color.aaaa;
#endif
        return;
    }
    if (kind == 5) {
        vec4 sampled = texture(u_color_atlas, local_uv());
        float coverage = glyph_cov;
        vec3 w = sampled.rgb * v_color.a * coverage;
        float wa = (w.r + w.g + w.b) / 3.0;
        vec3 straight = v_color.rgb;
#ifdef DUAL
        frag_color = vec4(straight * w, wa);
        frag_alpha = vec4(w, wa);
#else
        frag_color = vec4(straight * wa, wa);
#endif
        return;
    }
    if (kind == 6) {
        // UV is the backdrop area's top-left in the frame and its size in
        // down texels; Params.z is the size of the averaged squares. Sample
        // bilinearly as scene.BackdropImage.Sample does.
        float down = max(v_params.z, 1.0);
        vec2 size = vec2(textureSize(u_backdrop, 0));
        vec2 u = (v_point - v_uv.xy) / down - 0.5;
        vec2 f = floor(u);
        vec2 w = u - f;
        vec4 top = backdrop_sample(f, size) * (1.0 - w.x)
            + backdrop_sample(f + vec2(1.0, 0.0), size) * w.x;
        vec4 bottom = backdrop_sample(f + vec2(0.0, 1.0), size) * (1.0 - w.x)
            + backdrop_sample(f + vec2(1.0, 1.0), size) * w.x;
        vec4 sampled = top * (1.0 - w.y) + bottom * w.y;
        float coverage = rect_coverage(v_local, v_rect, v_radii);
        frag_color = sampled * coverage;
#ifdef DUAL
        frag_alpha = frag_color.aaaa;
#endif
        return;
    }
    if (kind == 7) {
        float distance = sd_segment(v_point, v_line_a, v_line_b) - v_line_half;
        float aa = max(fwidth(distance), 0.0001);
        float coverage = clamp(0.5 - distance / aa, 0.0, 1.0);
        float alpha = v_color.a * coverage;
        frag_color = vec4(v_color.rgb * alpha, alpha);
#ifdef DUAL
        frag_alpha = frag_color.aaaa;
#endif
        return;
    }
    float coverage = rect_coverage(v_local, v_rect, v_radii);
    float alpha = v_color.a * coverage;
    frag_color = vec4(v_color.rgb * alpha, alpha);
#ifdef DUAL
    frag_alpha = frag_color.aaaa;
#endif
}
#endif
