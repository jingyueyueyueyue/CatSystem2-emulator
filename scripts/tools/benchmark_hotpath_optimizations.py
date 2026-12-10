"""Compare real core hot paths without launching games or retaining build caches.

Baseline sources, harnesses and logs are kept in archive/YYYY-MM/YYYYMMDD_...
Builds use a disposable ASCII directory and identical optimized profiles.
"""
from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import io
import json
import os
from pathlib import Path
import re
import shutil
import statistics
import subprocess
import tarfile
import time


ROOT = Path(__file__).resolve().parents[2]
CORE = ("formats", "script", "renderer")
VENDORS = ("fontdue-0.9.3", "lewton-0.10.2", "ttf-parser-0.21.1")


def default_target_root() -> Path:
    identity = hashlib.sha256(str(ROOT).casefold().encode("utf-8")).hexdigest()[:12]
    return Path(ROOT.anchor) / f"cs2-build-cache-{identity}"

RUST_HARNESS = r'''
use cs2_renderer::{Canvas, RgbaFrame};
use cs2_formats::HgFile;
use cs2_script::{KcsProgram, NullHost, Vm, FesProgram, FesInterpreter};
use cs2_script::expression::{eval_expression, ExpressionState};
use anyhow::Context;
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::VecDeque;
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

__LRU_MODULE__
__LOGGING_MODULE__
__ROUND2_MODULES__

struct Counter;
static TRACK: AtomicBool = AtomicBool::new(false);
static ALLOCS: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);
unsafe impl GlobalAlloc for Counter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if TRACK.load(Ordering::Relaxed) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        if TRACK.load(Ordering::Relaxed) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            BYTES.fetch_add(size as u64, Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, size) }
    }
}
#[global_allocator] static ALLOCATOR: Counter = Counter;

fn measure(name: &str, operations: u64, mut work: impl FnMut() -> u64,
    samples: usize, warmup: usize) {
    for _ in 0..warmup { black_box(work()); }
    for sample in 0..samples {
        let start = Instant::now();
        let checksum = black_box(work());
        let nanos = start.elapsed().as_nanos();
        println!("{{\"kind\":\"timing\",\"workload\":\"{name}\",\"sample\":{sample},\"operations\":{operations},\"elapsed_ns\":{nanos},\"checksum\":{checksum}}}");
    }
    ALLOCS.store(0, Ordering::Relaxed);
    BYTES.store(0, Ordering::Relaxed);
    TRACK.store(true, Ordering::Relaxed);
    let checksum = black_box(work());
    TRACK.store(false, Ordering::Relaxed);
    let allocations = ALLOCS.load(Ordering::Relaxed);
    let bytes = BYTES.load(Ordering::Relaxed);
    println!("{{\"kind\":\"allocation\",\"workload\":\"{name}\",\"operations\":{operations},\"allocations\":{allocations},\"allocated_bytes\":{bytes},\"checksum\":{checksum}}}");
}

fn main() {
    let args: Vec<_> = std::env::args().collect();
    let samples = args.get(1).unwrap().parse::<usize>().unwrap();
    let warmup = args.get(2).unwrap().parse::<usize>().unwrap();

    let mut canvas = Canvas::new(1920, 1080).unwrap();
    for (index, byte) in canvas.pixels_mut().iter_mut().enumerate() {
        *byte = index.wrapping_mul(37).wrapping_add(11) as u8;
    }
    let snapshot = canvas.clone();
    assert_eq!(canvas.pixels(), snapshot.pixels());
    const COMPARES: u64 = 2048;
    measure("canvas_1080p_unchanged_compare", COMPARES, || {
        let mut checksum = 0;
        for _ in 0..COMPARES {
            let left = black_box(&canvas);
            let right = black_box(&snapshot);
            let equal = __CANVAS_COMPARE__;
            checksum += black_box(u64::from(equal));
        }
        checksum
    }, samples, warmup);

    const CODE: usize = 4096;
    const ROUNDS: usize = 256;
    let program = KcsProgram::from_code(&vec![0; CODE], Vec::new(), 64).unwrap();
    let mut vm = Vm::from_program(program).unwrap();
    let mut host = NullHost;
    measure("vm_single_instruction_nop", (CODE * ROUNDS) as u64, || {
        let mut checksum = 0;
        for _ in 0..ROUNDS {
            vm.instruction_pointer = 0;
            for _ in 0..CODE { black_box(vm.run(&mut host, black_box(1)).unwrap()); }
            checksum += vm.instruction_pointer as u64;
        }
        checksum
    }, samples, warmup);

    const LOANS: u64 = 256;
    let mut storage_vm = Vm::new();
    let mut external = vec![37u8; 1024 * 1024];
    measure("particle_external_storage_1mib", LOANS, || {
        let mut checksum = 0;
        for index in 0..LOANS {
            __EXTERNAL_ENTER__
            storage_vm.write(0x8000_0000, black_box(&[index as u8])).unwrap();
            __EXTERNAL_LEAVE__
            assert_eq!(external[0], index as u8);
            checksum += u64::from(black_box(external[0]));
        }
        checksum
    }, samples, warmup);

    const EXPRESSIONS: u64 = 200_000;
    let mut state = ExpressionState::new(2);
    measure("expression_repeated_dynamic_state", EXPRESSIONS, || {
        let mut checksum = 0u64;
        for index in 0..EXPRESSIONS {
            state.shared[0] = (index & 255) as i32;
            state.shared[1] = (index % 11) as i32;
            let value = eval_expression(black_box(b"#0=(#0+3)*2-#1"), &mut state).unwrap();
            assert_eq!(value, (((index & 255) as i32 + 3) * 2 - (index % 11) as i32));
            checksum = checksum.wrapping_add(value as u64);
        }
        checksum
    }, samples, warmup);

    const KEYS: usize = 2048;
    const TOUCHES: u64 = 50_000;
    let keys: Vec<String> = (0..KEYS).map(|index| format!("image/background_{index:04}.hg3:0")).collect();
    __LRU_SETUP__
    measure("image_recency_2048_entries", TOUCHES, || {
        for index in 0..TOUCHES {
            let key = black_box(&keys[(index as usize * 1543) % KEYS]);
            __LRU_TOUCH__
        }
        TOUCHES
    }, samples, warmup);

    let mut diagnostic = DiagnosticHost { frame: 1, capture_script_evidence: false, events: Vec::new() };
    let arguments = [37u8; 32];
    measure("native_evidence_disabled_32_argument_bytes", 100_000, || {
        for index in 0..100_000 {
            if index % 1000 == 0 { diagnostic.events.clear(); }
            black_box(&mut diagnostic).call_diag(black_box(710), black_box(&arguments));
        }
        black_box(&diagnostic.events);
        100_000
    }, samples, warmup);

__ROUND2_WORKLOADS__
}
'''

