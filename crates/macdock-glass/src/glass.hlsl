// Variant A: Balanced Clear Optical Liquid Glass (52px Twin Capsules + Compact Glass Flyouts)
// Pass 1: Analytical SDF Glass Capsule (shadow + bevel refraction + light frost + Fresnel rim + cursor lens)
// Pass 2a: Batched SDF Primitives, Mipmapped App Icons (linear) & 1:1 Crisp System Icons (point)
// Pass 2b: Native DirectWrite ClearType RGB Dual-Source Subpixel Text (point-sampled, zero blur)

cbuffer PlateCB : register(b0) {
    float2 win_size;      // swap chain dimensions in px
    float2 plate_pos;     // glass capsule top-left in local window px
    float2 plate_size;    // glass capsule width, height in px
    float  plate_radius;  // corner radius in px
    float  dpi;           // monitor DPI scale
    float4 tint_rgba;     // adaptive glass tint (r, g, b, mix_alpha)
    float2 lens_pos;      // cursor focus in local window px
    float  lens_power;    // 0..1 active moving lens strength
    float  plate_alpha;   // 0..1 overall opacity
    float4 bd_xform;      // (win_origin_x - strip_ox, win_origin_y - strip_oy, 1/strip_w, 1/strip_h)
    float  has_backdrop;  // 1.0 when backdrop SRV is bound
    float  dark_mode;     // 1.0 dark wallpaper/theme, 0.0 light wallpaper/theme
    float  frost_strength;// 0.0 = crystal clear, 1.0 = stronger flyout clarity veil
    float  bevel_scale;   // optical bevel intensity multiplier (1.0 default)
    float  shadow_scale;  // shadow spread multiplier (1.0 default, smaller for compact pills)
    float  shadow_alpha;  // shadow opacity multiplier (1.0 default, subtler for tooltips)
    float2 _plate_pad;
};

Texture2D    tex0       : register(t0);
SamplerState smp_linear : register(s0);
SamplerState smp_point  : register(s1);

struct PlateVOut {
    float4 pos : SV_POSITION;
    float2 px  : TEXCOORD0;
};

PlateVOut vs_plate(uint vid : SV_VertexID) {
    float2 uv = float2((vid << 1) & 2, vid & 2);
    PlateVOut o;
    o.pos = float4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    o.px  = uv * win_size;
    return o;
}

float sq(float x) {
    return x * x;
}

float sd_rrect(float2 p, float2 half_sz, float r) {
    float2 q = abs(p) - half_sz + r;
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
}

// Balanced Clear Optical sampler: light micro-frost in the interior + chromatic rim dispersion
float3 sample_balanced_glass(float2 uv, float2 disp_uv, float disp_factor, float frost_px) {
    if (frost_px <= 0.15) {
        if (disp_factor <= 0.001) {
            return tex0.SampleLevel(smp_linear, saturate(uv), 0.0).rgb;
        }
        float cr = tex0.SampleLevel(smp_linear, saturate(uv + disp_uv), 0.0).r;
        float cg = tex0.SampleLevel(smp_linear, saturate(uv), 0.0).g;
        float cb = tex0.SampleLevel(smp_linear, saturate(uv - disp_uv), 0.0).b;
        return float3(cr, cg, cb);
    }

    float2 step_uv = float2(frost_px * bd_xform.z, frost_px * bd_xform.w);
    float3 acc = tex0.SampleLevel(smp_linear, saturate(uv), 0.0).rgb * 0.28;
    acc += tex0.SampleLevel(smp_linear, saturate(uv + float2( step_uv.x,  step_uv.y)), 0.0).rgb * 0.13;
    acc += tex0.SampleLevel(smp_linear, saturate(uv + float2(-step_uv.x,  step_uv.y)), 0.0).rgb * 0.13;
    acc += tex0.SampleLevel(smp_linear, saturate(uv + float2( step_uv.x, -step_uv.y)), 0.0).rgb * 0.13;
    acc += tex0.SampleLevel(smp_linear, saturate(uv + float2(-step_uv.x, -step_uv.y)), 0.0).rgb * 0.13;
    acc += tex0.SampleLevel(smp_linear, saturate(uv + float2( step_uv.x * 1.9, 0.0)), 0.0).rgb * 0.05;
    acc += tex0.SampleLevel(smp_linear, saturate(uv + float2(-step_uv.x * 1.9, 0.0)), 0.0).rgb * 0.05;
    acc += tex0.SampleLevel(smp_linear, saturate(uv + float2(0.0,  step_uv.y * 1.9)), 0.0).rgb * 0.05;
    acc += tex0.SampleLevel(smp_linear, saturate(uv + float2(0.0, -step_uv.y * 1.9)), 0.0).rgb * 0.05;

    if (disp_factor > 0.01) {
        float cr = tex0.SampleLevel(smp_linear, saturate(uv + disp_uv), 0.0).r;
        float cb = tex0.SampleLevel(smp_linear, saturate(uv - disp_uv), 0.0).b;
        acc.r = lerp(acc.r, cr, 0.35 * disp_factor);
        acc.b = lerp(acc.b, cb, 0.35 * disp_factor);
    }
    return acc;
}

