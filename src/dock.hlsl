// MacDock GPU Shaders (Direct3D 11 + DirectComposition)
// Pass 1: Analytical Liquid Glass Dock Plate (SDF + shadow + bevel chromatic refraction + frosted blur + moving lens)
// Pass 2: Batched Sprites & Analytical SDF Primitives (mipmapped icons, contact glows, dots, badges, tooltip pill)

cbuffer PlateCB : register(b0) {
    float2 win_size;      // swap chain size in px
    float2 plate_pos;     // plate top-left in px
    float2 plate_size;    // plate width, height in px
    float  plate_radius;  // corner radius in px
    float  dpi;           // monitor scale factor
    float4 tint_rgba;     // optional user glass tint (r,g,b,a straight)
    float2 lens_pos;      // cursor liquid lens focus in px
    float  lens_power;    // 0..1 active moving lens strength
    float  plate_alpha;   // 0..1 overall glass visibility (fade/hide)
    float4 bd_xform;      // backdrop UV mapping: (offset_x, offset_y, inv_w, inv_h)
    float  has_backdrop;  // 1.0 if backdrop texture is bound, 0.0 fallback frosted dark glass
    float  dark_mode;     // 1.0 dark theme, 0.0 light theme
    float  vertical;      // 1.0 left/right dock, 0.0 bottom dock
    float  pad0;
};

Texture2D    tex0       : register(t0);
SamplerState smp_linear : register(s0);

struct PlateVOut {
    float4 pos : SV_POSITION;
    float2 px  : TEXCOORD0;
};

// Fullscreen triangle covering the swap chain (3 vertices, zero vertex buffer needed)
PlateVOut vs_plate(uint vid : SV_VertexID) {
    float2 uv = float2((vid << 1) & 2, vid & 2);
    PlateVOut o;
    o.pos = float4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    o.px  = uv * win_size;
    return o;
}

float sd_rrect(float2 p, float2 half_sz, float r) {
    float2 q = abs(p) - half_sz + r;
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
}

// Fast edge-bevel optical dispersion sampler on crisp 1:1 native backdrop (no frosted acrylic wash)
float3 sample_clear_glass(float2 uv, float2 disp_uv, float disp_strength) {
    if (disp_strength <= 0.001) {
        return tex0.SampleLevel(smp_linear, saturate(uv), 0.0).rgb;
    }
    float cr = tex0.SampleLevel(smp_linear, saturate(uv + disp_uv), 0.0).r;
    float cg = tex0.SampleLevel(smp_linear, saturate(uv), 0.0).g;
    float cb = tex0.SampleLevel(smp_linear, saturate(uv - disp_uv), 0.0).b;
    return float3(cr, cg, cb);
}

