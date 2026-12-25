// MacDock Unified GPU UI Shaders (Direct3D 11 + DirectComposition)
// Pass 0: Separable Gaussian Blur (vs_fs, ps_blur_x, ps_blur_y)
// Pass 1: Analytical Clear Liquid Glass / Frosted Panel / Solid Bar / Snip Dim (vs_plate, ps_plate)
// Pass 2: Batched 2D UI Primitives with Clip-Fade & Mipmapped Textures (vs_ui, ps_ui)

Texture2D    tex0       : register(t0);
SamplerState smp_linear : register(s0);
SamplerState smp_point  : register(s1);

// ------------------------------------------------------------------ Shared Helpers

float sd_rrect(float2 p, float2 half_sz, float r) {
    float2 q = abs(p) - half_sz + r;
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
}

float sd_segment(float2 p, float2 a, float2 b) {
    float2 pa = p - a;
    float2 ba = b - a;
    float denom = max(dot(ba, ba), 1e-6);
    float h = saturate(dot(pa, ba) / denom);
    return length(pa - ba * h);
}

float clip_alpha(float2 px, float4 cr, float4 cf) {
    if (px.x < cr.x || px.x >= cr.z || px.y < cr.y || px.y >= cr.w) {
        return 0.0;
    }
    float m = 1.0;
    if (cf.x > 0.001) {
        float u = saturate((px.y - cr.y) / cf.x);
        m *= u * u * (3.0 - 2.0 * u);
    }
    if (cf.y > 0.001) {
        float u = saturate((cr.w - px.y) / cf.y);
        m *= u * u * (3.0 - 2.0 * u);
    }
    if (cf.z > 0.001) {
        float u = saturate((px.x - cr.x) / cf.z);
        m *= u * u * (3.0 - 2.0 * u);
    }
    if (cf.w > 0.001) {
        float u = saturate((cr.z - px.x) / cf.w);
        m *= u * u * (3.0 - 2.0 * u);
    }
    return m;
}

// ------------------------------------------------------------------ Pass 0: Separable Gaussian Blur

cbuffer BlurCB : register(b0) {
    float2 texel_size;
    float2 blur_dir;
    float  sigma;
    float  clamp_edge;
    float2 blur_pad;
};

struct FsVOut {
    float4 pos : SV_POSITION;
    float2 uv  : TEXCOORD0;
};

FsVOut vs_fs(uint vid : SV_VertexID) {
    float2 uv = float2((vid << 1) & 2, vid & 2);
    FsVOut o;
    o.pos = float4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    o.uv = uv;
    return o;
}

float4 sample_blur_tap(float2 uv) {
    if (clamp_edge < 0.5) {
        if (uv.x < 0.0 || uv.x > 1.0 || uv.y < 0.0 || uv.y > 1.0) {
            return float4(0.0, 0.0, 0.0, 0.0);
        }
    }
    return tex0.SampleLevel(smp_linear, saturate(uv), 0.0);
}

float4 run_blur(float2 uv, float2 axis_dir) {
    float sig = max(sigma, 0.5);
    float2 step_uv = axis_dir * texel_size;
    float4 acc = float4(0.0, 0.0, 0.0, 0.0);
    float wsum = 0.0;
    float step_tex = max(length(axis_dir), 1.0);
    [unroll]
    for (int k = -8; k <= 8; k++) {
        float d = (float)k * step_tex;
        float w = exp(-0.5 * (d * d) / (sig * sig));
        acc += sample_blur_tap(uv + step_uv * (float)k) * w;
        wsum += w;
    }
    return acc / max(wsum, 1e-5);
}

float4 ps_blur_x(FsVOut i) : SV_TARGET {
    return run_blur(i.uv, float2(blur_dir.x, 0.0));
}

float4 ps_blur_y(FsVOut i) : SV_TARGET {
    return run_blur(i.uv, float2(0.0, blur_dir.y));
}

// ------------------------------------------------------------------ Pass 1: Liquid Glass / Frosted Panel / Solid Bar