ROUND2_WORKLOADS = r'''
    let cache_names: Vec<String> = (0..2048).map(|index|
        format!("image/Background_{index:04}.hg3")).collect();
    let cache_ids: Vec<u32> = (0..2048).map(|index|
        match index % 3 { 0 => 0, 1 => u32::MAX, _ => i32::MIN as u32 }).collect();
    let mut cached_frames = std::collections::BTreeMap::new();
    let cache_frame = RgbaFrame::from_rgba8(1, 1, vec![17, 29, 43, 255]).unwrap();
    for (name, &id) in cache_names.iter().zip(&cache_ids) {
        cached_frames.insert(format!("{}:{}", name.to_ascii_uppercase(), id as i32), (4usize, cache_frame.clone()));
    }
    measure("image_cache_lookup_and_copy_2048_entries", 200_000, || {
        let mut checksum = 0;
        for index in 0..200_000usize {
            let slot = (index * 1543) % cache_names.len();
            let name = black_box(cache_names[slot].as_str());
            let id = black_box(cache_ids[slot]);
            let (_, frame) = __IMAGE_LOOKUP__;
            let frame = cache_copy(frame);
            assert_eq!(frame.metadata().canvas_size, [1, 1]);
            checksum += u64::from(black_box(frame.pixels()[0]));
            black_box(frame);
        }
        checksum
    }, samples, warmup);

    use std::io::Write;
    let mut alpha = vec![0; 256 * 256];
    for (index, value) in alpha.iter_mut().enumerate() { *value = index.wrapping_mul(37) as u8; }
    let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    zlib.write_all(&alpha).unwrap();
    let compressed = zlib.finish().unwrap();
    let mut hg_bytes = b"HG-3".to_vec();
    hg_bytes.extend([12u32, 0x300, 0, 0].into_iter().flat_map(u32::to_le_bytes));
    hg_bytes.extend_from_slice(b"stdinfo\0");
    hg_bytes.extend([56u32, 40, 256, 256, 32, 0, 0, 256, 256, 1, 0, 0]
        .into_iter().flat_map(u32::to_le_bytes));
    hg_bytes.extend_from_slice(b"img_al\0\0");
    hg_bytes.extend([0u32, 8 + compressed.len() as u32, compressed.len() as u32, 256 * 256]
        .into_iter().flat_map(u32::to_le_bytes));
    hg_bytes.extend(compressed);
    __HG_SETUP__
    measure("fes_hg_repeated_256x256_decode", 128, || {
        let mut checksum = 0;
        for _ in 0..128 {
            let decoded = __HG_DECODE__;
            let pixels = black_box(decoded.0.pixels());
            assert_eq!(pixels.len(), 256 * 256 * 4);
            checksum += pixels.len() as u64 + u64::from(pixels[3]);
            black_box(decoded);
        }
        checksum
    }, samples, warmup);

    measure("fes_hg_shared_source_256x256_decode", 128, || {
        let mut checksum = 0;
        for _ in 0..128 {
            let decoded = __HG_SHARED_DECODE__;
            let pixels = black_box(decoded.0.pixels());
            assert_eq!(pixels.len(), 256 * 256 * 4);
            checksum += pixels.len() as u64 + u64::from(pixels[3]);
            black_box(decoded);
        }
        checksum
    }, samples, warmup);

    __BGRA_SETUP__
    measure("window_unchanged_1080p_bgra_prepare", 128, || {
        let mut checksum = 0;
        for _ in 0..128 {
            let output = __BGRA_PREPARE__;
            let bytes = black_box(output);
            checksum += bytes.len() as u64 + u64::from(bytes[0]) + u64::from(bytes[bytes.len() - 1]);
        }
        checksum
    }, samples, warmup);

    let mut fes_text = b"#START\n".to_vec();
    for _ in 0..16 { fes_text.extend_from_slice(b"$0=$0+1\n"); }
    fes_text.extend_from_slice(b"wait 1\n");
    let mut fes = FesInterpreter::new(FesProgram::from_text(&fes_text).unwrap()).unwrap();
    let mut fes_state = ExpressionState::default();
    // Prime interpreter initialization and the first block outside timing.
    black_box(fes.run(&mut fes_state, 64).unwrap());
    fes.resume();
    measure("fes_160000_assignment_statements", 160_000, || {
        fes_state.shared[0] = 0;
        for _ in 0..10_000 {
            assert!(fes.enter_block(black_box(b"START")));
            black_box(fes.run(&mut fes_state, black_box(64)).unwrap());
        }
        assert_eq!(fes_state.shared[0], 160_000);
        fes_state.shared[0] as u64
    }, samples, warmup);

    let mut quad_code = vec![0; 255]; quad_code.push(0x3b);
    let mut quad_vm = Vm::from_program(KcsProgram::from_code(&quad_code, vec![], 0).unwrap()).unwrap();
    measure("particle_vm_10000_quads_256_instruction_budget", 2_560_000, || {
        let mut checksum = 0;
        for _ in 0..10_000 {
            quad_vm.instruction_pointer = 0;
            let mut remaining = 256;
            while remaining > 0 {
                __QUAD_STEP__
                if matches!(step, cs2_script::Step::Halted) { break; }
            }
            assert_eq!(remaining, 0);
            checksum += 256;
        }
        checksum
    }, samples, warmup);

    let text_markup = cs2_renderer::TextMarkup::parse(&"ABCDEFGH".repeat(256),
        cs2_renderer::TextStyle { size: 8, ruby_size: 4, ..Default::default() }).unwrap();
    measure("text_markup_clone_2048_tokens", 10_000, || {
        let mut checksum = 0;
        for _ in 0..10_000 {
            let cloned = black_box(&text_markup).clone();
            checksum += black_box(cloned.tokens().len()) as u64;
            black_box(cloned);
        }
        checksum
    }, samples, warmup);
    let font_bytes = std::fs::read(std::env::var("CS2_BENCHMARK_FONT").unwrap()).unwrap();
    let font = cs2_renderer::FontRasterizer::from_shared_bytes(std::sync::Arc::new(font_bytes), 0).unwrap();
    let text_settings = cs2_renderer::TextLayoutSettings { width: 550, ..Default::default() };
    measure("text_layout_shared_2048_tokens", 50_000, || {
        let mut checksum = 0;
        for _ in 0..50_000 {
            let run = font.layout_cached(black_box(&text_markup), black_box(&text_settings), usize::MAX).unwrap();
            assert_eq!(run.glyphs().len(), 2048);
            checksum += black_box(run.glyphs().len()) as u64;
            black_box(run);
        }
        checksum
    }, samples, warmup);
'''


