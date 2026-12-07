#version 450

struct GpuCell {
    uint fg;
    uint bg;
    uint ul;
    uint flags;
    uint uv_xy;
    uint uv_wh;
    uint glyph_off;
    uint pad;
};

layout(std430, set = 0, binding = 0) readonly buffer Cells {
    GpuCell cells[];
};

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

layout(location = 0) out vec2 v_screen;
layout(location = 1) out vec2 v_local;
layout(location = 2) flat out vec4 v_fg;
layout(location = 3) flat out vec4 v_bg;
layout(location = 4) flat out vec4 v_ul;
layout(location = 5) flat out uint v_flags;
layout(location = 6) flat out vec4 v_uv;
layout(location = 7) flat out vec4 v_grect;

vec4 unpack_rgba(uint c) {
    return vec4(
        float(c & 0xffu),
        float((c >> 8u) & 0xffu),
        float((c >> 16u) & 0xffu),
        float((c >> 24u) & 0xffu)
    ) / 255.0;
}

int unpack_i16_lo(uint v) {
    int x = int(v & 0xffffu);
    return (x >= 32768) ? (x - 65536) : x;
}

int unpack_i16_hi(uint v) {
    int x = int((v >> 16u) & 0xffffu);
    return (x >= 32768) ? (x - 65536) : x;
}

void main() {
    uint idx = uint(gl_InstanceIndex);
    GpuCell cell = cells[idx];

    vec4 bg = unpack_rgba(cell.bg);
    uint ul_kind = cell.flags & 7u;
    bool has_strike = (cell.flags & 8u) != 0u;
    bool has_glyph = (cell.flags & 32u) != 0u;

    if (pc.pass_kind == 0u) {
        if (bg.a <= 0.0) {
            gl_Position = vec4(-2.0, -2.0, 0.0, 1.0);
            return;
        }
    } else {
        if (!has_glyph && ul_kind == 0u && !has_strike) {
            gl_Position = vec4(-2.0, -2.0, 0.0, 1.0);
            return;
        }
    }

    uint col = idx % pc.cols;
    uint row = idx / pc.cols;

    // Snap adjacent cell edges to whole physical pixels so backgrounds never seam.
    float cx0 = floor(pc.origin.x + float(col) * pc.cell_size.x + 0.5);
    float cx1 = floor(pc.origin.x + float(col + 1u) * pc.cell_size.x + 0.5);
    float cy0 = floor(pc.origin.y + float(row) * pc.cell_size.y + 0.5);
    float cy1 = floor(pc.origin.y + float(row + 1u) * pc.cell_size.y + 0.5);
    float cw = cx1 - cx0;
    float ch = cy1 - cy0;

    float ux = float(cell.uv_xy & 0xffffu);
    float uy = float((cell.uv_xy >> 16u) & 0xffffu);
    float uw = float(cell.uv_wh & 0xffffu);
    float uh = float((cell.uv_wh >> 16u) & 0xffffu);
    float gx = float(unpack_i16_lo(cell.glyph_off));
    float gy = float(unpack_i16_hi(cell.glyph_off));

    vec2 box_min = vec2(0.0, 0.0);
    vec2 box_max = vec2(cw, ch);
    if (pc.pass_kind != 0u && has_glyph) {
        box_min = min(box_min, vec2(gx, gy));
        box_max = max(box_max, vec2(gx + uw, gy + uh));
    }

    const vec2 CORNERS[6] = vec2[6](
        vec2(0.0, 0.0), vec2(1.0, 0.0), vec2(1.0, 1.0),
        vec2(0.0, 0.0), vec2(1.0, 1.0), vec2(0.0, 1.0)
    );
    vec2 k = CORNERS[gl_VertexIndex];
    vec2 local = mix(box_min, box_max, k);
    vec2 screen = vec2(cx0, cy0) + local;

    vec2 ndc = (screen / pc.viewport) * 2.0 - 1.0;
    gl_Position = vec4(ndc, 0.0, 1.0);

    v_screen = screen;
    v_local = local;
    v_fg = unpack_rgba(cell.fg);
    v_bg = bg;
    v_ul = unpack_rgba(cell.ul);
    v_flags = cell.flags;
    v_uv = vec4(ux, uy, uw, uh);
    v_grect = vec4(gx, gy, cw, ch);
}