cbuffer PlateCB : register(b0) {
    float2 p_win_size;
    float2 plate_pos;
    float2 plate_size;
    float  plate_radius;
    float  p_dpi;
    float4 p_tint_rgba;
    float2 lens_pos;
    float  lens_radius;
    float  lens_alpha;
    float4 bd_xform;
    float2 p_anchor;
    float  p_scale;
    float  p_opacity;
    float  p_style;       // 0=ClearLight, 1=ClearDark, 2=FrostedPanel, 3=SolidBar, 4=SnipDim
    float  has_backdrop;
    float  solid_mix;
    float  bevel_band;
    float  shadow_alpha;
    float  shadow_radius;
    float  shadow_drop;
    float  rim_alpha;
    float4 p_clip_rect;
    float4 p_clip_fade;
    float4 p_snip_rect;
    float4 p_lens_color;  // (r, g, b, rim_alpha)
};

struct PlateVOut {
    float4 pos      : SV_POSITION;
    float2 local_px : TEXCOORD0;
};

PlateVOut vs_plate(uint vid : SV_VertexID) {
    static const float2 k_quad[6] = {
        float2(0.0, 0.0), float2(1.0, 0.0), float2(1.0, 1.0),
        float2(0.0, 0.0), float2(1.0, 1.0), float2(0.0, 1.0)
    };
    float2 corner = k_quad[vid];
    float2 min_p;
    float2 max_p;
    if (p_style > 3.5) {
        min_p = float2(0.0, 0.0);
        max_p = p_win_size;
    } else if (p_style > 2.5) {
        min_p = plate_pos - 2.0;
        max_p = plate_pos + plate_size + 2.0;
    } else {
        float pad = shadow_radius * 2.5 + abs(shadow_drop) + 8.0 * max(p_dpi, 1.0);
        min_p = plate_pos - pad;
        max_p = plate_pos + plate_size + pad;
    }
    float2 local_px = lerp(min_p, max_p, corner);
    float2 zoomed = (local_px - p_anchor) * p_scale + p_anchor;
    PlateVOut o;
    o.pos = float4(zoomed.x / p_win_size.x * 2.0 - 1.0, 1.0 - zoomed.y / p_win_size.y * 2.0, 0.0, 1.0);
    o.local_px = local_px;
    return o;
}

float3 sample_glass_dispersed(float2 uv, float2 disp_uv, float strength) {
    if (strength <= 0.001) {
        return tex0.SampleLevel(smp_linear, saturate(uv), 0.0).rgb;
    }
    float cr = tex0.SampleLevel(smp_linear, saturate(uv + disp_uv), 0.0).r;
    float cg = tex0.SampleLevel(smp_linear, saturate(uv), 0.0).g;
    float cb = tex0.SampleLevel(smp_linear, saturate(uv - disp_uv), 0.0).b;
    return float3(cr, cg, cb);
}

