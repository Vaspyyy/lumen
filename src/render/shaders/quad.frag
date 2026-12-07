#version 450

layout(set = 0, binding = 1) uniform sampler2D mono_atlas;
layout(set = 0, binding = 2) uniform sampler2D color_atlas;

layout(push_constant) uniform QuadPush {
    vec2 viewport;
    float corner_r;
    float pad;
    vec4 win_rect;
} pc;

layout(location = 0) in vec2 v_screen;
layout(location = 1) flat in vec4 v_rect;
layout(location = 2) flat in vec4 v_clip;
layout(location = 3) flat in vec4 v_color;
layout(location = 4) flat in vec4 v_color2;
layout(location = 5) flat in uint v_kind;
layout(location = 6) flat in uint v_flags;
layout(location = 7) flat in vec4 v_params;

layout(location = 0) out vec4 out_color;

float sd_round_box(vec2 p, vec2 b, float r) {
    float rad = min(r, min(b.x, b.y));
    vec2 q = abs(p) - (b - vec2(rad));
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - rad;
}

float sd_segment(vec2 p, vec2 a, vec2 b) {
    vec2 pa = p - a;
    vec2 ba = b - a;
    float h = clamp(dot(pa, ba) / max(dot(ba, ba), 1e-6), 0.0, 1.0);
    return length(pa - ba * h);
}

// Fast Gaussian error function approximation for smooth rounded-box shadows & cursor glow.
vec2 erf_approx(vec2 x) {
    vec2 s = sign(x);
    vec2 a = abs(x);
    x = 1.0 + (0.278393 + (0.230389 + 0.078108 * (a * a)) * a) * a;
    x *= x;
    return s - s / (x * x);
}

float blur_box_alpha(vec2 point, vec2 box_min, vec2 box_max, float sigma, float corner) {
    if (sigma <= 0.1) {
        vec2 c = 0.5 * (box_min + box_max);
        vec2 h = 0.5 * (box_max - box_min);
        return clamp(0.5 - sd_round_box(point - c, h, corner), 0.0, 1.0);
    }
    vec2 c = 0.5 * (box_min + box_max);
    vec2 h = 0.5 * (box_max - box_min);
    vec2 p = point - c;
    float r = min(corner, min(h.x, h.y));
    // Separable Gaussian blur of an axis-aligned rectangle shrunk slightly by corner radius.
    vec2 low = p - h + vec2(r * 0.25);
    vec2 high = p + h - vec2(r * 0.25);
    float inv = 1.0 / (sigma * 1.41421356);
    vec2 i = 0.5 * (erf_approx(high * inv) - erf_approx(low * inv));
    float rect_blur = i.x * i.y;
    if (r > 0.5 && sigma < r * 2.0) {
        float d = sd_round_box(p, h, r);
        float radial = 0.5 - 0.5 * erf_approx(vec2(d * inv)).x;
        float mix_t = clamp(1.0 - sigma / (r * 2.0), 0.0, 0.7);
        return mix(rect_blur, radial, mix_t);
    }
    return rect_blur;
}

float rounded_clip(vec2 p, vec4 r, float rad) {
    if (rad <= 0.0) {
        return (p.x >= r.x && p.x <= r.z && p.y >= r.y && p.y <= r.w) ? 1.0 : 0.0;
    }
    vec2 c = 0.5 * (r.xy + r.zw);
    vec2 h = 0.5 * (r.zw - r.xy);
    return clamp(0.5 - sd_round_box(p - c, h, rad), 0.0, 1.0);
}