def run(command: list[str], **kwargs) -> subprocess.CompletedProcess:
    return subprocess.run(command, check=True, **kwargs)


def tree_bytes(path: Path) -> int:
    return sum(file.stat().st_size for file in path.rglob("*") if file.is_file())


def source_hashes(simulator: Path) -> dict[str, str]:
    result = {}
    for crate in CORE:
        for path in sorted((simulator / "crates" / crate).rglob("*")):
            if path.is_file():
                result[path.relative_to(simulator).as_posix()] = hashlib.sha256(path.read_bytes()).hexdigest()
    return result


def player_sources(simulator: Path) -> Path:
    """The optimized player can be relocated without changing the baseline."""
    moved = simulator / "crates/player/src"
    return moved if (moved / "image_manager.rs").is_file() else simulator / "crates/desktop/src"


def dispatch_source(simulator: Path) -> Path:
    player = player_sources(simulator)
    for name in ("script_host.rs", "player_core.rs", "lib.rs"):
        candidate = player / name
        if candidate.is_file() and 'const HEX: &[u8; 16]' in candidate.read_text(encoding="utf-8"):
            return candidate
    raise RuntimeError("cannot locate the actual LoggingHost native evidence block")


def player_main_source(simulator: Path) -> Path:
    player = player_sources(simulator)
    return next(path for name in ("player_core.rs", "lib.rs") if (path := player / name).is_file())


def desktop_hashes(simulator: Path) -> dict[str, str]:
    player = player_sources(simulator)
    paths = [dispatch_source(simulator), player_main_source(simulator)]
    paths += [player / name for name in ("particle_vm.rs", "image_cache_recency.rs", "image_cache_key.rs",
        "image_manager.rs", "fes_image_cache.rs", "resource_workers.rs")]
    paths.append(simulator / "crates/desktop/src/window_pixels.rs")
    return {path.relative_to(simulator).as_posix(): hashlib.sha256(path.read_bytes()).hexdigest()
        for path in paths if path.is_file()}


def verify_desktop_hashes(simulator: Path, expected: dict[str, str], label: str) -> None:
    for name, digest in expected.items():
        if hashlib.sha256((simulator / name).read_bytes()).hexdigest() != digest:
            raise RuntimeError(f"{label} player/platform source changed during the benchmark: {name}")


def rust_item(source: str, signature: str) -> tuple[int, int]:
    """Locate a named whole function, preserving its exact source body."""
    start = source.index(signature)
    brace = source.index("{", start)
    depth = 1
    at = brace + 1
    while depth:
        if source[at] == "{": depth += 1
        elif source[at] == "}": depth -= 1
        at += 1
    return start, at