float4 ps_plate(PlateVOut i) : SV_TARGET {
    if (p_opacity <= 0.001) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }
    float cm = clip_alpha(i.local_px, p_clip_rect, p_clip_fade);
    if (cm <= 0.001) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }

    // Snip single-texture mode
    if (p_style > 3.5) {
        float2 uv = (i.local_px - bd_xform.xy) * bd_xform.zw;
        float3 col = tex0.SampleLevel(smp_linear, saturate(uv), 0.0).rgb;
        bool inside_sel = p_snip_rect.z > p_snip_rect.x && p_snip_rect.w > p_snip_rect.y
            && i.local_px.x >= p_snip_rect.x && i.local_px.x < p_snip_rect.z
            && i.local_px.y >= p_snip_rect.y && i.local_px.y < p_snip_rect.w;
        float mult = inside_sel ? 1.0 : bevel_band; // bevel_band holds dim_factor in SnipDim mode
        float a = p_opacity * cm;
        return float4(col * mult * a, a);
    }

    if (plate_size.x <= 0.5 || plate_size.y <= 0.5) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }

    float dpi = max(p_dpi, 1.0);
    float2 center = plate_pos + plate_size * 0.5;
    float2 half_sz = plate_size * 0.5;
    float2 p = i.local_px - center;
    float r = min(plate_radius, min(half_sz.x, half_sz.y));
    float d = sd_rrect(p, half_sz, r);
    float aa = max(fwidth(d), 0.75);
    float inside = saturate(0.5 - d / aa);

    // SolidBar / MenuBar mode
    if (p_style > 2.5) {
        if (inside <= 0.001) {
            return float4(0.0, 0.0, 0.0, 0.0);
        }
        float a = max(p_tint_rgba.a * solid_mix, 1.0 / 255.0) * inside * p_opacity * cm;
        float3 rgb = p_tint_rgba.rgb * solid_mix;
        if (lens_alpha > 0.001 && lens_radius > 1.0) {
            float dist = length(i.local_px - lens_pos);
            float u = saturate(dist / lens_radius);
            float fall = (1.0 - u) * (1.0 - u);
            rgb = saturate(rgb + p_lens_color.rgb * (fall * lens_alpha));
        }
        return float4(rgb * a, a);
    }

    // Crisp downward-biased Gaussian ambient + contact shadow (no upward fog pooling between cards)
    float sh_a = 0.0;
    if (shadow_alpha > 0.001 && shadow_radius > 0.1) {
        float2 sp = p - float2(0.0, shadow_drop);
        float2 sp_near = p - float2(0.0, shadow_drop * 0.45);
        float ds = sd_rrect(sp, half_sz, r);
        float dn = sd_rrect(sp_near, half_sz, r);
        float sig_far = max(shadow_radius * 0.56, 1.0);
        float sig_near = 1.6 * dpi;
        float d_far = max(ds, 0.0);
        float d_near = max(dn, 0.0);
        float sh_far = exp(-0.5 * (d_far / sig_far) * (d_far / sig_far)) * shadow_alpha;
        float sh_near = exp(-0.5 * (d_near / sig_near) * (d_near / sig_near)) * shadow_alpha * 0.30;
        sh_a = saturate(sh_far + sh_near);
    }

    if (inside <= 0.001) {
        return float4(0.0, 0.0, 0.0, sh_a * p_opacity * cm);
    }

    // Razor-sharp Liquid Glass optical bevel: tight crystal rim without RGB chromatic blur
    float band = clamp(bevel_band * 0.58, 3.5 * dpi, 6.5 * dpi);
    float depth_in = max(-d, 0.0);
    float e = saturate(1.0 - depth_in / band);
    float e2 = e * e;

    float2 q = abs(p) - half_sz + r;
    float2 n_grad = (q.x > 0.0 && q.y > 0.0)
        ? normalize(q) * sign(p)
        : (q.x > q.y ? float2(sign(p.x), 0.0) : float2(0.0, sign(p.y)));

    float pull = band * e2 * (0.42 - 0.14 * e);
    float2 base_uv = (i.local_px - bd_xform.xy) * bd_xform.zw;
    float2 sample_uv = base_uv - n_grad * pull * bd_xform.zw;
    float2 disp_uv = float2(0.0, 0.0);

    float v = saturate((i.local_px.y - plate_pos.y) / plate_size.y);
    float top_kiss = pow(saturate(1.0 - v * 4.5), 2.0);
    float key = saturate(-n_grad.y * 0.85 - n_grad.x * 0.15);
    float glint = pow(saturate(2.0 * n_grad.x * n_grad.y), 4.0);
    float lit = saturate(0.32 + 0.68 * key + 0.54 * glint);

    float3 glass_rgb;
    float glass_a = 1.0;

    if (p_style < 1.5) {
        // Clear Liquid Glass (0 = Light, 1 = Dark)
        bool light_mode = p_style < 0.5;
        float t = saturate(depth_in / band);
        float crown = pow(saturate(1.0 - t * 4.5), 2.0);
        float trough = pow(saturate(1.0 - pow((t - 0.22) * 5.0, 2.0)), 2.0);
        float lip = pow(saturate(1.0 - pow((t - 0.12) * 7.2, 2.0)), 2.0);
        float roll = pow(saturate(1.0 - pow((t - 0.48) * 2.2, 2.0)), 2.0);

        float shine = light_mode ? crown * (0.025 + 0.14 * lit) : crown * (0.035 + 0.26 * lit);
        float ret = light_mode
            ? (lip * 0.05 * (1.0 - lit) + roll * (0.006 + 0.015 * lit))
            : (lip * 0.09 * (1.0 - lit) + roll * (0.008 + 0.024 * lit));
        float ext = light_mode
            ? (trough * (0.028 - 0.012 * lit) + crown * 0.015 * (1.0 - lit))
            : (trough * (0.068 - 0.024 * lit) + crown * 0.035 * (1.0 - lit));
        float gain = saturate(1.0 - shine - ret - ext);
        float spec = shine + ret * (light_mode ? 0.97 : 0.95);

        float3 bg = (has_backdrop > 0.5)
            ? tex0.SampleLevel(smp_linear, saturate(sample_uv), 0.0).rgb
            : (light_mode ? float3(0.88, 0.90, 0.94) : float3(0.16, 0.17, 0.20));

        float lum = dot(bg, float3(0.2126, 0.7152, 0.0722));
        float sat = light_mode ? 1.06 : 1.10;
        bg = saturate(lerp(float3(lum, lum, lum), bg, sat));

        if (light_mode) {
            float glaze = 0.78 + 0.08 * top_kiss;
            bg = bg * (1.0 - glaze) + glaze;
        } else {
            float veil = 0.30;
            bg = saturate(bg * (1.0 - veil) + float3(16.0 / 255.0, 20.0 / 255.0, 30.0 / 255.0) * veil + top_kiss * 0.08);
        }
        bg = lerp(bg, p_tint_rgba.rgb, p_tint_rgba.a);
        glass_rgb = saturate(bg * gain + float3(spec, spec * 0.995, spec * 0.985));

        // 1-physical-pixel razor-sharp directional Schlick-Fresnel glass rim
        float u = saturate((i.local_px.x - plate_pos.x) / plate_size.x);
        float diag = saturate(1.0 - abs(0.55 - (u * 0.42 + v * 0.58)) * 1.7);
        float inner_ring = exp(-pow((d + 0.65) / 0.55, 2.0));
        float outer_ring = exp(-pow((d + 0.18) / 0.45, 2.0));
        float fresnel = inner_ring * (0.28 + 0.68 * diag) * rim_alpha;
        float3 rim_col = light_mode ? float3(1.0, 0.998, 0.995) : float3(1.0, 0.98, 0.96);
        glass_rgb = lerp(glass_rgb, rim_col, saturate(fresnel));
        if (light_mode) {
            glass_rgb = lerp(glass_rgb, float3(15.0 / 255.0, 23.0 / 255.0, 42.0 / 255.0), outer_ring * 0.13);
        } else {
            glass_rgb *= (1.0 - outer_ring * 0.20);
        }
    } else {
        // Style 2: FrostedPanel (Launchpad / Spotlight / Menu dark glass)
        float t = saturate(depth_in / band);
        float crown = pow(saturate(1.0 - t * 4.1), 2.0);
        float trough = pow(saturate(1.0 - pow((t - 0.27) * 4.4, 2.0)), 2.0);
        float lip = pow(saturate(1.0 - pow((t - 0.14) * 7.1, 2.0)), 2.0);
        float roll = pow(saturate(1.0 - pow((t - 0.49) * 2.15, 2.0)), 2.0);
        float shine = crown * (0.065 + 0.51 * lit);
        float ret_light = lip * 0.26 * (1.0 - lit) + roll * (0.015 + 0.055 * lit);
        float ext = trough * (0.25 - 0.09 * lit) + crown * 0.15 * (1.0 - lit);
        float gain = saturate(1.0 - shine - ret_light - ext);
        float spec = shine + ret_light * 0.94;

        float3 bg = (has_backdrop > 0.5)
            ? sample_glass_dispersed(sample_uv, disp_uv, e)
            : float3(0.18, 0.17, 0.17);
        float luma = dot(bg, float3(0.2126, 0.7152, 0.0722));
        float comp_gain = (112.0 / 255.0) / ((100.0 / 255.0) + luma);
        bg = saturate(max(bg * 1.3 - luma * 0.3, 0.0) * comp_gain + float3(7.0 / 255.0, 8.0 / 255.0, 12.0 / 255.0));
        bg = lerp(bg, p_tint_rgba.rgb, p_tint_rgba.a);

        float3 shoulder = max(bg - 0.70, 0.0) * max(1.0 - gain, 0.0) * 0.27;
        glass_rgb = saturate(bg * gain + float3(spec, spec * 0.99, spec * 0.97) - shoulder);

        // Diagonal subtle panel sheen + crisp 1px glass hairline
        float u = saturate((i.local_px.x - plate_pos.x) / plate_size.x);
        float sheen_diag = saturate((u + v) * 0.5);
        glass_rgb = saturate(glass_rgb + float3(0.08, 0.09, 0.11) * pow(1.0 - sheen_diag, 2.2));
        float ring = exp(-pow((d + 0.65) / 0.55, 2.0)) * rim_alpha;
        glass_rgb = saturate(glass_rgb + float3(0.95, 0.97, 1.0) * (ring * (0.32 + 0.52 * lit)));
    }

    // Optional cursor spotlight (glass_light) on plate
    if (lens_alpha > 0.001 && lens_radius > 1.0) {
        float ld = length(i.local_px - lens_pos);
        float u = saturate(ld / lens_radius);
        float fall = (1.0 - u) * (1.0 - u);
        float edge_ring = exp(-abs(d + 0.75 * dpi) / (1.05 * dpi));
        glass_rgb = saturate(glass_rgb + p_lens_color.rgb * (fall * lens_alpha + fall * edge_ring * p_lens_color.a));
    }

    float final_a = (inside * glass_a + (1.0 - inside) * sh_a) * p_opacity * cm;
    float3 premul = glass_rgb * (inside * glass_a * p_opacity * cm);
    return float4(premul, saturate(final_a));
}

