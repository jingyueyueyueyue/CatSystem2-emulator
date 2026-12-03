//! Reviewed per-identity exceptions. No numeric delta or version-only fallback.
//! FES evidence: archive/2026-11/20261117_C_fes_raw_command_evidence.json
//! and archive/2026-11/20261117_C_fes_system_raw_evidence.json.
use crate::engine_identity_quirks::ReviewedEngine;
use super::{FesCommandMap, SoundRegistryAbi};

pub(super) fn sound_registry_abi(sha256: &str) -> Option<SoundRegistryAbi> {
    match ReviewedEngine::from_sha256(sha256)? {
        ReviewedEngine::V401 => Some(SoundRegistryAbi::Narrow),
        ReviewedEngine::Yukikoi => Some(SoundRegistryAbi::WideCharacterCount),
        _ => None,
    }
}
pub(super) fn fes_commands(sha256: &str) -> Option<FesCommandMap> {
    let (commands, system): (&'static [u32], u32) = match ReviewedEngine::from_sha256(sha256)? {
        ReviewedEngine::V401 => (&[
            326, 327, 328, 329, 330, 331, 335, 336, 337, 338, 339, 342, 347, 346,
        ], 332),
        ReviewedEngine::Daydream => (&[
            337, 338, 339, 340, 341, 342, 346, 347, 348, 349, 350, 353, 358, 357,
        ], 343),
        ReviewedEngine::Newton => (&[
            328, 329, 330, 331, 332, 333, 337, 338, 339, 340, 341, 344, 349, 348,
        ], 334),
        ReviewedEngine::Island => (&[
            321, 322, 323, 324, 325, 326, 330, 331, 332, 333, 334, 337, 342, 341,
        ], 327),
        ReviewedEngine::Radio => (&[
            331, 332, 333, 334, 335, 336, 340, 341, 342, 343, 344, 347, 352, 351,
        ], 337),
        ReviewedEngine::Yukikoi => (&[
            337, 338, 339, 340, 341, 342, 346, 347, 348, 349, 350, 353, 358, 357,
        ], 343),
        ReviewedEngine::NewtonLocalized => (&[
            328, 329, 330, 331, 332, 333, 337, 338, 339, 340, 341, 344, 349, 348,
        ], 334),
        // This older registration table has no native882/883 entries.
        ReviewedEngine::GrisaiaLabyrinth => (&[
            309, 310, 311, 312, 313, 314, 318, 319, 320, 321, 322, 325,
        ], 315),
        ReviewedEngine::GrisaiaEden => (&[
            314, 315, 316, 317, 318, 319, 323, 324, 325, 326, 327, 330, 335, 334,
        ], 320),
        ReviewedEngine::Kokonatsu => (&[
            323, 324, 325, 326, 327, 328, 332, 333, 334, 335, 336, 339, 344, 343,
        ], 329),
        ReviewedEngine::Hatsumira => (&[
            321, 322, 323, 324, 325, 326, 330, 331, 332, 333, 334, 337, 342, 341,
        ], 327),
        ReviewedEngine::Nekopara => (&[
            331, 332, 333, 334, 335, 336, 340, 341, 342, 343, 344, 347, 352, 351,
        ], 337),
        _ => return None,
    };
    Some(FesCommandMap::from_commands(commands, system))
}