def hg_decode_module(path: Path) -> str:
    """Retain the production cache/decoder/priority prefetch, omit I/O routing.

    This avoids pulling the JavaScript runtime and desktop host into a decode
    microbenchmark. Visibility changes are the only edits inside timed methods.
    """
    source = path.read_text(encoding="utf-8")
    if "fn decode_shared(" not in source:
        return f"#[path = {quote(path)}] mod fes_image_cache;"
    source = source[:source.index("thread_local! { static CACHE:")]
    source = re.sub(r"^use cs2_runtime::.*\n", "", source, flags=re.MULTILINE)
    source = re.sub(r"^struct Lease .*\n", "", source, flags=re.MULTILINE)
    source = source.replace("leases: VecDeque<Lease>, ", "").replace("leases: VecDeque::new(), ", "")
    begin, end = rust_item(source, "    fn read(&mut self, resources:")
    source = source[:begin] + source[end:]
    source = source.replace("    #[cfg(test)]\n    pub(super) fn decode(", "    pub(super) fn decode(")
    source = source.replace("    fn decode_shared(", "    pub(super) fn decode_shared(")
    return "mod fes_image_cache {\n" + source + "\n}"


def quote(value: str | Path) -> str:
    return json.dumps(str(value).replace("\\", "/"), ensure_ascii=False)


def manifest(simulator: Path) -> str:
    dependencies = "\n".join(
        f"cs2-{crate} = {{ path = {quote(simulator / 'crates' / crate)} }}"
        for crate in ("formats", "renderer", "script"))
    patches = "\n".join(
        f"{vendor.rsplit('-', 1)[0]} = {{ path = {quote(simulator / 'vendor' / vendor)} }}"
        for vendor in VENDORS)
    return f'''[package]
name = "cs2-hotpath-benchmark"
version = "0.0.0"
edition = "2024"
[workspace]
[dependencies]
{dependencies}
anyhow = "1"
flate2 = "1"
[patch.crates-io]
{patches}
[profile.release]
opt-level = 3
debug = 0
debug-assertions = false
overflow-checks = false
incremental = false
lto = false
codegen-units = 16
strip = "symbols"
'''


def logging_block(after: bool, baseline: str, baseline_simulator: Path | None = None) -> str:
    if after:
        source = dispatch_source(ROOT / "simulator").read_text(encoding="utf-8")
    elif baseline_simulator:
        source = dispatch_source(baseline_simulator).read_text(encoding="utf-8")
    else:
        source = run(["git", "show", f"{baseline}:simulator/crates/desktop/src/lib.rs"], cwd=ROOT,
            capture_output=True, text=True, encoding="utf-8").stdout
    # The mock deliberately models just the evidence domain. This spelling
    # substitution preserves the exact production gate and construction work.
    source = source.replace("self.observation.", "self.")
    const = source.index('const HEX: &[u8; 16] = b"0123456789abcdef";')
    gate = source.rfind("        if self.capture_script_evidence {", 0, const)
    start = gate if gate >= 0 and const - gate < 80 else source.rfind("        const HEX:", 0, const + 10)
    end = source.index("        // Keep native event construction", const)
    if start < 0 or end < start:
        raise RuntimeError("cannot locate native diagnostic construction block")
    body = source[start:end]
    return '''#[allow(dead_code)]
struct LogicEvent { frame: u64, kind: String, detail: String }
struct DiagnosticHost { frame: u64, capture_script_evidence: bool, events: Vec<LogicEvent> }
impl DiagnosticHost {
    fn call_diag(&mut self, index: u32, arguments: &[u8]) {
''' + body + "\n    }\n}\n"


def round2_fragments(simulator: Path) -> tuple[str, dict[str, str]]:
    desktop = player_sources(simulator)
    source = player_main_source(simulator).read_text(encoding="utf-8")
    modules = []
    values = {}
    manager = (desktop / "image_manager.rs").read_text(encoding="utf-8")
    for signature in ("pub(crate) fn native_canvas_dimensions(", "fn cache_copy("):
        start = manager.index(signature)
        end = manager.index("\n}", start) + 2
        modules.append(manager[start:end])
    cache_key = desktop / "image_cache_key.rs"
    if cache_key.is_file():
        modules.append(f"#[path = {quote(cache_key)}] mod image_cache_key;")
        values["__IMAGE_LOOKUP__"] = "image_cache_key::lookup(black_box(&cached_frames), name, id).unwrap()"
    else:
        start = manager.index("    fn key(name: &str, id: u32) -> String {")
        end = manager.index("\n    }", start) + 6
        modules.append(manager[start:end].replace("fn key(", "fn legacy_image_key(", 1))
        values["__IMAGE_LOOKUP__"] = "black_box(&cached_frames).get(&legacy_image_key(name, id)).unwrap()"
    if (desktop / "fes_image_cache.rs").is_file():
        modules.append(hg_decode_module(desktop / "fes_image_cache.rs"))
        if (desktop / "resource_workers.rs").is_file():
            modules.append(f"#[path = {quote(desktop / 'resource_workers.rs')}] mod resource_workers;")
        values.update({"__HG_SETUP__": "let mut hg_cache = fes_image_cache::HgFrameCache::default(); let hg_shared = std::sync::Arc::new(hg_bytes.clone());",
            "__HG_DECODE__": "hg_cache.decode(black_box(&hg_bytes).clone(), 0).unwrap()",
            "__HG_SHARED_DECODE__": "hg_cache.decode_shared(black_box(&hg_shared).clone(), 0).unwrap()"})
    else:
        start = source.index("    let file = HgFile::parse(&bytes)", source.index("fn load_fes_hg_image("))
        end = source.index("\n}\n", start)
        modules.append("fn legacy_hg_decode(bytes: Vec<u8>, frame_id: u32) -> anyhow::Result<(RgbaFrame, [i32; 2], [i32; 2])> {\n" + source[start:end] + "\n}\n")
        values.update({"__HG_SETUP__": "", "__HG_DECODE__": "legacy_hg_decode(black_box(&hg_bytes).clone(), 0).unwrap()",
            "__HG_SHARED_DECODE__": "legacy_hg_decode(black_box(&hg_bytes).clone(), 0).unwrap()"})
    window_pixels = simulator / "crates/desktop/src/window_pixels.rs"
    if window_pixels.is_file():
        modules.append(f"#[path = {quote(window_pixels)}] mod window_pixels;")
        values.update({"__BGRA_SETUP__": "let mut bgra = window_pixels::BgraFrame::default();",
            "__BGRA_PREPARE__": "bgra.prepare(black_box(canvas.pixels()), [1920, 1080], black_box(canvas.content_revision())).unwrap()"})
    else:
        start = source.index("    bgra.resize(rgba.len(), 0);", source.index("fn blit_rgba_to_window("))
        end = source.index("\n    let ", start)
        modules.append("fn legacy_bgra(rgba: &[u8], bgra: &mut Vec<u8>) {\n" + source[start:end] + "\n}\n")
        values.update({"__BGRA_SETUP__": "let mut bgra = Vec::new();",
            "__BGRA_PREPARE__": "{ legacy_bgra(black_box(canvas.pixels()), black_box(&mut bgra)); bgra.as_slice() }"})
    script = (simulator / "crates/script/src/lib.rs").read_text(encoding="utf-8")
    values["__QUAD_STEP__"] = (
        "let (step, consumed) = quad_vm.run_budgeted(&mut host, black_box(remaining)).unwrap(); remaining -= consumed;"
        if "pub fn run_budgeted(" in script else
        "let step = quad_vm.run(&mut host, black_box(1)).unwrap(); remaining -= 1;")
    return "\n".join(modules), values