float4 ps_plate(PlateVOut i) : SV_TARGET {
    if (plate_alpha <= 0.001 || plate_size.x <= 1.0 || plate_size.y <= 1.0) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }
    float2 center = plate_pos + plate_size * 0.5;
    float2 half_sz = plate_size * 0.5;
    float2 p = i.px - center;
    float r = min(plate_radius, min(half_sz.x, half_sz.y));
    float d = sd_rrect(p, half_sz, r);

    // 1. Soft grounded ambient drop shadow outside the glass capsule (smooth outer fade, zero hard step)
    float2 sp = p - float2(0.0, (vertical > 0.5 ? 2.2 : 4.2) * dpi);
    float ds = sd_rrect(sp, half_sz, r);
    float sh_far  = exp(-max(ds, 0.0) / (10.5 * dpi)) * (vertical > 0.5 ? 0.18 : 0.30);
    float sh_near = exp(-max(d,  0.0) / (2.8 * dpi)) * (vertical > 0.5 ? 0.14 : 0.22);
    float sh_fade = smoothstep(34.0 * dpi, 16.0 * dpi, d);
    float shadow_a = saturate(sh_far + sh_near) * sh_fade * plate_alpha;

    if (d > 34.5 * dpi) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }

    float aa = max(fwidth(d), 0.75);
    float inside = saturate(0.5 - d / aa);
    if (inside <= 0.001) {
        return float4(0.0, 0.0, 0.0, shadow_a);
    }

    // 2. Apple macOS 26 Clear Liquid Glass: optically clear interior + curved refractive lens bevel
    float band = clamp(min(plate_size.x, plate_size.y) * 0.22, 8.5 * dpi, 15.5 * dpi);
    float depth_in = max(-d, 0.0);
    float e = saturate(1.0 - depth_in / band);
    float e2 = e * e;

    // Outward SDF normal along straight runs and rounded ends
    float2 q = abs(p) - half_sz + r;
    float2 n_grad = (q.x > 0.0 && q.y > 0.0)
        ? normalize(q) * sign(p)
        : (q.x > q.y ? float2(sign(p.x), 0.0) : float2(0.0, sign(p.y)));

    // Monotonic fold-free lens refraction pull (zero distortion in center, crisp optical bend at glass rim)
    float pull = band * e2 * (0.98 - 0.325 * e);
    float2 base_uv = (i.px - bd_xform.xy) * bd_xform.zw;
    float2 refr_px = -n_grad * pull;

    // 3. Interactive Cursor Liquid Moving Lens
    float lens_fall = 0.0;
    float2 lens_shift = float2(0.0, 0.0);
    if (lens_power > 0.001) {
        float rad = 115.0 * dpi;
        float2 ld = i.px - lens_pos;
        float u2 = dot(ld, ld) / (rad * rad);
        lens_fall = pow(saturate(1.0 - u2), 2.0) * lens_power;
        lens_shift = -ld * float2(0.08, 0.14) * lens_fall;
    }

    float2 sample_uv = base_uv + (refr_px + lens_shift) * bd_xform.zw;
    float disp_px = clamp(band * 0.11, 0.9 * dpi, 2.2 * dpi) * (e2 * e);
    float2 disp_uv = n_grad * disp_px * bd_xform.zw;

    // 4. Physical rolled-edge Clear Liquid Glass lighting (airy, crystal-light Fresnel bevel)
    float t = saturate(depth_in / band);
    float key = saturate(-n_grad.y * 0.85 - n_grad.x * 0.15);
    float glint = pow(saturate(2.0 * n_grad.x * n_grad.y), 4.0);
    float lit = saturate(0.28 + 0.72 * key + 0.52 * glint);

    float crown = pow(saturate(1.0 - t * 4.5), 2.0);
    float trough = pow(saturate(1.0 - pow((t - 0.20) * 5.2, 2.0)), 2.0);
    float lip = pow(saturate(1.0 - pow((t - 0.12) * 7.2, 2.0)), 2.0);
    float roll = pow(saturate(1.0 - pow((t - 0.48) * 2.2, 2.0)), 2.0);

    float shine = crown * (0.04 + 0.34 * lit);
    float ret_light = lip * 0.13 * (1.0 - lit) + roll * (0.01 + 0.032 * lit);
    float extinction = trough * (0.085 - 0.03 * lit) + crown * 0.05 * (1.0 - lit);
    float gain = saturate(1.0 - shine - ret_light - extinction);
    float spec = shine + ret_light * 0.94;

    // Directional Schlick-Fresnel glass rim: crisp physical-pixel 1px highlight aligned with gpu_ui.hlsl
    float v = saturate((i.px.y - plate_pos.y) / plate_size.y);
    float u = saturate((i.px.x - plate_pos.x) / plate_size.x);
    float edge_ring = exp(-pow((d + 0.65) / 0.55, 2.0));
    float end_boost = 0.42 + 0.58 * pow(abs(u * 2.0 - 1.0), 2.4);
    float top_bias = lerp(0.18, 1.0, saturate(-n_grad.y * 0.5 + 0.5));
    float corner_bounce = pow(saturate(abs(n_grad.x)), 2.0) * 0.24;
    float lens_gleam = lens_fall * pow(saturate(1.0 - depth_in / (5.5 * dpi)), 2.0) * (v < 0.5 ? 0.32 : 0.18);
    float rim_spec = edge_ring * ((0.06 + 0.28 * top_bias + corner_bounce) * end_boost) + lens_gleam;

    // Whisper of top specular glass curvature (zero acrylic fog in center)
    float top_kiss = pow(saturate(1.0 - v * 6.0), 2.0) * 0.035;
    float outer_line = exp(-pow((d - 0.40) / 0.55, 2.0)) * 0.13;

    if (has_backdrop > 0.5) {
        float3 bg = sample_clear_glass(sample_uv, disp_uv, e);
        // Very subtle optical clarity/vibrancy boost without washing out to white acrylic
        float lum = dot(bg, float3(0.2126, 0.7152, 0.0722));
        bg = saturate(lerp(float3(lum, lum, lum), bg, 1.06));

        // Optional user glass tint (zero when DockTint == "none")
        bg = lerp(bg, tint_rgba.rgb, tint_rgba.a);

        // Apply physical rolled-edge gain + specular + highlight shoulder preservation (keeps rim crisp on white wallpapers)
        float3 shoulder = max(bg - 0.72, 0.0) * max(1.0 - gain, 0.0) * 0.27;
        float3 glass_rgb = saturate(bg * gain + float3(spec, spec * 0.995, spec * 0.985) - shoulder);
        glass_rgb = saturate(glass_rgb + float3(1.0, 0.99, 0.97) * (rim_spec + top_kiss));

        float glass_a = plate_alpha;
        float final_a = inside * glass_a + (1.0 - inside) * shadow_a;
        float3 premul = glass_rgb * (inside * glass_a) * (1.0 - outer_line * 0.35);
        return float4(premul, final_a);
    } else {
        // Pure transparent glass fallback when no backdrop texture is available (zero opaque acrylic fill)
        float rim_a = saturate(rim_spec + spec * 0.85 + top_kiss + 0.08) * plate_alpha;
        float3 rim_rgb = lerp(float3(0.95, 0.97, 1.0), tint_rgba.rgb, tint_rgba.a);
        float final_a = inside * rim_a + (1.0 - inside) * shadow_a;
        return float4(rim_rgb * (inside * rim_a), final_a);
    }
}