// ------------------------------------------------------------------ Pass 2: Batched 2D UI Primitives

cbuffer UiCB : register(b1) {
    float2 u_win_size;
    float2 u_anchor;
    float  u_scale;
    float  u_opacity;
    float2 u_pad;
    float4 u_snip_rect;
};

struct UiVIn {
    float2 pos       : POSITION;
    float2 uv        : TEXCOORD0;
    float4 color     : COLOR0;
    float4 color2    : COLOR1;
    float4 params    : TEXCOORD1;
    float4 extra     : TEXCOORD2;
    float4 clip_rect : TEXCOORD3;
    float4 clip_fade : TEXCOORD4;
};

struct UiVOut {
    float4 pos       : SV_POSITION;
    float2 local_px  : TEXCOORD5;
    float2 uv        : TEXCOORD0;
    float4 color     : COLOR0;
    float4 color2    : COLOR1;
    float4 params    : TEXCOORD1;
    float4 extra     : TEXCOORD2;
    float4 clip_rect : TEXCOORD3;
    float4 clip_fade : TEXCOORD4;
};

UiVOut vs_ui(UiVIn v) {
    UiVOut o;
    float2 zoomed = (v.pos - u_anchor) * u_scale + u_anchor;
    o.pos = float4(zoomed.x / u_win_size.x * 2.0 - 1.0, 1.0 - zoomed.y / u_win_size.y * 2.0, 0.0, 1.0);
    o.local_px = v.pos;
    o.uv = v.uv;
    o.color = v.color;
    o.color2 = v.color2;
    o.params = v.params;
    o.extra = v.extra;
    o.clip_rect = v.clip_rect;
    o.clip_fade = v.clip_fade;
    return o;
}

