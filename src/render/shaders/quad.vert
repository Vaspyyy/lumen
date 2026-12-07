#version 450

struct GpuQuad {
    vec4 rect;    // x, y, w, h (physical px)
    vec4 clip;    // x0, y0, x1, y1 (physical px)
    uint color;
    uint color2;
    uint kind;    // 0=rect, 1=shadow, 2..8=SDF icons, 9=mono glyph, 10=color glyph, 11=hollow outline
    uint flags;   // bit 0 = gradient (kind 0), bit 1 = apply window rounded clip
    float p0;
    float p1;
    float p2;
    float p3;
};

layout(std430, set = 0, binding = 0) readonly buffer Quads {
    GpuQuad quads[];
};

layout(push_constant) uniform QuadPush {
    vec2 viewport;
    float corner_r;
    float pad;
    vec4 win_rect;
} pc;

layout(location = 0) out vec2 v_screen;
layout(location = 1) flat out vec4 v_rect;
layout(location = 2) flat out vec4 v_clip;
layout(location = 3) flat out vec4 v_color;
layout(location = 4) flat out vec4 v_color2;
layout(location = 5) flat out uint v_kind;
layout(location = 6) flat out uint v_flags;
layout(location = 7) flat out vec4 v_params;

vec4 unpack_rgba(uint c) {
    return vec4(
        float(c & 0xffu),
        float((c >> 8u) & 0xffu),
        float((c >> 16u) & 0xffu),
        float((c >> 24u) & 0xffu)
    ) / 255.0;
}

void main() {
    GpuQuad q = quads[gl_InstanceIndex];
    float expand = (q.kind == 1u) ? ceil(max(q.p0, 0.0) * 3.0) : 0.0;
    vec2 p_min = q.rect.xy - vec2(expand);
    vec2 p_max = q.rect.xy + q.rect.zw + vec2(expand);

    const vec2 CORNERS[6] = vec2[6](
        vec2(0.0, 0.0), vec2(1.0, 0.0), vec2(1.0, 1.0),
        vec2(0.0, 0.0), vec2(1.0, 1.0), vec2(0.0, 1.0)
    );
    vec2 screen = mix(p_min, p_max, CORNERS[gl_VertexIndex]);
    vec2 ndc = (screen / pc.viewport) * 2.0 - 1.0;
    gl_Position = vec4(ndc, 0.0, 1.0);

    v_screen = screen;
    v_rect = q.rect;
    v_clip = q.clip;
    v_color = unpack_rgba(q.color);
    v_color2 = unpack_rgba(q.color2);
    v_kind = q.kind;
    v_flags = q.flags;
    v_params = vec4(q.p0, q.p1, q.p2, q.p3);
}