float4 ps_plate(PlateVOut i) : SV_TARGET {
    // Negated positive comparisons also reject NaN inputs without propagating NaNs downstream.
    if (!(plate_alpha > 0.001) || !(plate_size.x > 1.0) || !(plate_size.y > 1.0)) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }

    float p_alpha = saturate(plate_alpha);
    float d_scale = clamp(dpi, 1.0, 8.0);
    float2 center = plate_pos + plate_size * 0.5;
    float2 half_sz = plate_size * 0.5;
    float2 p = i.px - center;
    float r = clamp(plate_radius, 0.0, min(half_sz.x, half_sz.y));
    float d = sd_rrect(p, half_sz, r);

    // 1. Soft grounded ambient shadow outside the capsule
    float sh_sc = clamp(shadow_scale, 0.0, 4.0);
    float sh_op = clamp(shadow_alpha, 0.0, 4.0);
    float sh_max_d = 30.0 * d_scale * sh_sc;
    float sh_cutoff = max(sh_max_d + d_scale, 2.0 * d_scale);

    if (d > sh_cutoff) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }

    float shadow_a = 0.0;
    if (sh_sc > 0.001 && sh_op > 0.001) {
        float2 sp = p - float2(0.0, 4.0 * d_scale * sh_sc);
        float ds = sd_rrect(sp, half_sz, r);
        float sh_far  = exp(-max(ds, 0.0) / max(10.0 * d_scale * sh_sc, 1e-4)) * (dark_mode > 0.5 ? 0.36 : 0.22);
        float sh_near = exp(-max(d,  0.0) / max(2.6  * d_scale * sh_sc, 1e-4)) * (dark_mode > 0.5 ? 0.24 : 0.14);
        float sh_lo = 10.0 * d_scale * sh_sc;
        float sh_hi = max(sh_max_d, sh_lo + 1e-3);
        float sh_fade = 1.0 - smoothstep(sh_lo, sh_hi, d);
        shadow_a = saturate(sh_far + sh_near) * sh_fade * p_alpha * sh_op;
    }

    float aa = max(fwidth(d), 0.75);
    float inside = saturate(0.5 - d / aa);
    if (inside <= 0.001) {
        return float4(0.0, 0.0, 0.0, shadow_a);
    }

    // 2. Monotonic Liquid Glass rolled-edge bevel refraction (strictly non-folding so sharp text never barcodes)
    float bevel = clamp(bevel_scale, 0.35, 3.0);
    float band = max(clamp(min(plate_size.x, plate_size.y) * 0.22, 8.5 * d_scale, 15.0 * d_scale) * bevel, 1e-3);
    float depth_in = max(-d, 0.0);
    float e = saturate(1.0 - depth_in / band);
    float e2 = e * e;

    float2 q = abs(p) - half_sz + r;
    float2 n_grad = (q.x > 0.0 && q.y > 0.0)
        ? (q / max(length(q), 1e-6)) * sign(p)
        : (q.x > q.y ? float2(sign(p.x), 0.0) : float2(0.0, sign(p.y)));

    // Keep |d(pull)/d(depth)| < 0.55 everywhere so UV never folds or mirrors pixels into vertical streaks
    float refr_gain = lerp(0.24, 0.42, saturate((bevel - 0.5) * 1.6));
    float pull = band * refr_gain * e2 * (1.0 - 0.22 * e);
    float2 base_uv = (i.px + bd_xform.xy) * bd_xform.zw;
    float2 refr_px = -n_grad * pull;

    // 3. Interactive cursor liquid lens
    float lens_fall = 0.0;
    float2 lens_shift = float2(0.0, 0.0);
    float lp = saturate(lens_power);
    if (lp > 0.001) {
        float rad = max(115.0 * d_scale, 1.0);
        float2 ld = i.px - lens_pos;
        float u2 = dot(ld, ld) / (rad * rad);
        lens_fall = sq(saturate(1.0 - u2)) * lp;
        lens_shift = -ld * float2(0.06, 0.09) * lens_fall;
    }

    float2 sample_uv = base_uv + (refr_px + lens_shift) * bd_xform.zw;
    // Gentle chromatic dispersion on Dock/Tray; near-zero on bright text flyouts to prevent green/red fringes
    float disp_scale = (bevel > 0.85) ? 0.11 : 0.025;
    float disp_px = clamp(band * disp_scale, 0.35 * d_scale, 1.8 * d_scale) * (e2 * e);
    float2 disp_uv = n_grad * disp_px * bd_xform.zw;

    // 4. Physical rolled-edge Fresnel specular + top highlight lip
    float t = saturate(depth_in / band);
    float key = saturate(-n_grad.y * 0.86 - n_grad.x * 0.14);
    float glint = sq(sq(saturate(2.0 * n_grad.x * n_grad.y)));
    float lit = saturate(0.30 + 0.70 * key + 0.48 * glint);

    float crown  = sq(saturate(1.0 - t * 4.4));
    float trough = sq(saturate(1.0 - sq((t - 0.21) * 5.0)));
    float lip    = sq(saturate(1.0 - sq((t - 0.12) * 7.0)));
    float roll   = sq(saturate(1.0 - sq((t - 0.48) * 2.2)));

    float shine = crown * (0.045 + 0.34 * lit);
    float ret_light = lip * 0.125 * (1.0 - lit) + roll * (0.012 + 0.03 * lit);
    float extinction = trough * (0.078 - 0.025 * lit) + crown * 0.045 * (1.0 - lit);
    float gain = saturate(1.0 - shine - ret_light - extinction);
    float spec = shine + ret_light * 0.92;

    float v = saturate((i.px.y - plate_pos.y) / max(plate_size.y, 1.0));
    float u = saturate((i.px.x - plate_pos.x) / max(plate_size.x, 1.0));
    float edge_ring = exp(-sq((d + 0.65) / 0.56));
    float u_edge = abs(u * 2.0 - 1.0);
    float end_boost = 0.48 + 0.52 * (u_edge > 1e-6 ? pow(max(u_edge, 1e-6), 2.2) : 0.0);
    float top_bias = lerp(0.22, 1.0, saturate(-n_grad.y * 0.5 + 0.5));
    float corner_bounce = sq(saturate(abs(n_grad.x))) * 0.22;
    float lens_gleam = lens_fall * (0.12 + sq(saturate(1.0 - depth_in / (6.0 * d_scale))) * 0.32);
    float rim_spec = edge_ring * ((0.08 + 0.32 * top_bias + corner_bounce) * end_boost) + lens_gleam;

    float top_kiss = sq(saturate(1.0 - v * 5.0)) * (dark_mode > 0.5 ? 0.08 : 0.12);
    float outer_line = exp(-sq((d - 0.45) / 0.60)) * (dark_mode > 0.5 ? 0.18 : 0.32);
    float frost = saturate(frost_strength);

    if (has_backdrop > 0.5) {
        // When flyout backdrop is pre-smoothed (frost <= 0.20), single smooth bilinear sample = zero ghosting
        float frost_px = (frost <= 0.20)
            ? (frost * 1.2 * d_scale)
            : lerp(0.35, 3.2, frost) * d_scale;
        float3 bg = sample_balanced_glass(sample_uv, disp_uv, e, frost_px);

        float lum = dot(bg, float3(0.2126, 0.7152, 0.0722));
        bg = saturate(lerp(float3(lum, lum, lum), bg, 1.16));

        // Ultra-clear glass veil: keeps real behind-window tones glowing through cleanly
        float3 veil_rgb = dark_mode > 0.5 ? float3(0.06, 0.08, 0.14) : float3(0.99, 0.995, 1.0);
        float veil_a = dark_mode > 0.5
            ? lerp(0.10, 0.34, frost)
            : lerp(0.12, 0.34, frost);
        bg = lerp(bg, veil_rgb, veil_a);
        bg = lerp(bg, tint_rgba.rgb, saturate(tint_rgba.a));

        // Subtle refractive glass contour darkening right on the outer edge for clear separation on white windows
        float light_edge_cut = (dark_mode <= 0.5)
            ? exp(-sq((d + 0.20) / 0.85)) * 0.10
            : 0.0;

        float3 shoulder = max(bg - 0.78, 0.0) * max(1.0 - gain, 0.0) * 0.20;
        float3 glass_rgb = saturate(bg * gain + float3(spec, spec * 0.996, spec * 0.988) - shoulder);
        glass_rgb = saturate(glass_rgb + float3(1.0, 0.995, 0.99) * (rim_spec * 1.12 + top_kiss) - light_edge_cut);

        float final_a = inside * p_alpha + (1.0 - inside) * shadow_a;
        float3 premul = glass_rgb * (inside * p_alpha) * (1.0 - outer_line * 0.36);
        return float4(premul, final_a);
    } else {
        float3 fallback_rgb = dark_mode > 0.5 ? float3(0.14, 0.17, 0.24) : float3(0.94, 0.95, 0.97);
        float fill_a = lerp(0.58, 0.84, frost) * p_alpha;
        float3 rgb = saturate(fallback_rgb + float3(1.0, 1.0, 1.0) * (rim_spec * 0.8 + top_kiss));
        float final_a = inside * fill_a + (1.0 - inside) * shadow_a;
        return float4(rgb * (inside * fill_a), final_a);
    }
}

