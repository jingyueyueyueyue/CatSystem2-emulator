//! Hash actual exported declarations, so stale C prototypes fail at JNI load.
const fn starts_at(source: &[u8], at: usize, prefix: &[u8]) -> bool {
    if source.len() - at < prefix.len() { return false; }
    let mut index = 0;
    while index < prefix.len() {
        if source[at + index] != prefix[index] { return false; }
        index += 1;
    }
    true
}

pub(crate) const fn text_hash(text: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    let mut index = 0;
    while index < text.len() {
        hash = (hash ^ text[index] as u64).wrapping_mul(0x100000001b3);
        index += 1;
    }
    hash
}

pub(crate) const fn exports_hash(source: &str) -> u64 {
    let source = source.as_bytes();
    let mut hash = 0xcbf29ce484222325u64;
    let mut index = 0;
    while index < source.len() {
        if starts_at(source, index, b"pub extern \"C\" fn cs2_android_")
            || starts_at(source, index, b"pub unsafe extern \"C\" fn cs2_android_")
        {
            while index < source.len() && source[index] != b'{' {
                if !source[index].is_ascii_whitespace() {
                    hash = (hash ^ source[index] as u64).wrapping_mul(0x100000001b3);
                }
                index += 1;
            }
            hash = (hash ^ b';' as u64).wrapping_mul(0x100000001b3);
        }
        index += 1;
    }
    hash
}

pub(crate) const EXPORTS: u64 = exports_hash(include_str!("lib.rs"));
pub(crate) const WIRE: u64 = text_hash(include_bytes!("../../../android/host_wire_schema.json"));

#[test]
fn signatures_include_same_width_type_changes_and_argument_order() {
    let base = exports_hash("pub extern \"C\" fn cs2_android_test(a:u32,b:i32)->i32 {");
    assert_eq!(base, exports_hash("pub extern \"C\" fn cs2_android_test(a: u32, b: i32) -> i32 {"));
    assert_ne!(base, exports_hash("pub extern \"C\" fn cs2_android_test(a:i32,b:i32)->i32 {"));
    assert_ne!(base, exports_hash("pub extern \"C\" fn cs2_android_test(b:i32,a:u32)->i32 {"));
}

#[test]
fn generated_c_header_hashes_match_the_actual_rust_exports_and_wire_schema() {
    let header = include_str!("../../../android/app/src/main/cpp/cs2_android_ffi.h");
    fn declared(header: &str, name: &str) -> u64 {
        let prefix = format!("#define {name} UINT64_C(0x");
        let digits = header.lines().find_map(|line| line.strip_prefix(&prefix))
            .and_then(|line| line.strip_suffix(')')).expect("generated signature macro");
        u64::from_str_radix(digits, 16).expect("generated hexadecimal signature")
    }
    assert_eq!(EXPORTS, declared(header, "CS2_ANDROID_EXPORTS_SIGNATURE"));
    assert_eq!(WIRE, declared(header, "CS2_ANDROID_WIRE_SIGNATURE"));
}