float4 ps_ui(UiVOut i) : SV_TARGET {
    if (u_opacity <= 0.001) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }
    float cm = clip_alpha(i.local_px, i.clip_rect, i.clip_fade) * u_opacity;
    if (cm <= 0.001) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }

    float mode = i.extra.x;

    // Mode 4: TexturedQuad (mipmapped icon or cached text/glyph mask)
    if (mode > 3.5 && mode < 4.5) {
        float4 t = tex0.Sample(smp_linear, i.uv);
        float dim = 1.0 - i.extra.y;
        float a = t.a * i.color.a * cm;
        float3 rgb = t.rgb * i.color.rgb * (i.color.a * dim * cm);
        return float4(rgb, a);
    }

    // Mode 5: RoundedImageQuad (texture clipped to SDF rounded rect via extra.yz = p - clip_center)
    if (mode > 4.5 && mode < 5.5) {
        float2 half_sz = i.params.xy * 0.5;
        float r = min(i.params.z, min(half_sz.x, half_sz.y));
        float d = sd_rrect(i.extra.yz, half_sz, r);
        float aa = max(fwidth(d), 0.75);
        float inside = saturate(0.5 - d / aa);
        if (inside <= 0.001) {
            return float4(0.0, 0.0, 0.0, 0.0);
        }
        float4 t = tex0.Sample(smp_linear, i.uv);
        float k = inside * i.color.a * cm;
        return float4(t.rgb * i.color.rgb * k, t.a * k);
    }

    // Mode 6: SnipQuad (1:1 crisp pixels inside u_snip_rect, dimmed outside)
    if (mode > 5.5 && mode < 6.5) {
        float4 t = tex0.SampleLevel(smp_point, i.uv, 0.0);
        bool inside_sel = u_snip_rect.z > u_snip_rect.x && u_snip_rect.w > u_snip_rect.y
            && i.local_px.x >= u_snip_rect.x && i.local_px.x < u_snip_rect.z
            && i.local_px.y >= u_snip_rect.y && i.local_px.y < u_snip_rect.w;
        float mult = inside_sel ? 1.0 : i.extra.y;
        return float4(t.rgb * mult * cm, cm);
    }

    // Mode 7: DirectWrite Gamma-Corrected Grayscale Text / Crisp Symbol Glyph (Point 1:1 when unzoomed)
    if (mode > 6.5 && mode < 7.5) {
        float4 t = (abs(u_scale - 1.0) < 0.001)
            ? tex0.SampleLevel(smp_point, i.uv, 0.0)
            : tex0.Sample(smp_linear, i.uv);
        float cov = saturate(t.a);
        float fg_luma = dot(i.color.rgb, float3(0.2126, 0.7152, 0.0722));
        float cov_dark  = pow(cov, 1.40);
        float cov_light = 1.0 - pow(1.0 - cov, 1.55);
        float eff = lerp(cov_dark, cov_light, saturate(fg_luma)) * i.color.a * cm;
        return float4(i.color.rgb * eff, eff);
    }

    // Mode 8: 1:1 Crisp Point-Sampled Premultiplied Texture (pixel-aligned icons & vector marks)
    if (mode > 7.5) {
        float4 t = (abs(u_scale - 1.0) < 0.001)
            ? tex0.SampleLevel(smp_point, i.uv, 0.0)
            : tex0.Sample(smp_linear, i.uv);
        float a = t.a * i.color.a * cm;
        float3 rgb = t.rgb * i.color.rgb * (i.color.a * cm);
        return float4(rgb, a);
    }

    // Mode 1: Anti-aliased rounded-cap Line segment
    if (mode > 0.5 && mode < 1.5) {
        float2 half_vec = i.params.xy;
        float hw = max(i.params.z, 0.35);
        float d = sd_segment(i.uv, -half_vec, half_vec) - hw;
        float aa = max(fwidth(d), 0.75);
        float cov = saturate(0.5 - d / aa);
        float a = i.color.a * cov * cm;
        return float4(i.color.rgb * a, a);
    }

    // Mode 3: GlassLight radial spotlight inside rounded rect + rim
    if (mode > 2.5 && mode < 3.5) {
        float2 sz = i.params.xy;
        float2 half_sz = sz * 0.5;
        float2 p = (i.uv - 0.5) * sz;
        float r = min(i.params.z, min(half_sz.x, half_sz.y));
        float d = sd_rrect(p, half_sz, r);
        float aa = max(fwidth(d), 0.75);
        float inside = saturate(0.5 - d / aa);
        if (inside <= 0.001) {
            return float4(0.0, 0.0, 0.0, 0.0);
        }
        float rad = max(i.extra.w, 1.0);
        float u = saturate(length(p - i.extra.yz) / rad);
        float fall = (u < 0.46)
            ? lerp(1.0, 0.5, u / 0.46)
            : lerp(0.5, 0.0, (u - 0.46) / 0.54);
        float fill_a = i.color.a * fall * inside;
        float rim_w = max(i.params.w, 1.0);
        float ring = saturate(1.0 - abs(d + rim_w * 0.5) / max(rim_w * 0.85, aa));
        float rim_a = i.color2.a * fall * ring * inside;
        float3 premul = (i.color.rgb * fill_a + i.color2.rgb * rim_a) * cm;
        float out_a = saturate(fill_a + rim_a) * cm;
        return float4(min(premul, out_a), out_a);
    }

    // Mode 0 (RRect / Circle / Outline) & Mode 2 (GradientRRect)
    float2 sz = i.params.xy;
    float2 half_sz = sz * 0.5;
    float2 p = (i.uv - 0.5) * sz;
    float r = min(i.params.z, min(half_sz.x, half_sz.y));
    float d = sd_rrect(p, half_sz, r);
    float aa = max(fwidth(d), 0.75);
    float inside = saturate(0.5 - d / aa);
    if (inside <= 0.001) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }

    float4 fill_col = (mode > 1.5 && mode < 2.5)
        ? lerp(i.color, i.color2, saturate(i.extra.y))
        : i.color;

    float3 premul = fill_col.rgb * (fill_col.a * inside);
    float out_a = fill_col.a * inside;

    float border_w = i.params.w;
    if (mode < 1.5 && border_w > 0.001 && i.color2.a > 0.001) {
        float ring = min(inside, saturate(0.5 + (d + border_w) / aa));
        float ba = i.color2.a * ring;
        // Composite border over fill (premultiplied source-over)
        premul = i.color2.rgb * ba + premul * (1.0 - ba);
        out_a = ba + out_a * (1.0 - ba);
    }

    return float4(premul * cm, out_a * cm);
}