// ------------------------------------------------------------------ Pass 2a: Batched SDF & Textured Sprites

cbuffer SpriteCB : register(b1) {
    float2 s_win_size;
    float2 s_pad;
};

struct SpriteVIn {
    float2 pos    : POSITION;
    float2 uv     : TEXCOORD0;
    float4 color  : COLOR0;
    float4 params : TEXCOORD1; // (rect_w, rect_h, radius, border_px)
    float4 extra  : TEXCOORD2; // (mode: 0=SDF, 1=glow, 2=linear mip tex, 3=1:1 point tex; border_a; dim; unused)
};

struct SpriteVOut {
    float4 pos    : SV_POSITION;
    float2 uv     : TEXCOORD0;
    float4 color  : COLOR0;
    float4 params : TEXCOORD1;
    float4 extra  : TEXCOORD2;
};

SpriteVOut vs_sprite(SpriteVIn v) {
    SpriteVOut o;
    float2 safe_win = max(s_win_size, float2(1.0, 1.0));
    o.pos = float4(v.pos.x / safe_win.x * 2.0 - 1.0, 1.0 - v.pos.y / safe_win.y * 2.0, 0.0, 1.0);
    o.uv = v.uv;
    o.color = v.color;
    o.params = v.params;
    o.extra = v.extra;
    return o;
}

