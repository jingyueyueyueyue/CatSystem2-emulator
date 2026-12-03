//! Central registry of reviewed executable identities and their proven quirks.
//! Identity is an evidence key, never a version/argument-width inference.
//! Structural registration and receiver proofs must be consulted first.
//! Provenance: original per-operation sources retain their disassembly/resource
//! evidence; particle numbering: 20261116_D_particle669_profiles.json; CSS:
//! css_task_576_F_contracts / css_task_receiver_F_20261117 reports.

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReviewedEngine {
    V401,
    Daydream,
    Newton,
    Island,
    Radio,
    Yukikoi,
    HappinessPlain,
    HappinessPacked,
    HappinessPackedAlternate,
    NewtonLocalized,
    Tsunaban,
    Utate,
    UtateConfiguration,
    Campanella,
    Kamikaze,
    GrisaiaFruit,
    Djibril,
    Legacy9850,
    LegacyB70a,
    LegacyF36f,
    Rebellions,
    IslandLegacy,
    LegacyA540,
    LegacyCfb7,
    GrisaiaLabyrinth,
    GrisaiaEden,
    Kokonatsu,
    Hatsumira,
    Nekopara,
    KanmiPacked,
    Sudden,
    SuddenCompanion,
}

impl ReviewedEngine {
    pub const ALL: &'static [Self] = &[
        Self::V401,
        Self::Daydream,
        Self::Newton,
        Self::Island,
        Self::Radio,
        Self::Yukikoi,
        Self::HappinessPlain,
        Self::HappinessPacked,
        Self::HappinessPackedAlternate,
        Self::NewtonLocalized,
        Self::Tsunaban,
        Self::Utate,
        Self::UtateConfiguration,
        Self::Campanella,
        Self::Kamikaze,
        Self::GrisaiaFruit,
        Self::Djibril,
        Self::Legacy9850,
        Self::LegacyB70a,
        Self::LegacyF36f,
        Self::Rebellions,
        Self::IslandLegacy,
        Self::LegacyA540,
        Self::LegacyCfb7,
        Self::GrisaiaLabyrinth,
        Self::GrisaiaEden,
        Self::Kokonatsu,
        Self::Hatsumira,
        Self::Nekopara,
        Self::KanmiPacked,
        Self::Sudden,
        Self::SuddenCompanion,
    ];
    pub fn from_sha256(sha256: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|identity| identity.sha256() == sha256)
    }
    pub fn matches(self, sha256: Option<&str>) -> bool {
        sha256.is_some_and(|sha256| self.matches_sha256(sha256))
    }
    pub fn matches_sha256(self, sha256: impl AsRef<str>) -> bool {
        self.sha256() == sha256.as_ref()
    }
    /// Only for serialization/provenance or a pre-existing identity boundary.
    pub const fn sha256(self) -> &'static str { match self {
        Self::V401 => "0e1dde51e86e9152d8e1d27b82efb15916cb9f82d23dd30990212fafd96c8b9f",
        Self::Daydream => "1f3288d5fd5408bee4d395faab708aca78c9eeaa6c172dc06dcce09c844ba9d5",
        Self::Newton => "3b359fc2d737d5ceed454d6b65e6e5b5e6dfb4a24cf88ee361df86e454203f18",
        Self::Island => "474cc11d875d7be9df9581f3a55d64698ccf4e760c44013df403cced85e505f1",
        Self::Radio => "4ccb48ad4bb6bfb5a15a45b8e1f2c2e62072cfad9f1487f869561a473770ed94",
        Self::Yukikoi => "63de0e14cd8ce11ad2d68e7ed6076641ff5e5b73d822603cc52764009d812976",
        Self::HappinessPlain => "5869b7d03a636c200f5042f0c3fc37878a362615bf724f58d47aec5eb8b2d44c",
        Self::HappinessPacked => "21dfeb88edafc4bf19226d158e040687738f592282c578740e9d972127938df7",
        Self::HappinessPackedAlternate => "42cdb649a805eb489ccb5964b44b21981918ade062d7900e8386d6e146b20908",
        Self::NewtonLocalized => "6f75ae3877e018de1982a68f1089c127870d895d748c6290dd2ee85cd8daa4de",
        Self::Tsunaban => "72c9c1e7335a92bc2f1c731275a8da34d638d1730b9d5003fb6a8e85fe5b15c8",
        Self::Utate => "a9f8b08713aac278671853b2293a13b2623a122ede9341cb921901b09601cb52",
        Self::UtateConfiguration => "ad70ab1bb00cc8ff9e62a333d12be2e700c1d57880fec0a6b0f8e41cad93f446",
        Self::Campanella => "659d5f069f3c97f69a61e12449cf1510b45e48a10649b9ac6977c2b93d6d28ad",
        Self::Kamikaze => "f6af7437475b8c066be973245aa79688bea510ca1192264add4f1914ebee4c0e",
        Self::GrisaiaFruit => "9f3a5ad0ed22074420685f1e2a3bc92436d68289c7bac854d5f7d7331dc3ef67",
        Self::Djibril => "012c71635932c241cde4df986377516279a50b907166757e89ea7b86ff3f813f",
        Self::Legacy9850 => "985096b6064e35c7f48c080aa9008d67442fc0df7e33fec7210fe13fefc1dc4f",
        Self::LegacyB70a => "b70a802a74c49a5d6f429114f81d878f83e25a4acbcb2778c6f4d5f68528de7b",
        Self::LegacyF36f => "f36f63798eb27b1eb6742c2fe7c3a13f172a249ee6623a12fc79fd8c3dee3cfe",
        Self::Rebellions => "a099ac1cee7af60c8f32869485c9df4aab344b5eb91c1018ae8bb7df2c1f39f3",
        Self::IslandLegacy => "7bd9f6dcc7d62868d4ad9cc68d5580452e71bd907540ec4f993d960d051d2c45",
        Self::LegacyA540 => "a540b1dec1185a63cc68c4d283b6bc99bcce8de219e1bead3b8d113577de4027",
        Self::LegacyCfb7 => "cfb7f74ac3674962a8d982fe7e0ee53b3306fb47362653db794ad6dcb0fcb35d",
        Self::GrisaiaLabyrinth => "ac226c8455eff72114d6b1b9929fae01ac49ba90b8ba579f049f179c4c6dd8d5",
        Self::GrisaiaEden => "c2af2ee9baf4b26a3c2cf8a1c867f15f92b54ad1ac5fac381858046a47818f6c",
        Self::Kokonatsu => "c47c9d883126f641ce07d92eb57b6ac9833fe7495996001c12c68c55b99974d3",
        Self::Hatsumira => "c48d383c335c5b283bb0c17bd9f14b2b8bfef4a2e3d635365157b1c69498df78",
        Self::Nekopara => "c71c5b85e6eca660474f156d96b0021a53a5f05690dd077d7861d72ff5b11adc",
        Self::KanmiPacked => "c264b2465889c78723079a694d2654ef1091253db657a735e92f58b75031aa26",
        Self::Sudden => "35ec21bcfcee0f324206e945eef1c082e35fd8af594ea0e738a46cd941f5b3f3",
        Self::SuddenCompanion => "d158c8915d4982c82badc631b4f92e1f140b246df5929ff2d9924d242c66765c",
    } }
    pub fn legacy_css_identity(self) -> bool {
        matches!(self,
            Self::Campanella | Self::Utate | Self::Kamikaze | Self::Djibril | Self::GrisaiaFruit | Self::Tsunaban | Self::V401 | Self::Nekopara | Self::Island | Self::Yukikoi | Self::Kokonatsu | Self::Radio | Self::Hatsumira | Self::GrisaiaEden | Self::GrisaiaLabyrinth | Self::Newton | Self::NewtonLocalized | Self::Daydream | Self::IslandLegacy | Self::LegacyA540 | Self::LegacyCfb7 | Self::LegacyF36f | Self::LegacyB70a | Self::Legacy9850 | Self::Rebellions | Self::HappinessPlain
        )
    }
    pub fn particle_messages(self) -> Option<ParticleMessageQuirk> {
        let (base, camera_set) = match self {
            Self::V401 => (309, None),
            Self::Daydream => (320, Some(591)),
            Self::Newton => (311, None),
            Self::Island => (304, None),
            Self::Radio => (314, None),
            Self::Yukikoi => (320, Some(591)),
            Self::HappinessPlain => (320, Some(591)),
            Self::NewtonLocalized => (311, None),
            Self::Tsunaban => (265, None),
            Self::Utate => (277, None),
            Self::Kamikaze => (285, None),
            Self::GrisaiaFruit => (285, None),
            Self::Djibril => (287, None),
            Self::Legacy9850 => (265, None),
            Self::LegacyB70a => (292, None),
            Self::LegacyF36f => (297, None),
            Self::Rebellions => (302, None),
            Self::IslandLegacy => (304, None),
            Self::LegacyA540 => (306, None),
            Self::LegacyCfb7 => (314, None),
            Self::GrisaiaLabyrinth => (292, None),
            Self::GrisaiaEden => (297, None),
            Self::Kokonatsu => (306, None),
            Self::Hatsumira => (304, None),
            Self::Nekopara => (314, None),
            _ => return None,
        };
        Some(ParticleMessageQuirk { base, camera_set })
    }
    pub fn css_model_abi(self) -> Option<CssModelAbi> { match self {
        Self::Tsunaban => Some(CssModelAbi::Collada),
        Self::Utate => Some(CssModelAbi::BinaryKxs),
        _ => None,
    } }
    pub fn media_wrapper_abi(self) -> Option<MediaWrapperAbi> { match self {
        Self::V401 => Some(MediaWrapperAbi::Narrow),
        Self::Yukikoi => Some(MediaWrapperAbi::Wide),
        _ => None,
    } }
    pub fn rectangle_copy_abi(self) -> Option<RectangleCopyAbi> { match self {
        Self::V401 => Some(RectangleCopyAbi::V401),
        Self::Yukikoi => Some(RectangleCopyAbi::Yukikoi),
        _ => None,
    } }
    pub fn raster_plane_abi(self) -> Option<RasterPlaneAbi> { match self {
        Self::V401 => Some(RasterPlaneAbi::Narrow),
        Self::Yukikoi => Some(RasterPlaneAbi::Wide),
        _ => None,
    } }
    pub fn hydro_constructor_is_inert(self) -> bool {
        matches!(self, Self::V401 | Self::Yukikoi)
    }
    pub fn legacy_animation_filename(self) -> bool {
        matches!(self, Self::Utate | Self::Tsunaban | Self::Campanella)
    }
    pub fn render_duration_first_draw(self) -> bool {
        matches!(self, Self::V401 | Self::Radio | Self::Djibril | Self::GrisaiaFruit
            | Self::GrisaiaLabyrinth | Self::GrisaiaEden | Self::Daydream | Self::Hatsumira
            | Self::Island | Self::KanmiPacked | Self::Kokonatsu | Self::Nekopara
            | Self::Newton | Self::NewtonLocalized | Self::Yukikoi)
    }
    pub fn render_duration_first_wipe(self) -> bool {
        matches!(self, Self::V401 | Self::Radio | Self::Campanella | Self::Djibril
            | Self::GrisaiaFruit | Self::GrisaiaLabyrinth | Self::GrisaiaEden
            | Self::Daydream | Self::Hatsumira | Self::Island | Self::Kamikaze
            | Self::KanmiPacked | Self::Kokonatsu | Self::Nekopara | Self::Newton
            | Self::NewtonLocalized | Self::Rebellions | Self::SuddenCompanion
            | Self::Tsunaban | Self::Utate | Self::Yukikoi)
    }
    pub fn render_property_message(self) -> Option<u32> { match self {
        Self::V401 => Some(372), Self::Yukikoi => Some(383), _ => None,
    } }
    pub fn frame_effect_abi(self) -> Option<FrameEffectAbi> { match self {
        Self::V401 => Some(FrameEffectAbi::Legacy),
        Self::Yukikoi => Some(FrameEffectAbi::Current), _ => None,
    } }
    pub fn frame_effect_resample(self, kind: u32) -> Option<FrameEffectAbi> {
        // Hatsumira WMosaic uses the recovered format4/32 legacy kernels.
        if self == Self::Hatsumira && kind == 50 { Some(FrameEffectAbi::Legacy) }
        else { self.frame_effect_abi() }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParticleMessageQuirk { pub base: u32, pub camera_set: Option<u32> }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CssModelAbi { Collada, BinaryKxs }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaWrapperAbi { Narrow, Wide }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RectangleCopyAbi { V401, Yukikoi }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RasterPlaneAbi { Narrow, Wide }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameEffectAbi { Legacy, Current }

#[derive(Clone, Copy)]
pub struct ReviewedExecutable {
    pub name: &'static str,
    pub size: u64,
    pub identity: ReviewedEngine,
}
#[derive(Clone, Copy)]
pub enum SoundLoopProducer { Kanmi, Sudden, Utate }
impl SoundLoopProducer {
    pub fn executables(self) -> &'static [ReviewedExecutable] { match self {
        Self::Kanmi => &[ReviewedExecutable {
            name: "\u{5c1a}\u{6709}\u{4f73}\u{5bc6}\u{4f34}\u{604b}\u{5fc3}.exe",
            size: 4_223_965, identity: ReviewedEngine::KanmiPacked,
        }],
        Self::Sudden => &[
            ReviewedExecutable { name: "cs2_cn.exe", size: 3_842_048, identity: ReviewedEngine::SuddenCompanion },
            ReviewedExecutable { name: "cs2.exe", size: 4_929_024, identity: ReviewedEngine::Sudden },
        ],
        Self::Utate => &[ReviewedExecutable {
            name: "UTATEMEGURI.exe", size: 2_993_152, identity: ReviewedEngine::Utate,
        }],
    } }
    pub fn startup_sha256(self) -> &'static str { match self {
        Self::Kanmi => KanmiParticleProducer::STARTUP,
        Self::Sudden => "3294c9b35ec41e6ce157444a637d9529a0cd9876bdfbc126733e8ddc397b76cf",
        Self::Utate => "f3ca86f40e108dd96da7dd031bf8dda23dd4ff1a1b0e1037ee9441a6c7aec3ce",
    } }
}