// ------------------------------------------------------------------ Pass 2b: DirectWrite ClearType RGB Dual-Source Blending

struct CtOut {
    float4 src0 : SV_TARGET0;
    float4 src1 : SV_TARGET1;
};

CtOut ps_ui_ct(UiVOut i) {
    CtOut o;
    o.src0 = float4(0.0, 0.0, 0.0, 0.0);
    o.src1 = float4(0.0, 0.0, 0.0, 0.0);
    if (u_opacity <= 0.001) {
        return o;
    }
    float cm = clip_alpha(i.local_px, i.clip_rect, i.clip_fade) * u_opacity;
    if (cm <= 0.001) {
        return o;
    }
    float4 t = (abs(u_scale - 1.0) < 0.001)
        ? tex0.SampleLevel(smp_point, i.uv, 0.0)
        : tex0.Sample(smp_linear, i.uv);
    // Dampen subpixel RGB chroma spread toward grayscale coverage to eliminate red-orange/cyan
    // color fringing on high-contrast neutral dark-gray bars while preserving horizontal alignment.
    float3 cov_rgb = saturate(t.rgb);
    float cov_gray = saturate(t.a);
    float3 cov = lerp(cov_rgb, cov_gray.xxx, 0.42);
    float3 fg = i.color.rgb;
    float fg_luma = dot(fg, float3(0.2126, 0.7152, 0.0722));
    float3 cov_dark  = pow(cov, 1.40);
    float3 cov_light = 1.0 - pow(1.0 - cov, 1.55);
    float3 eff = lerp(cov_dark, cov_light, saturate(fg_luma)) * (i.color.a * cm);
    // Use max channel coverage for alpha so out_rgb <= out_a holds unconditionally for any dst_a <= 1.
    float eff_a = max(eff.r, max(eff.g, eff.b));
    o.src0 = float4(fg * eff, eff_a);
    o.src1 = float4(eff, eff_a);
    return o;
}
