// IEEE-754 binary64 arithmetic implemented with integer words, least significant
// word first. Every arithmetic operation rounds once, nearest with ties to even.
// Intermediate values never pass through the device's f32 arithmetic units.
// NaNs are quieted and retain a source payload; invalid operations use a quiet
// canonical NaN. Signed zero, gradual underflow and overflow are represented.
struct F64 {
    lo: u32,
    hi: u32,
}

struct DParts {
    sign: u32,
    exponent: i32,
    significand: vec2<u32>,
}

fn dzero(sign: u32) -> F64 { return F64(0u, sign << 31u); }
fn dinfinity(sign: u32) -> F64 { return F64(0u, (sign << 31u) | 0x7ff00000u); }
fn dnan() -> F64 { return F64(0u, 0x7ff80000u); }
fn disnan(a: F64) -> bool {
    return (a.hi & 0x7ff00000u) == 0x7ff00000u && ((a.hi & 0xfffffu) | a.lo) != 0u;
}
fn disinf(a: F64) -> bool { return (a.hi & 0x7fffffffu) == 0x7ff00000u && a.lo == 0u; }
fn diszero(a: F64) -> bool { return ((a.hi & 0x7fffffffu) | a.lo) == 0u; }
fn dpropagate_nan(a: F64, b: F64) -> F64 {
    if disnan(a) { return F64(a.lo, a.hi | 0x80000u); }
    if disnan(b) { return F64(b.lo, b.hi | 0x80000u); }
    return dnan();
}
fn dneg(a: F64) -> F64 { return F64(a.lo, a.hi ^ 0x80000000u); }
fn dabs(a: F64) -> F64 { return F64(a.lo, a.hi & 0x7fffffffu); }

fn duiszero(a: vec2<u32>) -> bool { return (a.x | a.y) == 0u; }
fn dueq(a: vec2<u32>, b: vec2<u32>) -> bool { return all(a == b); }
fn dult(a: vec2<u32>, b: vec2<u32>) -> bool {
    return a.y < b.y || (a.y == b.y && a.x < b.x);
}
fn duadd(a: vec2<u32>, b: vec2<u32>) -> vec2<u32> {
    let low = a.x + b.x;
    return vec2<u32>(low, a.y + b.y + u32(low < a.x));
}
fn dusub(a: vec2<u32>, b: vec2<u32>) -> vec2<u32> {
    return vec2<u32>(a.x - b.x, a.y - b.y - u32(a.x < b.x));
}
fn dushl(a: vec2<u32>, distance: u32) -> vec2<u32> {
    if distance == 0u { return a; }
    if distance < 32u { return vec2<u32>(a.x << distance, (a.y << distance) | (a.x >> (32u - distance))); }
    if distance < 64u { return vec2<u32>(0u, a.x << (distance - 32u)); }
    return vec2<u32>(0u);
}
fn dushr(a: vec2<u32>, distance: u32) -> vec2<u32> {
    if distance == 0u { return a; }
    if distance < 32u { return vec2<u32>((a.x >> distance) | (a.y << (32u - distance)), a.y >> distance); }
    if distance < 64u { return vec2<u32>(a.y >> (distance - 32u), 0u); }
    return vec2<u32>(0u);
}
// The low bit records any discarded nonzero bit. This is sufficient for the
// final guard/round/sticky decision, including distances greater than 64.
fn dushr_jam(a: vec2<u32>, distance: u32) -> vec2<u32> {
    if distance == 0u { return a; }
    if distance < 32u {
        return vec2<u32>((a.x >> distance) | (a.y << (32u - distance)) | u32((a.x << (32u - distance)) != 0u), a.y >> distance);
    }
    if distance == 32u { return vec2<u32>(a.y | u32(a.x != 0u), 0u); }
    if distance < 64u {
        return vec2<u32>((a.y >> (distance - 32u)) | u32(a.x != 0u || (a.y << (64u - distance)) != 0u), 0u);
    }
    return vec2<u32>(u32(!duiszero(a)), 0u);
}
fn dumsb(a: vec2<u32>) -> i32 {
    if a.y != 0u { return i32(63u - countLeadingZeros(a.y)); }
    if a.x != 0u { return i32(31u - countLeadingZeros(a.x)); }
    return -1;
}
// Normalize even a subnormal operand before multiply/divide. Its exponent may
// then be negative; its leading significand bit is always bit 52.
fn dunpack(a: F64) -> DParts {
    var exponent = i32((a.hi >> 20u) & 0x7ffu);
    var significand = vec2<u32>(a.lo, a.hi & 0xfffffu);
    if exponent != 0 {
        significand.y |= 0x100000u;
    } else {
        exponent = 1;
        if !duiszero(significand) {
            let distance = 52 - dumsb(significand);
            significand = dushl(significand, u32(distance));
            exponent -= distance;
        }
    }
    return DParts(a.hi >> 31u, exponent, significand);
}
// Extended significands have three low rounding bits and a leading bit at 55.
// Normalize once, perform gradual underflow, then round the final binary64.
fn dround_pack(sign: u32, exponent_in: i32, extended_in: vec2<u32>) -> F64 {
    if duiszero(extended_in) { return dzero(sign); }
    var exponent = exponent_in;
    var extended = extended_in;
    let leading = dumsb(extended);
    if leading > 55 {
        extended = dushr_jam(extended, u32(leading - 55));
        exponent += leading - 55;
    } else if leading < 55 {
        extended = dushl(extended, u32(55 - leading));
        exponent -= 55 - leading;
    }
    if exponent <= 0 {
        extended = dushr_jam(extended, u32(1 - exponent));
        exponent = 1;
    }
    let rounding = extended.x & 7u;
    var significand = dushr(extended, 3u);
    if rounding > 4u || (rounding == 4u && (significand.x & 1u) != 0u) {
        significand = duadd(significand, vec2<u32>(1u, 0u));
    }
    if significand.y >= 0x200000u {
        significand = dushr(significand, 1u);
        exponent += 1;
    }
    if exponent >= 2047 { return dinfinity(sign); }
    var field = u32(exponent);
    if significand.y < 0x100000u { field = 0u; }
    return F64(significand.x, (sign << 31u) | (field << 20u) | (significand.y & 0xfffffu));
}