/// A producer remains a conjunction of exact resources; a packed executable
/// cannot authorize the plain executable's native registration by itself.
pub struct KanmiParticleProducer;
impl KanmiParticleProducer {
    pub const STARTUP: &'static str = "7e11ce11146b4eb4fa27679f6c2547055f08eeff24c8ab122d2d0dfc959128a4";
    pub const SSCRIPT: &'static str = "17de548390b8c2b15a4f413418bbf1b408d6dee6ab830879f09cf305f5c128fd";
    pub fn matches(runtime: &str, startup: &str, sscript: &str) -> bool {
        ReviewedEngine::KanmiPacked.matches_sha256(runtime)
            && startup == Self::STARTUP && sscript == Self::SSCRIPT
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn identity_registry_is_unique_and_keeps_distinct_abis() {
        for (index, identity) in ReviewedEngine::ALL.iter().enumerate() {
            assert_eq!(ReviewedEngine::from_sha256(identity.sha256()), Some(*identity));
            assert!(ReviewedEngine::ALL[index+1..].iter().all(|other| other.sha256() != identity.sha256()));
        }
        assert_eq!(ReviewedEngine::HappinessPacked.particle_messages(), None);
        assert_eq!(ReviewedEngine::HappinessPlain.particle_messages(), Some(ParticleMessageQuirk { base: 320, camera_set: Some(591) }));
        assert_eq!(ReviewedEngine::UtateConfiguration.css_model_abi(), None);
        assert_eq!(ReviewedEngine::Utate.css_model_abi(), Some(CssModelAbi::BinaryKxs));
        assert!(!KanmiParticleProducer::matches(ReviewedEngine::KanmiPacked.sha256(), "unknown", KanmiParticleProducer::SSCRIPT));
        assert!(ReviewedEngine::from_sha256(&"0".repeat(64)).is_none());
    }
}