def harness(after: bool, baseline: str, baseline_simulator: Path, round2: bool) -> str:
    simulator = ROOT / "simulator" if after else baseline_simulator
    renderer = (simulator / "crates/renderer/src/lib.rs").read_text(encoding="utf-8")
    script = (simulator / "crates/script/src/lib.rs").read_text(encoding="utf-8")
    recency = player_sources(simulator) / "image_cache_recency.rs"
    indexed_lru = recency.is_file()
    loan_api = "pub fn swap_external_bytes(" in script
    values = {
        "__CANVAS_COMPARE__": "left.content_revision() == right.content_revision()" if "pub fn content_revision(" in renderer else "left.pixels() == right.pixels()",
        "__LRU_MODULE__": f"#[path = {quote(recency)}] mod image_cache_recency;" if indexed_lru else "",
        "__LRU_SETUP__": "let mut recency = image_cache_recency::ImageCacheRecency::default();\n    for key in &keys { recency.touch(key); }" if indexed_lru else "let mut recency: VecDeque<String> = keys.iter().rev().cloned().collect();",
        "__LRU_TOUCH__": "recency.touch(key);" if indexed_lru else "recency.retain(|candidate| candidate != key); recency.push_front(key.clone());",
        "__LOGGING_MODULE__": logging_block(after, baseline, baseline_simulator if round2 else None),
        "__EXTERNAL_ENTER__": "storage_vm.swap_external_bytes(black_box(&mut external)).unwrap();" if loan_api else "storage_vm.bind_external(black_box(&external).clone()).unwrap();",
        "__EXTERNAL_LEAVE__": "storage_vm.swap_external_bytes(black_box(&mut external)).unwrap();" if loan_api else "external.copy_from_slice(&storage_vm.external_bytes().unwrap());",
        "__ROUND2_MODULES__": "", "__ROUND2_WORKLOADS__": "",
    }
    if round2:
        modules, substitutions = round2_fragments(simulator)
        workloads = ROUND2_WORKLOADS
        for old, new in substitutions.items(): workloads = workloads.replace(old, new)
        values.update({"__ROUND2_MODULES__": modules, "__ROUND2_WORKLOADS__": workloads})
    source = RUST_HARNESS
    for old, new in values.items():
        source = source.replace(old, new)
    return source


def summarize(rows: list[dict]) -> dict:
    result = {}
    for name in sorted({row["workload"] for row in rows}):
        timing = [row for row in rows if row["kind"] == "timing" and row["workload"] == name]
        allocation = next(row for row in rows if row["kind"] == "allocation" and row["workload"] == name)
        samples = [row["elapsed_ns"] for row in timing]
        result[name] = {
            "operations_per_sample": timing[0]["operations"],
            "elapsed_ns_samples": samples,
            "median_ns": statistics.median(samples),
            "min_ns": min(samples), "max_ns": max(samples),
            "median_ns_per_operation": statistics.median(samples) / timing[0]["operations"],
            "allocations_per_sample": allocation["allocations"],
            "allocated_bytes_per_sample": allocation["allocated_bytes"],
            "checksums": sorted({row["checksum"] for row in timing}),
        }
    return result