float4 ps_sprite(SpriteVOut i) : SV_TARGET {
    float mode = i.extra.x;
    if (mode > 2.5) {
        // Mode 3: 1:1 exact physical-pixel point-sampled crisp system icon (zero bilinear blur)
        float4 t = tex0.SampleLevel(smp_point, i.uv, 0.0);
        float dim = saturate(1.0 - i.extra.z);
        return float4(t.rgb * dim, t.a) * i.color.a;
    }
    if (mode > 1.5) {
        // Mode 2: Hardware-mipmapped premultiplied BGRA app icon (smooth hover scaling)
        float4 t = tex0.Sample(smp_linear, i.uv);
        float dim = saturate(1.0 - i.extra.z);
        return float4(t.rgb * dim, t.a) * i.color.a;
    }
    if (mode > 0.5) {
        // Mode 1: Soft radial hover / contact glow
        float2 p = i.uv * 2.0 - 1.0;
        float r2 = dot(p, p);
        float glow = exp(-r2 * 3.2) * saturate(1.0 - r2);
        float a = glow * i.color.a;
        return float4(i.color.rgb * a, a);
    }
    // Mode 0: Analytical SDF rounded rect / pill / circle with optional hairline border
    if (!(i.params.x > 0.0) || !(i.params.y > 0.0)) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }
    float2 sz = i.params.xy;
    float2 half_sz = sz * 0.5;
    float2 p = (i.uv - 0.5) * sz;
    float r = clamp(i.params.z, 0.0, min(half_sz.x, half_sz.y));
    float d = sd_rrect(p, half_sz, r);
    float aa = max(fwidth(d), 0.75);
    float inside = saturate(0.5 - d / aa);
    if (inside <= 0.001) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }
    float3 rgb = i.color.rgb;
    float a = i.color.a * inside;
    float border_w = i.params.w;
    float border_a = i.extra.y;
    if (border_w > 0.0 && border_a > 0.001) {
        float ring = saturate(1.0 - abs(d + border_w * 0.5) / max(border_w * 0.85, aa));
        rgb = lerp(rgb, float3(1.0, 1.0, 1.0), ring * border_a);
        a = max(a, ring * border_a * i.color.a);
    }
    return float4(rgb * a, a);
}

