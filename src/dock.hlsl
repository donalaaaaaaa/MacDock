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

// Fast 5-tap GPU dual-pass frosted sample around uv
float3 sample_frost(float2 uv, float2 spread) {
    float3 c = tex0.SampleLevel(smp_linear, saturate(uv), 0.0).rgb * 0.36;
    c += tex0.SampleLevel(smp_linear, saturate(uv + float2( spread.x,  spread.y)), 0.0).rgb * 0.16;
    c += tex0.SampleLevel(smp_linear, saturate(uv + float2(-spread.x,  spread.y)), 0.0).rgb * 0.16;
    c += tex0.SampleLevel(smp_linear, saturate(uv + float2( spread.x, -spread.y)), 0.0).rgb * 0.16;
    c += tex0.SampleLevel(smp_linear, saturate(uv + float2(-spread.x, -spread.y)), 0.0).rgb * 0.16;
    return c;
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

    // 1. Analytical multi-layered soft drop shadow (outside plate)
    float2 sp = p - float2(0.0, (vertical > 0.5 ? 2.0 : 3.5) * dpi);
    float ds = sd_rrect(sp, half_sz, r);
    float sh_far  = exp(-max(ds, 0.0) / (9.5 * dpi)) * (vertical > 0.5 ? 0.16 : 0.24);
    float sh_near = exp(-max(d,  0.0) / (2.6 * dpi)) * (vertical > 0.5 ? 0.14 : 0.20);
    float shadow_a = saturate(sh_far + sh_near) * plate_alpha;

    // Early out far outside shadow bounds
    if (d > 28.0 * dpi) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }

    // Anti-aliased coverage for glass interior
    float aa = max(fwidth(d), 0.75);
    float inside = saturate(0.5 - d / aa);
    if (inside <= 0.001) {
        return float4(0.0, 0.0, 0.0, shadow_a);
    }

    // 2. Liquid Glass Edge Bevel & Refraction
    float band = clamp(min(plate_size.x, plate_size.y) * 0.22, 6.0 * dpi, 18.0 * dpi);
    float depth_in = max(-d, 0.0);
    float bevel = saturate(1.0 - depth_in / band);
    float bevel2 = bevel * bevel;

    // Outward SDF gradient for normal direction
    float2 q = abs(p) - half_sz + r;
    float2 n_grad = (q.x > 0.0 && q.y > 0.0)
        ? normalize(q) * sign(p)
        : (q.x > q.y ? float2(sign(p.x), 0.0) : float2(0.0, sign(p.y)));

    // Subtle inward refraction + chromatic dispersion along glass rim
    float2 base_uv = (i.px - bd_xform.xy) * bd_xform.zw;
    float2 refr_px = -n_grad * (bevel2 * 6.5 * dpi);

    // 3. Interactive Cursor Liquid Moving Lens
    float lens_fall = 0.0;
    float2 lens_shift = float2(0.0, 0.0);
    if (lens_power > 0.001) {
        float rad = 115.0 * dpi;
        float2 ld = i.px - lens_pos;
        float u2 = dot(ld, ld) / (rad * rad);
        lens_fall = pow(saturate(1.0 - u2), 2.0) * lens_power;
        lens_shift = -ld * float2(0.11, 0.18) * lens_fall;
    }

    float2 sample_uv = base_uv + (refr_px + lens_shift) * bd_xform.zw;
    float2 blur_spread = (1.6 * dpi) * bd_xform.zw;

    float3 glass_rgb;
    if (has_backdrop > 0.5) {
        float2 disp = n_grad * (bevel2 * 1.15 * dpi) * bd_xform.zw;
        float3 mid = sample_frost(sample_uv, blur_spread);
        float  cr  = tex0.SampleLevel(smp_linear, saturate(sample_uv + disp), 0.0).r;
        float  cb  = tex0.SampleLevel(smp_linear, saturate(sample_uv - disp), 0.0).b;
        glass_rgb  = lerp(mid, float3(cr, mid.g, cb), bevel2 * 0.42);
        // Subtle saturation & vibrancy lift (macOS Liquid Glass optical polish)
        float lum = dot(glass_rgb, float3(0.2126, 0.7152, 0.0722));
        glass_rgb = saturate(lerp(float3(lum, lum, lum), glass_rgb, 1.18));
    } else {
        glass_rgb = dark_mode > 0.5 ? float3(0.14, 0.15, 0.18) : float3(0.86, 0.88, 0.92);
    }

    // Soft glass body fill (adaptive contrast)
    float3 body = dark_mode > 0.5 ? float3(0.11, 0.12, 0.15) : float3(0.95, 0.96, 0.98);
    float body_mix = has_backdrop > 0.5 ? (dark_mode > 0.5 ? 0.20 : 0.16) : 0.78;
    glass_rgb = lerp(glass_rgb, body, body_mix);

    // Optional user glass tint
    glass_rgb = lerp(glass_rgb, tint_rgba.rgb, tint_rgba.a);

    // 4. Vertical sky sheen & Fresnel rim specular highlight
    float v = saturate((i.px.y - plate_pos.y) / plate_size.y);
    float top_sheen = pow(saturate(1.0 - v * 2.4), 2.0) * 0.12;
    float bot_bounce = pow(saturate((v - 0.65) / 0.35), 2.0) * 0.06;
    glass_rgb += float3(1.0, 0.99, 0.97) * top_sheen + float3(0.92, 0.95, 1.0) * bot_bounce;

    // Sharp 1.1px specular border (stronger along top & bottom edges, boosted by cursor lens)
    float edge_ring = exp(-abs(d + 0.65 * dpi) / (0.85 * dpi));
    float top_bias  = lerp(0.55, 1.0, saturate(-n_grad.y * 0.5 + 0.5));
    float lens_gleam = lens_fall * pow(saturate(1.0 - depth_in / (5.0 * dpi)), 2.0) * (v < 0.5 ? 0.36 : 0.22);
    float rim_strength = edge_ring * (0.28 + 0.22 * top_bias) + lens_gleam;
    glass_rgb = saturate(glass_rgb + float3(1.0, 0.98, 0.95) * rim_strength);

    // Subtle dark outer hairline for crisp edge separation on bright wallpapers
    float outer_line = exp(-abs(d - 0.45 * dpi) / (0.55 * dpi)) * 0.16;

    float glass_a = (has_backdrop > 0.5 ? 0.94 : 0.84) * plate_alpha;
    float final_a = inside * glass_a + (1.0 - inside) * shadow_a;
    float3 premul = glass_rgb * (inside * glass_a) * (1.0 - outer_line * 0.4);
    return float4(premul, final_a);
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
    if (mode > 1.5) {
        // Mode 2: Hardware-mipmapped premultiplied BGRA texture (icons, badges, tooltip text)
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