// ------------------------------------------------------------------ Pass 2: Batched Sprites & SDF Primitives

cbuffer SpriteCB : register(b1) {
    float2 s_win_size;
    float2 s_pad;
};

struct SpriteVIn {
    float2 pos    : POSITION;    // screen px
    float2 uv     : TEXCOORD0;   // 0..1 quad UV
    float4 color  : COLOR0;      // straight RGBA
    float4 params : TEXCOORD1;   // (rect_w, rect_h, radius, border_px)
    float4 extra  : TEXCOORD2;   // (mode: 0=SDF rrect, 1=contact glow, 2=textured; border_alpha; dim; unused)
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
    o.pos = float4(v.pos.x / s_win_size.x * 2.0 - 1.0, 1.0 - v.pos.y / s_win_size.y * 2.0, 0.0, 1.0);
    o.uv = v.uv;
    o.color = v.color;
    o.params = v.params;
    o.extra = v.extra;
    return o;
}

float4 ps_sprite(SpriteVOut i) : SV_TARGET {
    float mode = i.extra.x;
    if (mode > 2.5) {
        // Mode 3: DirectWrite gamma-corrected grayscale text (Dock tooltip & badge numerals)
        float4 t = tex0.SampleLevel(smp_linear, i.uv, 0.0);
        float cov = saturate(t.a);
        float fg_luma = dot(i.color.rgb, float3(0.2126, 0.7152, 0.0722));
        float cov_dark  = pow(cov, 1.40);
        float cov_light = 1.0 - pow(1.0 - cov, 1.55);
        float eff = lerp(cov_dark, cov_light, saturate(fg_luma)) * i.color.a;
        return float4(i.color.rgb * eff, eff);
    }
    if (mode > 1.5) {
        // Mode 2: Hardware-mipmapped premultiplied BGRA texture (icons, wings)
        float4 t = tex0.Sample(smp_linear, i.uv);
        float dim = 1.0 - i.extra.z; // press darkening without washing alpha
        return float4(t.rgb * dim, t.a) * i.color.a;
    }
    if (mode > 0.5) {
        // Mode 1: Analytical Gaussian contact shadow + colored reflection aura under icon
        float2 p = i.uv * 2.0 - 1.0;
        float r2 = dot(p, p);
        float glow = exp(-r2 * 3.4) * saturate(1.0 - r2);
        float a = glow * i.color.a;
        return float4(i.color.rgb * a, a);
    }
    // Mode 0: Analytical SDF rounded rectangle / circle / pill with optional crisp hairline border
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
