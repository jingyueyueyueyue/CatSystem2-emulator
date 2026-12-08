//! FNV-1a-64 of original isolated x86 output, converted BGRA to RGBA.
//! cs2_full_v401/system/cs2_open.exe, SHA-256
//! 0e1dde51e86e9152d8e1d27b82efb15916cb9f82d23dd30990212fafd96c8b9f.
//! Evidence: archive/2026-12/20261208_transition_repair/20261208_transition_unicorn.py.
// (kind, duration, window, elapsed, reveal, rgba_fnv1a64)
const PE_GOLDENS: &[(u32, u32, u32, u32, bool, u64)] = &[
    (29, 100, 0, 0, false, 0x7d72b18091e6a325),
    (29, 100, 0, 1, false, 0x9c3fc533836c2a75),
    (29, 100, 0, 25, false, 0x466d34b8b6ea1925),
    (29, 100, 0, 50, false, 0xa802bec32fc58f25),
    (29, 100, 0, 75, false, 0x8f3628075c790525),
    (29, 100, 0, 99, false, 0x696bcc17c61e1fd9),
    (29, 100, 0, 100, false, 0x3300466c9d047b25),
    (30, 1, 1, 0, false, 0x7d72b18091e6a325),
    (30, 1, 1, 1, false, 0x2004eb8c6fce7bb9),
    (30, 1, 1, 2, false, 0x3300466c9d047b25),
    (31, 1, 1, 0, false, 0x6054553daa860325),
    (31, 1, 1, 0, true, 0xf70ffb11379ca325),
    (31, 1, 1, 1, false, 0x6054153daa859665),
    (31, 1, 1, 1, true, 0xf70fbb11379c3665),
    (31, 1, 1, 2, false, 0x37bd6df5a1420325),
    (31, 1, 1, 2, true, 0x7d72b18091e6a325),
    (30, 100, 25, 0, false, 0x7d72b18091e6a325),
    (30, 100, 25, 1, false, 0x58ec3691964a8380),
    (30, 100, 25, 50, false, 0x3cbb52c9ca371cb8),
    (30, 100, 25, 100, false, 0x02844df8ef0dd337),
    (30, 100, 25, 112, false, 0x25a5961b13e9814a),
    (30, 100, 25, 125, false, 0x3300466c9d047b25),
    (31, 100, 25, 0, false, 0x6054553daa860325),
    (31, 100, 25, 0, true, 0xf70ffb11379ca325),
    (31, 100, 25, 1, false, 0x6054533daa85ffbf),
    (31, 100, 25, 1, true, 0xf70ff911379c9fbf),
    (31, 100, 25, 50, false, 0xea8b405b69ef1be4),
    (31, 100, 25, 50, true, 0x353ee7d6fe9dc874),
    (31, 100, 25, 100, false, 0x9cbcc09331195212),
    (31, 100, 25, 100, true, 0x3016e4ae9b985cd2),
    (31, 100, 25, 112, false, 0x2f49a0756fd4f07f),
    (31, 100, 25, 112, true, 0x24f617b77cf123cf),
    (31, 100, 25, 125, false, 0x37bd6df5a1420325),
    (31, 100, 25, 125, true, 0x7d72b18091e6a325),
    (30, 255, 256, 0, false, 0x7d72b18091e6a325),
    (30, 255, 256, 1, false, 0x7d72b18091e6a325),
    (30, 255, 256, 127, false, 0x4dce21a0afe1cb8b),
    (30, 255, 256, 255, false, 0x7d3d4c79ff3afae1),
    (30, 255, 256, 383, false, 0xd0638a52f96ee05f),
    (30, 255, 256, 511, false, 0x3300466c9d047b25),
    (31, 255, 256, 0, false, 0x6054553daa860325),
    (31, 255, 256, 0, true, 0xf70ffb11379ca325),
    (31, 255, 256, 1, false, 0x6054553daa860325),
    (31, 255, 256, 1, true, 0xf70ffb11379ca325),
    (31, 255, 256, 127, false, 0x76a6f46a84b231a5),
    (31, 255, 256, 127, true, 0x3a1ccd0ec176f4a5),
    (31, 255, 256, 255, false, 0xa2c6fba32d9da325),
    (31, 255, 256, 255, true, 0x1030eee9abfa2d25),
    (31, 255, 256, 383, false, 0xb288994448720ea5),
    (31, 255, 256, 383, true, 0xab91c375707cdba5),
    (31, 255, 256, 511, false, 0x37bd6df5a1420325),
    (31, 255, 256, 511, true, 0x7d72b18091e6a325),
    (30, 1000, 1, 0, false, 0x7d72b18091e6a325),
    (30, 1000, 1, 1, false, 0x2004eb8c6fce7bb9),
    (30, 1000, 1, 500, false, 0xa802bec32fc58f25),
    (30, 1000, 1, 1000, false, 0xf4f3a8fe80385a29),
    (30, 1000, 1, 1001, false, 0x3300466c9d047b25),
    (31, 1000, 1, 0, false, 0x6054553daa860325),
    (31, 1000, 1, 0, true, 0xf70ffb11379ca325),
    (31, 1000, 1, 1, false, 0x6054153daa859665),
    (31, 1000, 1, 1, true, 0xf70fbb11379c3665),
    (31, 1000, 1, 500, false, 0x6fc2d7ae2de40325),
    (31, 1000, 1, 500, true, 0x4a6933ff50c1a325),
    (31, 1000, 1, 1000, false, 0x635d58d335e30265),
    (31, 1000, 1, 1000, true, 0x9dd899933843a265),
    (31, 1000, 1, 1001, false, 0x37bd6df5a1420325),
    (31, 1000, 1, 1001, true, 0x7d72b18091e6a325),
];

