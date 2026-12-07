#version 450

layout(set = 0, binding = 1) uniform sampler2D mono_atlas;
layout(set = 0, binding = 2) uniform sampler2D color_atlas;

layout(push_constant) uniform GridPush {
    vec2 viewport;
    vec2 origin;
    vec2 cell_size;
    uint cols;
    uint pass_kind;
    float underline_y;
    float strike_y;
    float stroke;
    float corner_r;
    vec4 win_rect;
} pc;

layout(location = 0) in vec2 v_screen;
layout(location = 1) in vec2 v_local;
layout(location = 2) flat in vec4 v_fg;
layout(location = 3) flat in vec4 v_bg;
layout(location = 4) flat in vec4 v_ul;
layout(location = 5) flat in uint v_flags;
layout(location = 6) flat in vec4 v_uv;
layout(location = 7) flat in vec4 v_grect;

layout(location = 0) out vec4 out_color;

float rounded_clip(vec2 p, vec4 r, float rad) {
    if (rad <= 0.0) {
        return (p.x >= r.x && p.x <= r.z && p.y >= r.y && p.y <= r.w) ? 1.0 : 0.0;
    }
    vec2 center = 0.5 * (r.xy + r.zw);
    vec2 half_sz = 0.5 * (r.zw - r.xy);
    vec2 q = abs(p - center) - (half_sz - vec2(rad));
    float d = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - rad;
    return clamp(0.5 - d, 0.0, 1.0);
}

vec4 premul_over(vec4 top, vec4 bot) {
    return top + bot * (1.0 - top.a);
}

void main() {
    float clip_a = rounded_clip(v_screen, pc.win_rect, pc.corner_r);
    if (clip_a <= 0.0) {
        discard;
    }

    if (pc.pass_kind == 0u) {
        float a = v_bg.a * clip_a;
        out_color = vec4(v_bg.rgb * a, a);
        return;
    }

    vec4 acc = vec4(0.0);
    float cw = v_grect.z;
    float ch = v_grect.w;
    bool in_cell = (v_local.x >= 0.0 && v_local.x < cw && v_local.y >= 0.0 && v_local.y < ch);

    // 1) Underline (below glyph)
    uint ul_kind = v_flags & 7u;
    if (in_cell && ul_kind != 0u) {
        float u_cov = 0.0;
        float t = max(pc.stroke, 1.0);
        if (ul_kind == 1u) {
            // Single
            if (v_local.y >= pc.underline_y && v_local.y < pc.underline_y + t) {
                u_cov = 1.0;
            }
        } else if (ul_kind == 2u) {
            // Double
            float y0 = max(pc.underline_y - t * 0.5, 0.0);
            float y1 = min(y0 + t * 2.0, ch - t);
            if ((v_local.y >= y0 && v_local.y < y0 + t) || (v_local.y >= y1 && v_local.y < y1 + t)) {
                u_cov = 1.0;
            }
        } else if (ul_kind == 3u) {
            // Curly wave
            float amp = max(1.2, t * 1.1);
            float wave = sin(v_screen.x * (6.2831853 / max(cw, 4.0))) * amp;
            float dist = abs(v_local.y - (pc.underline_y + amp * 0.4 + wave)) - t * 0.5;
            u_cov = clamp(0.5 - dist, 0.0, 1.0);
        } else if (ul_kind == 4u) {
            // Dotted
            if (v_local.y >= pc.underline_y && v_local.y < pc.underline_y + t && mod(floor(v_screen.x), max(2.0, t * 2.0)) < t) {
                u_cov = 1.0;
            }
        } else if (ul_kind == 5u) {
            // Dashed
            if (v_local.y >= pc.underline_y && v_local.y < pc.underline_y + t && mod(v_local.x, max(4.0, cw * 0.5)) < cw * 0.3) {
                u_cov = 1.0;
            }
        }
        if (u_cov > 0.0) {
            float ua = v_ul.a * u_cov;
            acc = premul_over(vec4(v_ul.rgb * ua, ua), acc);
        }
    }

    // 2) Glyph bitmap
    bool has_glyph = (v_flags & 32u) != 0u;
    if (has_glyph) {
        vec2 gp = v_local - v_grect.xy;
        if (gp.x >= 0.0 && gp.x < v_uv.z && gp.y >= 0.0 && gp.y < v_uv.w) {
            bool is_color = (v_flags & 16u) != 0u;
            if (is_color) {
                vec2 sz = vec2(textureSize(color_atlas, 0));
                vec4 tex = texture(color_atlas, (v_uv.xy + gp) / sz);
                float a = tex.a * v_fg.a;
                acc = premul_over(vec4(tex.rgb * a, a), acc);
            } else {
                vec2 sz = vec2(textureSize(mono_atlas, 0));
                float cov = texture(mono_atlas, (v_uv.xy + gp) / sz).r;
                float a = v_fg.a * cov;
                acc = premul_over(vec4(v_fg.rgb * a, a), acc);
            }
        }
    }

    // 3) Strikethrough (above glyph)
    if (in_cell && (v_flags & 8u) != 0u) {
        float t = max(pc.stroke, 1.0);
        if (v_local.y >= pc.strike_y && v_local.y < pc.strike_y + t) {
            acc = premul_over(vec4(v_fg.rgb * v_fg.a, v_fg.a), acc);
        }
    }

    if (acc.a <= 0.0) {
        discard;
    }
    out_color = acc * clip_a;
}
