//! Builtin FES patch profiles. Each rule remains tied to its exact recovered
//! PE/resource/entry evidence. cs2-patches.json can declare the same typed
//! rules; it cannot introduce unknown native/opcode implementations.
use cs2_runtime::engine_identity_quirks::ReviewedEngine;
use crate::LoggingHost;

pub(super) const REBELLIONS_MESSAGE_FES_SIZE: usize = 3943;
pub(super) const REBELLIONS_MESSAGE_FES_SHA256: &str =
    "4ff3b5efdad654cb1d581f1cde55cd46fdfa4a6918471377e69779d1f5535022";
pub(crate) const REBELLIONS_NOVEL_FES: [(&str, usize, &str); 2] = [
    ("novelwnd01.fes", 3880, "38baff83143a3651fdb675e4aefd2778c31d0d05019c8a13c20d7b0624916490"),
    ("novelwnd01m.fes", 3960, "a6c275bd0db99bb0ca182d1ab4e8ab541fa9c1329797245541340b3620cfdcc5"),
];
pub(super) const REBELLIONS_MESSAGE_PE_SIZE: usize = 4_350_976;
pub(super) const REBELLIONS_MESSAGE_PE_SHA256: &str =
    ReviewedEngine::Rebellions.sha256();
pub(super) const KANMI_MESSAGE_FES_SIZE: usize = 2975;
pub(super) const KANMI_MESSAGE_FES_SHA256: &str =
    "98edd179cca0c4bc511a0dd411745d69c7cd681bbefb2370322abad189ac5639";
pub(super) const KANMI_PE_SHA256: &str =
    ReviewedEngine::KanmiPacked.sha256();
pub(super) const DAYDREAM_MESSAGE_FES: (u64, &str) =
    (3465, "d07bd0cbfa5c4855ef2abc6a4be01847857d0e74e4c19db7f54130df127c3773");
pub(super) const NEKO_MESSAGE_FES_SIZE: usize = 6673;
pub(super) const NEKO_MESSAGE_FES_SHA256: &str =
    "d0ffd1e76683486ea388ed9f60ec454406d7234329149b25d62bdfc00e808dd6";
pub(super) const NEKO_PE_SHA256: &str =
    ReviewedEngine::Nekopara.sha256();
pub(crate) const NEWTON_MESSAGE_FES: (u64, &str) =
    (3333, "61db832ffb40ef1c91f84c78d204fa6fbc9abda55e6116d0b48f19d9cf8cef37");
pub(super) const NEWTON_CINEMA_FES: (u64, &str) =
    (3030, "707cf6541aff274d25f7bfc1647ab9518013dd279fce50a9bc0f7bcc8deddd09");

pub(super) fn is_island_gbk_fes_source(resources: &cs2_runtime::ResourceIndex,
    candidate: &cs2_runtime::ResourceCandidate) -> bool {
    let cs2_runtime::ResourceLocation::Archive { path, .. } = &candidate.location else {
        return false;
    };
    resources.resource_router().is_some_and(|router| router.is_island_chinese_fes(resources, path))
}

pub(super) fn is_rebellions_message_fes_source(resources: &cs2_runtime::ResourceIndex, bytes: &[u8]) -> bool {
    let sha256 = crate::particle_plugin_digest::sha256;
    let expected = if bytes.len() == REBELLIONS_MESSAGE_FES_SIZE {
        Some(REBELLIONS_MESSAGE_FES_SHA256)
    } else {
        REBELLIONS_NOVEL_FES.iter().find_map(|(_, size, sha)| (bytes.len() == *size).then_some(*sha))
    };
    expected.is_some_and(|expected| sha256(bytes) == expected) && is_rebellions_fes_game(resources)
}

pub(super) fn is_rebellions_fes_game(resources: &cs2_runtime::ResourceIndex) -> bool {
    resources.resolve_plain_file("REBELLIONS.exe").ok().flatten()
        .filter(|candidate| candidate.size == REBELLIONS_MESSAGE_PE_SIZE as u64)
        .and_then(|candidate| resources.read_candidate_bounded(candidate, REBELLIONS_MESSAGE_PE_SIZE).ok().flatten())
        .is_some_and(|bytes| ReviewedEngine::Rebellions.matches_sha256(crate::particle_plugin_digest::sha256(&bytes)))
}

pub(super) fn bounded_message_fes_identity(host: &LoggingHost<'_>) -> Option<(u64, &'static str)> {
    use crate::story_semantics::story_trace_15 as labyrinth;
    let source = if ReviewedEngine::KanmiPacked.matches(host.data_services.particle_message_pe_sha256) {
        (KANMI_MESSAGE_FES_SIZE as u64, KANMI_MESSAGE_FES_SHA256)
    } else if ReviewedEngine::Daydream.matches(host.css_task_sha()) {
        DAYDREAM_MESSAGE_FES
    } else if ReviewedEngine::GrisaiaLabyrinth.matches(host.css_task_sha()) {
        (labyrinth::MESWND.0 as u64, labyrinth::MESWND.1)
    } else if ReviewedEngine::Hatsumira.matches(host.css_task_sha()) {
        (6047, crate::story_semantics::story_trace_12::MESWND)
    } else {
        return None;
    };
    (crate::discover_start_entry(host.resources).as_deref() == Some("kcs.int/main.kcs")).then_some(source)
}

pub(super) fn is_neko_message_fes_source(host: &LoggingHost<'_>, bytes: &[u8]) -> bool {
    ReviewedEngine::Nekopara.matches(host.css_task_sha())
        && bytes.len() == NEKO_MESSAGE_FES_SIZE
        && crate::particle_plugin_digest::sha256(bytes) == NEKO_MESSAGE_FES_SHA256
        && crate::discover_start_entry(host.resources).as_deref() == Some("kcs.int/main.kcs")
}

pub(super) fn is_newton_message_host(host: &LoggingHost<'_>) -> bool {
    matches!(host.css_task_sha().and_then(ReviewedEngine::from_sha256), Some(ReviewedEngine::Newton | ReviewedEngine::NewtonLocalized))
}

pub(super) fn newton_message_fes_digest(candidate: &cs2_runtime::ResourceCandidate) -> Option<&'static str> {
    let cs2_runtime::ResourceLocation::Archive { path, .. } = &candidate.location else { return None; };
    if !path.file_name()?.eq_ignore_ascii_case("fes.int") {
        return None;
    }
    let (size, digest) = if candidate.name.eq_ignore_ascii_case("meswnd.fes") {
        NEWTON_MESSAGE_FES
    } else if candidate.name.eq_ignore_ascii_case("cinema.fes")
        || candidate.name.eq_ignore_ascii_case("meswndaa.fes")
    {
        NEWTON_CINEMA_FES
    } else {
        return None;
    };
    (candidate.size == size).then_some(digest)
}

pub(super) fn is_newton_message_fes_source(
    host: &LoggingHost<'_>, candidate: &cs2_runtime::ResourceCandidate, bytes: &[u8],
) -> bool {
    is_newton_message_host(host)
        && newton_message_fes_digest(candidate).is_some_and(|digest| {
            crate::discover_start_entry(host.resources).as_deref() == Some("kcs.int/main.kcs")
                && crate::particle_plugin_digest::sha256(bytes) == digest
        })
}