use super::*;

#[test]
fn transition_pixels_match_67_original_x86_samples() -> Result<()> {
    let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos();
    let root = std::env::temp_dir().join(format!("cs2-transition-reference-{nonce}"));
    std::fs::create_dir(&root)?;
    let player = crate::HeadlessPlayer::open_with_save_root(&root, root.join("save"));
    std::fs::remove_dir(&root)?;
    let mut player = player?;
    player.with_host(|host| {
        host.scene.image_handles.insert(101, RgbaFrame::from_rgba8(256, 1, [60, 40, 20, 64].repeat(256))?);
        host.scene.image_handles.insert(102, RgbaFrame::from_rgba8(256, 1, [120, 100, 80, 200].repeat(256))?);
        host.scene.image_handles.insert(103, RgbaFrame::from_rgba8(256, 1,
            (0..=255u8).flat_map(|blue| [0, 0, blue, 255]).collect())?);
        for &(kind, duration, window, elapsed, reveal, expected) in PE_GOLDENS {
            let id = host.create_task_object(kind, 0, b"reference wipe", b"")?;
            let mut record = if is_alpha(kind) {
                vec![duration, 101, 0, 0, 103, 0, 0, 256, 1, u32::from(reveal), 0, 0]
            } else { vec![duration, 101, 0, 0, 102, 0, 0, 103, 0, 0, 256, 1, 0, 0] };
            if matches!(kind, 30 | 31) { record.insert(1, window); }
            let bytes: Vec<_> = record.into_iter().flat_map(u32::to_le_bytes).collect();
            host.apply_transition_command(id, prepare_code(kind), Some(&bytes), &mut 0)?;
            let mut task = host.data_services.transitions.tasks.remove(&id).context("reference preparation did not create work")?;
            task.active = true;
            // Compare the actual sample function, including its explicit end
            // sample. Natural Alpha expiry deliberately publishes prior work.
            let force_end = elapsed >= task.duration;
            host.sample_transition(&mut task, elapsed, force_end, false)?;
            let pixels = task.rendered.as_ref().context("reference sample did not render")?.1.pixels();
            let actual = pixels.iter().fold(0xcbf29ce484222325u64,
                |hash, byte| (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3));
            assert_eq!(actual, expected, "kind={kind} duration={duration} window={window} elapsed={elapsed} reveal={reveal}");
            release(&mut host.data_services.transitions, id);
        }
        Ok(())
    })
}
