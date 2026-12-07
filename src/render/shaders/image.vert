#version 450

layout(push_constant) uniform ImagePush {
    vec2 viewport;
    float opacity;
    float corner_r;
    vec4 rect;      // x, y, w, h (physical px)
    vec4 clip;      // x0, y0, x1, y1 (physical px)
    vec4 uv;        // u0, v0, u1, v1 (normalized 0..1)
    vec4 win_rect;  // rounded window clip rect (x0, y0, x1, y1)
} pc;

layout(location = 0) out vec2 v_screen;
layout(location = 1) out vec2 v_uv;

void main() {
    const vec2 CORNERS[6] = vec2[6](
        vec2(0.0, 0.0), vec2(1.0, 0.0), vec2(1.0, 1.0),
        vec2(0.0, 0.0), vec2(1.0, 1.0), vec2(0.0, 1.0)
    );
    vec2 k = CORNERS[gl_VertexIndex];
    vec2 screen = pc.rect.xy + pc.rect.zw * k;
    vec2 ndc = (screen / pc.viewport) * 2.0 - 1.0;
    gl_Position = vec4(ndc, 0.0, 1.0);
    v_screen = screen;
    v_uv = mix(pc.uv.xy, pc.uv.zw, k);
}