fn d32(a: f32) -> F64 {
    let bits = bitcast<u32>(a);
    let sign = bits >> 31u;
    let exponent = (bits >> 23u) & 255u;
    let fraction = bits & 0x7fffffu;
    if exponent == 255u {
        if fraction == 0u { return dinfinity(sign); }
        return F64(fraction << 29u, (sign << 31u) | 0x7ff80000u | (fraction >> 3u));
    }
    if exponent == 0u {
        if fraction == 0u { return dzero(sign); }
        let leading = 31u - countLeadingZeros(fraction);
        let significand = dushl(vec2<u32>(fraction, 0u), 52u - leading);
        return F64(significand.x, (sign << 31u) | ((leading + 874u) << 20u) | (significand.y & 0xfffffu));
    }
    return F64(fraction << 29u, (sign << 31u) | ((exponent + 896u) << 20u) | (fraction >> 3u));
}

fn dadd(a: F64, b: F64) -> F64 {
    if disnan(a) || disnan(b) { return dpropagate_nan(a, b); }
    if disinf(a) {
        if disinf(b) && (a.hi ^ b.hi) >> 31u != 0u { return dnan(); }
        return a;
    }
    if disinf(b) { return b; }
    if diszero(a) && diszero(b) { return dzero((a.hi & b.hi) >> 31u); }
    if diszero(a) { return b; }
    if diszero(b) { return a; }
    let left = dunpack(a);
    let right = dunpack(b);
    let exponent = max(left.exponent, right.exponent);
    let x = dushr_jam(dushl(left.significand, 3u), u32(exponent - left.exponent));
    let y = dushr_jam(dushl(right.significand, 3u), u32(exponent - right.exponent));
    if left.sign == right.sign { return dround_pack(left.sign, exponent, duadd(x, y)); }
    if dueq(x, y) { return dzero(0u); }
    if dult(x, y) { return dround_pack(right.sign, exponent, dusub(y, x)); }
    return dround_pack(left.sign, exponent, dusub(x, y));
}
fn dsub(a: F64, b: F64) -> F64 { return dadd(a, dneg(b)); }