def baseline_checks(simulator: Path, project: Path, target: Path,
    archive: Path, cargo: Path, environment: dict[str, str]) -> dict:
    # The benchmark's resolved lockfile contains just these same core crates
    # and the harness package. Remove that one package for the source workspace.
    lock = (project / "Cargo.lock").read_text(encoding="utf-8")
    lock = re.sub(r'\[\[package\]\]\nname = "cs2-hotpath-benchmark"\n[\s\S]*?(?=\[\[package\]\]|\Z)', "", lock)
    (simulator / "Cargo.lock").write_text(lock, encoding="utf-8")
    test_environment = environment.copy()
    test_environment.update({"CARGO_PROFILE_RELEASE_LTO": "false",
        "CARGO_PROFILE_RELEASE_CODEGEN_UNITS": "16", "CARGO_PROFILE_RELEASE_PANIC": "unwind"})
    cases = {
        "script_lib_and_tests": ["-p", "cs2-script", "--lib", "--tests"],
        "renderer_hg2_fixture": ["-p", "cs2-renderer", "--test", "renderer",
            "hg2_old_and_new_headers_are_inspectable_without_placeholder_pixels", "--", "--exact", "--nocapture"],
    }
    results = {}
    for name, options in cases.items():
        command = [str(cargo), "test", "--offline", "--locked", "--release",
            "--manifest-path", str(simulator / "Cargo.toml"), "--target-dir", str(target), *options]
        print(f"Checking baseline regression status: {name}", flush=True)
        result = subprocess.run(command, cwd=ROOT, env=test_environment, capture_output=True,
            text=True, encoding="utf-8", errors="replace")
        log = archive / f"baseline_{name}.log"
        log.write_text(result.stdout + result.stderr, encoding="utf-8")
        results[name] = {"command": command, "exit_code": result.returncode,
            "failed_tests": re.findall(r"^test (\S+) \.\.\. FAILED", result.stdout, flags=re.MULTILINE),
            "summaries": re.findall(r"^test result:.*", result.stdout, flags=re.MULTILINE),
            "log": str(log)}
    return results


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", default="87d8ce9")
    parser.add_argument("--baseline-dir", type=Path,
        help="compare with an immutable archived workspace snapshot, including local edits")
    parser.add_argument("--font", type=Path, default=Path("C:/Windows/Fonts/arial.ttf"),
        help="round2 font fixture; its exact SHA-256 is recorded")
    parser.add_argument("--samples", type=int, default=7)
    parser.add_argument("--warmup", type=int, default=2)
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--skip-baseline-checks", action="store_true",
        help="skip regression confirmation of already reported baseline failures")
    parser.add_argument("--target-root", type=Path, default=default_target_root())
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    if os.name != "nt":
        parser.error("this benchmark runner currently requires Windows GNU Rust and MinGW GCC")
    if args.samples < 3 or args.warmup < 1:
        parser.error("at least 3 timed samples and 1 warmup are required")
    if args.baseline_dir and not args.skip_baseline_checks:
        parser.error("immutable --baseline-dir requires --skip-baseline-checks")
    if args.baseline_dir and not args.font.is_file():
        parser.error("round2 layout benchmark requires an existing --font TTF fixture")
    if args.output is None:
        args.output = ROOT / ("reports/hotpath_optimization_round2_20261203.json"
            if args.baseline_dir else "reports/hotpath_optimization_20261203.json")
    now = dt.datetime.now(dt.timezone(dt.timedelta(hours=8)))
    stamp = now.strftime("%Y%m%d_%H%M%S_%f")
    archive = ROOT / "archive" / now.strftime("%Y-%m") / f"{stamp}_hotpath_benchmark"
    archive.mkdir(parents=True)
    target_root = args.target_root.resolve()
    if not str(target_root).isascii():
        raise RuntimeError("GNU linker output directory must be ASCII")
    marker = target_root / "workspace.json"
    if not target_root.exists():
        target_root.mkdir()
        marker.write_text(json.dumps({"root": str(ROOT)}, ensure_ascii=True) + "\n", encoding="utf-8")
    if not marker.is_file() or Path(json.loads(marker.read_text(encoding="utf-8"))["root"]).resolve() != ROOT:
        raise RuntimeError("target root is not marked for this workspace")
    target = target_root / f"hotpath_{stamp}"
    target.mkdir()
    target_ownership = {"root": str(ROOT), "archive": str(archive), "name": target.name}
    target_marker = target / "benchmark.json"
    target_marker.write_text(json.dumps(target_ownership, ensure_ascii=True), encoding="utf-8")
    baseline = run(["git", "rev-parse", args.baseline], cwd=ROOT, capture_output=True, text=True).stdout.strip()
    current_head = run(["git", "rev-parse", "HEAD"], cwd=ROOT, capture_output=True, text=True).stdout.strip()
    environment = os.environ.copy()
    cargo = Path.home() / ".cargo/bin/cargo.exe"
    cc_dir = Path("C:/msys64/mingw64/bin")
    environment["PATH"] = os.pathsep.join((str(cargo.parent), str(cc_dir), environment.get("PATH", "")))
    environment["CARGO_INCREMENTAL"] = "0"
    environment["RUSTFLAGS"] = "-C debuginfo=0"
    environment["CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER"] = str(cc_dir / "gcc.exe")
    environment["CS2_BENCHMARK_FONT"] = str(args.font.resolve())
    report = {
        "generated_at": now.isoformat(), "baseline_commit": baseline, "current_head": current_head,
        "current_worktree_modified": True, "archive": str(archive),
        "baseline_kind": "frozen-workspace" if args.baseline_dir else "git-commit",
        "baseline_dir": str(args.baseline_dir.resolve()) if args.baseline_dir else None,
        "profile": {"opt_level": 3, "debug": 0, "lto": False, "incremental": False, "codegen_units": 16},
        "sampling": {"samples": args.samples, "warmup_runs": args.warmup, "statistic": "median", "timed_allocator_counting": False,
            "builds_complete_before_timing": True},
        "scope": "synthetic public core API hot paths; no games, GPU or hardware validation",
        "limitations": [
            "Times are local microbenchmarks, not end-to-end FPS, frame-time P95 or Android results.",
            "Canvas workload uses equal cloned 1080p surfaces. Distinct revisions can still represent equal pixels and conservatively invalidate reuse.",
            "VM workload isolates 1-instruction slicing of 4096 NOPs, not complete scene logic.",
            "External storage workload loans a 1 MiB buffer, writes one byte through the VM, and restores it 256 times; it excludes particle instruction work.",
            "Expression repeats one syntax while changing live variables; cache cold starts and mixed working sets are excluded.",
            "The image recency control isolates recency maintenance. Round2 separately measures the actual cache-key lookup helper, BTreeMap lookup and exact metadata-normalizing shallow frame copy across 2048 mixed-case names and signed IDs; image decoding and insertion are excluded.",
            "Native diagnostic workload compiles the exact construction block extracted from LoggingHost::call with a mock host; it excludes native dispatch and clears events every 1000 calls.",
            "Global allocator has an identical disabled tracking branch during timing; allocation counters are sampled separately after warmup.",
            "Baseline already permits 1920x1080 RGBA: 8294400 bytes < 8 MiB (8388608 bytes). No predecode budget increase is needed.",
            "Existing glyph rendering already has shared Arc paths; do not attribute whole glyph-copy removal to this change.",
            "Round2 FES HG copied-buffer workload includes a fresh encoded allocation and content/collision validation per request. Shared-source workload gives the optimized production decoder its immutable Arc lease; both exclude route/metadata/filesystem work. The original loader requires an owned Vec and redecodes it.",
            "Round2 BGRA workload isolates 128 preparations of an unchanged 1080p frame; no actual window or GPU is opened and the baseline vector is preallocated after warmup.",
            "Round2 FES statement workload re-enters one block of 16 assignments plus wait, preserving the same interpreter and live state for 10000 frames.",
            "Round2 particle dispatch workload contains 255 NOPs plus HALT per quad, with the same 256-instruction budget; it excludes native calls and rendering.",
            "Round2 text workload clones a 2048-token ASCII markup and repeats one fully warmed layout using a hash-recorded system Arial TTF; no font loading or glyph cold start is timed.",
        ],
        "builds": {}, "target": str(target), "target_removed": False,
    }
    if args.baseline_dir:
        report["font_fixture"] = {"path": str(args.font.resolve()),
            "sha256": hashlib.sha256(args.font.read_bytes()).hexdigest(), "bytes": args.font.stat().st_size}
    if args.skip_baseline_checks and not args.baseline_dir and args.output.is_file():
        previous = json.loads(args.output.read_text(encoding="utf-8"))
        if previous.get("baseline_commit") == baseline and previous.get("baseline_regression_checks"):
            report["baseline_regression_checks"] = previous["baseline_regression_checks"]
            report["baseline_regression_checks_reused_from"] = previous["archive"]
    try:
        if args.baseline_dir:
            baseline_simulator = args.baseline_dir.resolve() / "simulator"
            if not (baseline_simulator / "Cargo.toml").is_file():
                raise RuntimeError("baseline workspace snapshot has no simulator/Cargo.toml")
            proof = args.baseline_dir / "snapshot.json"
            if proof.is_file(): report["baseline_snapshot"] = json.loads(proof.read_text(encoding="utf-8"))
        else:
            paths = ["simulator/Cargo.toml", "simulator/Cargo.lock"]
            paths += [f"simulator/crates/{crate}" for crate in CORE]
            paths += [f"simulator/vendor/{vendor}" for vendor in VENDORS]
            payload = run(["git", "archive", baseline, "--", *paths], cwd=ROOT, capture_output=True).stdout
            snapshot = archive / "baseline"
            snapshot.mkdir()
            with tarfile.open(fileobj=io.BytesIO(payload)) as tar:
                for member in tar.getmembers():
                    if not (snapshot / member.name).resolve().is_relative_to(snapshot.resolve()):
                        raise RuntimeError("unsafe baseline archive member")
                tar.extractall(snapshot, filter="data")
            baseline_simulator = snapshot / "simulator"
            workspace_path = baseline_simulator / "Cargo.toml"
            workspace = workspace_path.read_text(encoding="utf-8")
            workspace = re.sub(r"members\s*=\s*\[[\s\S]*?\]", 'members = ["crates/formats", "crates/script", "crates/renderer"]', workspace, count=1)
            workspace = re.sub(r'^wgpu-hal\s*=.*\n', "", workspace, flags=re.MULTILINE)
            workspace_path.write_text(workspace, encoding="utf-8")
        report["toolchain"] = run([str(cargo.parent / "rustc.exe"), "-vV"], env=environment, capture_output=True, text=True).stdout
        report["sources"] = {"baseline": source_hashes(baseline_simulator), "after": source_hashes(ROOT / "simulator")}
        report["lru_helper_sha256"] = hashlib.sha256((player_sources(ROOT / "simulator") / "image_cache_recency.rs").read_bytes()).hexdigest()
        report["logging_block_sha256"] = {
            label: hashlib.sha256(logging_block(label == "after", baseline, baseline_simulator if args.baseline_dir else None).encode()).hexdigest()
            for label in ("baseline", "after")}
        report["desktop_source_sha256"] = desktop_hashes(ROOT / "simulator")
        report["baseline_desktop_source_sha256"] = desktop_hashes(baseline_simulator) if args.baseline_dir else {}
        report["hg_harness_scope"] = {
            "copied_buffer": "production cache decode_shared including fingerprint and exact-byte collision validation; fresh Vec input each operation",
            "shared_source": "production decode_shared with retained Arc encoded source; route/version validation and filesystem reads excluded on both sides",
            "module_extraction": "remove only ResourceIndex route/read/Lease and thread-local load wrapper; keep exact cache, decoder, budgets and priority prefetch code",
            "prefetch": "real production priority workers included; the single-frame fixture has no successor and schedules no jobs",
        }
        for label, simulator in (("baseline", baseline_simulator), ("after", ROOT / "simulator")):
            project = archive / label / "harness"
            (project / "src").mkdir(parents=True)
            (project / "Cargo.toml").write_text(manifest(simulator), encoding="utf-8")
            (project / "src/main.rs").write_text(harness(label == "after", baseline, baseline_simulator, bool(args.baseline_dir)), encoding="utf-8")
            shutil.copy2(simulator / "Cargo.lock", project / "Cargo.lock")
            build_command = [str(cargo), "build", "--offline", "--release", "--manifest-path", str(project / "Cargo.toml"), "--target-dir", str(target), "--jobs", str(args.jobs)]
            print(f"Building {label} core benchmark (incremental disabled)", flush=True)
            start = time.monotonic()
            with (archive / f"{label}_build.log").open("w", encoding="utf-8") as log:
                run(build_command, env=environment, cwd=ROOT, stdout=log, stderr=subprocess.STDOUT)
            report["builds"][label] = {"command": build_command, "seconds": time.monotonic() - start, "target_bytes_observed": tree_bytes(target)}
            shutil.copy2(target / "release/cs2-hotpath-benchmark.exe", target / f"{label}-benchmark.exe")
            if label == "baseline" and not args.skip_baseline_checks:
                report["baseline_regression_checks"] = baseline_checks(
                    simulator, project, target, archive, cargo, environment)
        # Both compilers have exited before any timing sample is collected.
        for label in ("baseline", "after"):
            binary = target / f"{label}-benchmark.exe"
            print(f"Measuring {label}: {args.samples} samples + {args.warmup} warmups", flush=True)
            result = run([str(binary), str(args.samples), str(args.warmup)], env=environment, capture_output=True, text=True, encoding="utf-8")
            (archive / f"{label}_samples.jsonl").write_text(result.stdout, encoding="utf-8")
            rows = [json.loads(line) for line in result.stdout.splitlines() if line.strip()]
            report[label] = summarize(rows)
        if source_hashes(ROOT / "simulator") != report["sources"]["after"]:
            raise RuntimeError("current core sources changed during the benchmark; rerun for a stable comparison")
        if source_hashes(baseline_simulator) != report["sources"]["baseline"]:
            raise RuntimeError("baseline core sources changed during the benchmark")
        verify_desktop_hashes(ROOT / "simulator", report["desktop_source_sha256"], "current")
        verify_desktop_hashes(baseline_simulator, report["baseline_desktop_source_sha256"], "baseline")
        report["source_hashes_verified_after_run"] = True
        report["comparison"] = {}
        for name, before in report["baseline"].items():
            after = report["after"][name]
            if before["checksums"] != after["checksums"]:
                raise RuntimeError(f"semantic checksum differs: {name}")
            report["comparison"][name] = {
                "median_speedup": before["median_ns"] / after["median_ns"],
                "median_time_reduction_percent": (1 - after["median_ns"] / before["median_ns"]) * 100,
                "allocations_reduction": before["allocations_per_sample"] - after["allocations_per_sample"],
                "allocated_bytes_reduction": before["allocated_bytes_per_sample"] - after["allocated_bytes_per_sample"],
                "checksum_match": True,
            }
        report["canvas_model"] = {"dimensions": [1920, 1080], "bytes_per_surface": 8_294_400, "baseline_compared_bytes_per_operation": 0 if args.baseline_dir else 8_294_400, "after_pixel_bytes_compared_per_operation": 0, "revision_bytes_compared_per_operation": 8}
        report["external_storage_model"] = {"bytes_per_loan": 1_048_576,
            "baseline_full_buffer_copies_per_loan": 0 if args.baseline_dir else 3, "after_full_buffer_copies_per_loan": 0,
            "baseline_shared_storage_allocations_per_loan": 0 if args.baseline_dir else 1,
            "after_shared_storage_allocations_per_loan": 0}
        report["status"] = "passed"
    except Exception as cause:
        report["status"] = "failed"
        report["error"] = repr(cause)
        raise
    finally:
        # This invocation owns only this new child, never the user's other caches.
        if (target.resolve().parent != target_root or not target.name.startswith("hotpath_")
            or target.is_symlink() or json.loads(target_marker.read_text(encoding="utf-8")) != target_ownership):
            raise RuntimeError("refusing cleanup outside dedicated benchmark target")
        report["target_bytes_before_cleanup"] = tree_bytes(target)
        shutil.rmtree(target)
        report["target_removed"] = not target.exists()
        report["archive_bytes"] = tree_bytes(archive)
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        print(json.dumps({"status": report.get("status"), "report": str(args.output), "target_removed": report["target_removed"], "temporary_build_bytes_removed": report["target_bytes_before_cleanup"]}, ensure_ascii=True), flush=True)


if __name__ == "__main__":
    main()
