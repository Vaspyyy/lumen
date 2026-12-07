#version 450

layout(set = 0, binding = 0) uniform sampler2D img_tex;

layout(push_constant) uniform ImagePush {
    vec2 viewport;
    float opacity;
    float corner_r;
    vec4 rect;
    vec4 clip;
    vec4 uv;
    vec4 win_rect;
} pc;

layout(location = 0) in vec2 v_screen;
layout(location = 1) in vec2 v_uv;

layout(location = 0) out vec4 out_color;

float rounded_clip(vec2 p, vec4 r, float rad) {
    if (rad <= 0.0) {
        return (p.x >= r.x && p.x <= r.z && p.y >= r.y && p.y <= r.w) ? 1.0 : 0.0;
    }
    vec2 c = 0.5 * (r.xy + r.zw);
    vec2 h = 0.5 * (r.zw - r.xy);
    vec2 q = abs(p - c) - (h - vec2(rad));
    float d = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - rad;
    return clamp(0.5 - d, 0.0, 1.0);
}

void main() {
    if (v_screen.x < pc.clip.x || v_screen.x > pc.clip.z || v_screen.y < pc.clip.y || v_screen.y > pc.clip.w) {
        discard;
    }
    float wclip = rounded_clip(v_screen, pc.win_rect, pc.corner_r);
    if (wclip <= 0.0) discard;
    vec4 tex = texture(img_tex, v_uv);
    float a = tex.a * pc.opacity * wclip;
    if (a <= 0.0) discard;
    out_color = vec4(tex.rgb * a, a);
}
