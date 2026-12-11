fn blend_list(dst: vec4u, src: vec4u, opacity: u32) -> vec4u {
    let a = (((opacity & 65535u) * (src.a + 1u)) >> 8u) & 255u;
    if a == 255u || dst.a == 0u {
        return vec4u(src.rgb, a);
    }
    if a == 0u {
        return dst;
    }
    if dst.a == 255u {
        let rgb = vec3i(dst.rgb) + (((vec3i(src.rgb) - vec3i(dst.rgb)) * i32(a)) >> vec3u(8u));
        return vec4u(vec3u(rgb), 255u);
    }
    let overlap = (a * dst.a) >> 8u;
    let dw = ((256u - a) * dst.a) >> 8u;
    let sw = (((256u - dst.a) * a) >> 8u) + overlap;
    let out_alpha = (sw + dw) | 1u;
    let rgb = ((src.rgb * sw + dst.rgb * dw) * (65536u / out_alpha)) >> vec3u(16u);
    return vec4u(rgb, out_alpha);
}

fn blend_canvas(dst: vec4u, src: vec4u, mode: u32) -> vec4u {
    if mode >= 6u {
        return vec4u(dst.rgb, ((dst.a + 1u) * (src[mode - 6u] + 1u) - 1u) >> 8u);
    }
    if src.a == 0u {
        return dst;
    }
    if mode == 0u {
        return blend_list(dst, src, 255u);
    }
    var product: vec4u;
    switch mode {
        case 1u: { product = src * src.a + dst * 255u; }
        case 2u: { product = src * 255u + dst * (255u - src.a); }
        case 3u: { product = src * dst; }
        case 4u: { product = src * (vec4u(255u) - dst); }
        default: { product = dst * (src + vec4u(255u)); }
    }
    return min((product + vec4u(127u)) / vec4u(255u), vec4u(255u));
}