// ------------------------------------------------------------------ Pass 2b: DirectWrite ClearType RGB Dual-Source Text

struct CtOut {
    float4 src0 : SV_TARGET0;
    float4 src1 : SV_TARGET1;
};

CtOut ps_text_ct(SpriteVOut i) {
    CtOut o;
    float4 t = tex0.SampleLevel(smp_point, i.uv, 0.0);
    // Preserve 3x horizontal subpixel alignment while damping color fringing on neutral glass
    float3 cov_rgb = saturate(t.rgb);
    float  cov_gray = saturate(t.a);
    float3 cov = lerp(cov_rgb, cov_gray.xxx, 0.38);

    float3 fg = i.color.rgb;
    float fg_luma = dot(fg, float3(0.2126, 0.7152, 0.0722));
    float3 cov_dark  = pow(max(cov, 1e-6), 1.38) * step(1e-6, cov);
    float3 inv_cov   = saturate(1.0 - cov);
    float3 cov_light = 1.0 - pow(max(inv_cov, 1e-6), 1.52) * step(1e-6, inv_cov);
    float3 eff = lerp(cov_dark, cov_light, saturate(fg_luma)) * i.color.a;
    float eff_a = max(eff.r, max(eff.g, eff.b));

    o.src0 = float4(fg * eff, eff_a);
    o.src1 = float4(eff, eff_a);
    return o;
}