void main() {
    if (v_screen.x < v_clip.x || v_screen.x > v_clip.z || v_screen.y < v_clip.y || v_screen.y > v_clip.w) {
        discard;
    }
    float wclip = ((v_flags & 2u) != 0u) ? rounded_clip(v_screen, pc.win_rect, pc.corner_r) : 1.0;
    if (wclip <= 0.0) {
        discard;
    }

    vec2 local = v_screen - v_rect.xy;
    vec2 size = max(v_rect.zw, vec2(1e-4));
    vec2 half_sz = 0.5 * size;
    vec2 centered = local - half_sz;

    if (v_kind == 0u) {
        // Rounded rect with optional border or linear gradient.
        float r = v_params.x;
        float bw = v_params.y;
        float d = sd_round_box(centered, half_sz, r);
        float outer = clamp(0.5 - d, 0.0, 1.0);
        if (outer <= 0.0) discard;

        vec4 fill_c = v_color;
        if ((v_flags & 1u) != 0u) {
            vec2 dir = vec2(v_params.z, v_params.w);
            vec2 uv = local / size - vec2(0.5);
            float t = clamp(dot(uv, dir) + 0.5, 0.0, 1.0);
            fill_c = mix(v_color, v_color2, t);
        }
        vec4 col = vec4(fill_c.rgb * fill_c.a, fill_c.a);
        if (bw > 0.0 && (v_flags & 1u) == 0u && v_color2.a > 0.0) {
            float inner = clamp(0.5 - (d + bw), 0.0, 1.0);
            float border_a = outer - inner;
            vec4 b_pm = vec4(v_color2.rgb * v_color2.a, v_color2.a) * border_a;
            vec4 f_pm = col * inner;
            out_color = (b_pm + f_pm) * wclip;
            return;
        }
        out_color = col * (outer * wclip);
        return;
    }

    if (v_kind == 1u) {
        // Analytical Gaussian rounded-box shadow (or cursor glow).
        float sigma = max(v_params.x * 0.5, 0.5);
        float r = v_params.y;
        float a = blur_box_alpha(v_screen, v_rect.xy, v_rect.xy + v_rect.zw, sigma, r);
        // Optional cutout (flag bit 2) prevents darkening behind transparent CSD windows.
        if ((v_flags & 4u) != 0u) {
            float inside = clamp(0.5 - sd_round_box(centered, half_sz, r), 0.0, 1.0);
            a *= (1.0 - inside);
        }
        a *= v_color.a * wclip;
        if (a <= 0.001) discard;
        out_color = vec4(v_color.rgb * a, a);
        return;
    }

    if (v_kind == 9u) {
        // Monochrome UI / overlay / ligature glyph.
        vec2 sz = vec2(textureSize(mono_atlas, 0));
        vec2 uv = (v_params.xy + (local / size) * v_params.zw) / sz;
        float cov = texture(mono_atlas, uv).r;
        float a = v_color.a * cov * wclip;
        if (a <= 0.0) discard;
        out_color = vec4(v_color.rgb * a, a);
        return;
    }

    if (v_kind == 10u) {
        // Color emoji UI / overlay glyph.
        vec2 sz = vec2(textureSize(color_atlas, 0));
        vec2 uv = (v_params.xy + (local / size) * v_params.zw) / sz;
        vec4 tex = texture(color_atlas, uv);
        float a = tex.a * v_color.a * wclip;
        if (a <= 0.0) discard;
        out_color = vec4(tex.rgb * a, a);
        return;
    }

    if (v_kind == 11u) {
        // Hollow outline box (unfocused cursor).
        float r = v_params.x;
        float bw = max(v_params.y, 1.0);
        float d = sd_round_box(centered, half_sz, r);
        float outer = clamp(0.5 - d, 0.0, 1.0);
        float inner = clamp(0.5 - (d + bw), 0.0, 1.0);
        float a = (outer - inner) * v_color.a * wclip;
        if (a <= 0.0) discard;
        out_color = vec4(v_color.rgb * a, a);
        return;
    }

    // Crisp analytical SDF icons matching assets/icons/*.svg exactly.
    float px_scale = min(size.x, size.y);
    float d = 1e6;
    float stroke = 1.3;
    float vb = 12.0;

    if (v_kind == 2u) {
        // close.svg (viewBox 12): X from (2.5,2.5)-(9.5,9.5) and (9.5,2.5)-(2.5,9.5)
        vec2 p = local / size * 12.0;
        d = min(sd_segment(p, vec2(2.5, 2.5), vec2(9.5, 9.5)), sd_segment(p, vec2(9.5, 2.5), vec2(2.5, 9.5)));
    } else if (v_kind == 3u) {
        // plus.svg (viewBox 12)
        vec2 p = local / size * 12.0;
        d = min(sd_segment(p, vec2(6.0, 2.0), vec2(6.0, 10.0)), sd_segment(p, vec2(2.0, 6.0), vec2(10.0, 6.0)));
    } else if (v_kind == 4u) {
        // minimize.svg (viewBox 12)
        vec2 p = local / size * 12.0;
        d = sd_segment(p, vec2(2.5, 6.0), vec2(9.5, 6.0));
    } else if (v_kind == 5u) {
        // maximize.svg (viewBox 12): rect 2.5..9.5 rx=1.5
        vec2 p = local / size * 12.0;
        d = abs(sd_round_box(p - vec2(6.0, 6.0), vec2(3.5, 3.5), 1.5));
    } else if (v_kind == 6u) {
        // restore.svg (viewBox 12): front rect (2,4,6,6) + back corner rect (4.5,2,5.5,5.5)
        vec2 p = local / size * 12.0;
        float front = sd_round_box(p - vec2(5.0, 7.0), vec2(3.0, 3.0), 1.3);
        float back = abs(sd_round_box(p - vec2(7.25, 4.75), vec2(2.75, 2.75), 1.3));
        // Hide back rect where it falls inside front rect.
        if (front < 0.0) back = 1e6;
        d = min(abs(front), back);
    } else if (v_kind == 7u) {
        // search.svg (viewBox 16)
        vb = 16.0;
        stroke = 1.6;
        vec2 p = local / size * 16.0;
        float ring = abs(length(p - vec2(7.0, 7.0)) - 4.6);
        float handle = sd_segment(p, vec2(10.6, 10.6), vec2(14.0, 14.0));
        d = min(ring, handle);
    } else if (v_kind == 8u) {
        // pulse.svg (viewBox 16): M1.5 8.5 h3 l1.8 -5 l3.2 9 l1.9 -5.2 l0.7 1.2 h2.4
        vb = 16.0;
        stroke = 1.6;
        vec2 p = local / size * 16.0;
        d = sd_segment(p, vec2(1.5, 8.5), vec2(4.5, 8.5));
        d = min(d, sd_segment(p, vec2(4.5, 8.5), vec2(6.3, 3.5)));
        d = min(d, sd_segment(p, vec2(6.3, 3.5), vec2(9.5, 12.5)));
        d = min(d, sd_segment(p, vec2(9.5, 12.5), vec2(11.4, 7.3)));
        d = min(d, sd_segment(p, vec2(11.4, 7.3), vec2(12.1, 8.5)));
        d = min(d, sd_segment(p, vec2(12.1, 8.5), vec2(14.5, 8.5)));
    }

    float px_per_unit = px_scale / vb;
    float dist_px = (d - stroke * 0.5) * px_per_unit;
    float cov = clamp(0.5 - dist_px, 0.0, 1.0);
    float a = v_color.a * cov * wclip;
    if (a <= 0.0) discard;
    out_color = vec4(v_color.rgb * a, a);
}