// Four 16-bit limbs avoid any intermediate overflow in a 32-bit multiply.
// Each schoolbook sum is at most 65535^2 + 65535 + 65535 = 2^32 - 1.
fn dproduct_extended(a: vec2<u32>, b: vec2<u32>) -> vec2<u32> {
    let x = array<u32, 4>(a.x & 65535u, a.x >> 16u, a.y & 65535u, a.y >> 16u);
    let y = array<u32, 4>(b.x & 65535u, b.x >> 16u, b.y & 65535u, b.y >> 16u);
    var product: array<u32, 8>;
    for (var i = 0u; i < 4u; i += 1u) {
        var carry = 0u;
        for (var j = 0u; j < 4u; j += 1u) {
            let sum = x[i] * y[j] + product[i + j] + carry;
            product[i + j] = sum & 65535u;
            carry = sum >> 16u;
        }
        product[i + 4u] = carry;
    }
    let w0 = product[0] | (product[1] << 16u);
    let w1 = product[2] | (product[3] << 16u);
    let w2 = product[4] | (product[5] << 16u);
    let w3 = product[6] | (product[7] << 16u);
    // Product has 105 or 106 significant bits; shift by 49 so its leading
    // bit reaches 55 or 56, retaining every lower nonzero bit as sticky.
    return vec2<u32>((w1 >> 17u) | (w2 << 15u) | u32(w0 != 0u || (w1 & 0x1ffffu) != 0u),
                     (w2 >> 17u) | (w3 << 15u));
}
fn dmul(a: F64, b: F64) -> F64 {
    if disnan(a) || disnan(b) { return dpropagate_nan(a, b); }
    let sign = (a.hi ^ b.hi) >> 31u;
    if disinf(a) || disinf(b) {
        if diszero(a) || diszero(b) { return dnan(); }
        return dinfinity(sign);
    }
    if diszero(a) || diszero(b) { return dzero(sign); }
    let left = dunpack(a);
    let right = dunpack(b);
    return dround_pack(sign, left.exponent + right.exponent - 1023,
                       dproduct_extended(left.significand, right.significand));
}
fn ddiv(a: F64, b: F64) -> F64 {
    if disnan(a) || disnan(b) { return dpropagate_nan(a, b); }
    let sign = (a.hi ^ b.hi) >> 31u;
    if disinf(a) && disinf(b) { return dnan(); }
    if disinf(a) { return dinfinity(sign); }
    if disinf(b) { return dzero(sign); }
    if diszero(b) {
        if diszero(a) { return dnan(); }
        return dinfinity(sign);
    }
    if diszero(a) { return dzero(sign); }
    let left = dunpack(a);
    let right = dunpack(b);
    var exponent = left.exponent - right.exponent + 1023;
    var remainder = left.significand;
    if dult(remainder, right.significand) {
        remainder = dushl(remainder, 1u);
        exponent -= 1;
    }
    var quotient = vec2<u32>(0u);
    // Restoring division emits 53 significand bits plus guard/round/sticky.
    // The remainder stays below twice the 53-bit divisor.
    for (var bit = 55; bit >= 0; bit -= 1) {
        if !dult(remainder, right.significand) {
            remainder = dusub(remainder, right.significand);
            if bit < 32 { quotient.x |= 1u << u32(bit); }
            else { quotient.y |= 1u << u32(bit - 32); }
        }
        if bit != 0 { remainder = dushl(remainder, 1u); }
    }
    if !duiszero(remainder) { quotient.x |= 1u; }
    return dround_pack(sign, exponent, quotient);
}

fn deq(a: F64, b: F64) -> bool {
    if disnan(a) || disnan(b) { return false; }
    return (a.lo == b.lo && a.hi == b.hi) || (diszero(a) && diszero(b));
}
fn dlt(a: F64, b: F64) -> bool {
    if disnan(a) || disnan(b) || (diszero(a) && diszero(b)) { return false; }
    let sa = a.hi >> 31u;
    let sb = b.hi >> 31u;
    if sa != sb { return sa != 0u; }
    if sa != 0u { return dult(vec2<u32>(b.lo, b.hi), vec2<u32>(a.lo, a.hi)); }
    return dult(vec2<u32>(a.lo, a.hi), vec2<u32>(b.lo, b.hi));
}
fn dle(a: F64, b: F64) -> bool { return dlt(a, b) || deq(a, b); }

fn df32(a: F64) -> f32 {
    let sign = a.hi & 0x80000000u;
    if disnan(a) { return bitcast<f32>(sign | 0x7fc00000u | ((a.hi & 0xfffffu) << 3u) | (a.lo >> 29u)); }
    if disinf(a) { return bitcast<f32>(sign | 0x7f800000u); }
    if diszero(a) { return bitcast<f32>(sign); }
    let parts = dunpack(a);
    var exponent = parts.exponent - 896;
    var extended = dushr_jam(parts.significand, 26u);
    if exponent <= 0 {
        extended = dushr_jam(extended, u32(1 - exponent));
        exponent = 1;
    }
    let rounding = extended.x & 7u;
    var significand = extended.x >> 3u;
    if rounding > 4u || (rounding == 4u && (significand & 1u) != 0u) { significand += 1u; }
    if significand >= 0x1000000u {
        significand >>= 1u;
        exponent += 1;
    }
    if exponent >= 255 { return bitcast<f32>(sign | 0x7f800000u); }
    var field = u32(exponent);
    if significand < 0x800000u { field = 0u; }
    return bitcast<f32>(sign | (field << 23u) | (significand & 0x7fffffu));
}
// Rust's f64::floor() as i32 semantics: NaN -> 0, out-of-range values saturate.
fn dfloor_i32(a: F64) -> i32 {
    if disnan(a) || diszero(a) { return 0; }
    let sign = a.hi >> 31u;
    if disinf(a) {
        if sign != 0u { return -2147483647 - 1; }
        return 2147483647;
    }
    let parts = dunpack(a);
    let exponent = parts.exponent - 1023;
    if exponent < 0 { return -i32(sign); }
    if exponent >= 31 {
        if sign != 0u { return -2147483647 - 1; }
        return 2147483647;
    }
    let distance = u32(52 - exponent);
    let integer = dushr(parts.significand, distance);
    if sign == 0u { return i32(integer.x); }
    let fractional = !dueq(dushl(integer, distance), parts.significand);
    return -i32(integer.x) - i32(fractional);
}
