//! Built-in, versioned installed-patch profiles. These preserve previously
//! verified package probes; explicit GamePatchManifest declarations override them.
use super::*;

// Probe the actual script codec within each legacy archive. A numbered update
// can also be a Japanese archive, even if it contains a same-named scene.
const GBK_SCENE_ARCHIVES: [(&str, &[&str]); 3] = [
    ("scene.int", &["aft_002.cst", "BLAOP1_END.cst"]),
    ("update01.int", &["op.cst", "com01.cst"]),
    ("update05.int", &["common00.cst", "common01.cst"]),
];
const DAYDREAM_PATCH: (&str, &[&str]) = ("update03.int", &["prologue.cst", "c00_01.cst"]);
pub(super) const CAMPANELLA_GLYPH_PATCH: &str = "update00.int";

impl MountBuilder<'_> {
    pub(super) fn record_builtin_profiles(&mut self) {
        let identity = format!("{:?}", self.router);
        self.router.patch_manifest_sources.push(PatchManifestSource {
            schema_version: 1, id: "cs2-installed-patches-v1".into(),
            source: "builtin://installed-patches/v1".into(),
            sha256: cs2_script::sha256(identity.as_bytes()),
            evidence: "Verified legacy archive-member/codec/font predicates and effective routes".into(),
        });
    }

    pub(super) fn installed_uif_font_family(&self) -> Option<String> {
        let relative = self.base.join("uif_config.json");
        let config = self.index.files().iter()
            .find(|file| physical_path_equal(&file.relative_path, &relative) && file.size <= 64 * 1024)?;
        let mut bytes = Vec::new();
        std::fs::File::open(self.index.root().join(&config.relative_path)).ok()?
            .take(64 * 1024 + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() > 64 * 1024 { return None; }
        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
        let config: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        let substitution = &config["character_substitution"];
        let fonts = &config["font_manager"];
        let creation = &fonts["spoof_creation"];
        if substitution["enable"].as_bool() != Some(true)
            || fonts["enable"].as_bool() != Some(true)
            || creation["enable"].as_bool() != Some(true)
            || !fonts["resource_files"].as_array()?.iter().filter_map(serde_json::Value::as_str)
                .any(|name| self.index.files().iter().any(|file|
                    physical_path_equal(&file.relative_path, &self.base.join(name))))
        {
            return None;
        }
        valid_font_family(creation["override_face"].as_str()?).map(str::to_owned)
    }

    pub(super) fn bind_island_translation(&mut self) {
        for (original, translated, marker) in [
            ("scene.int", "cnscene.int", "BAD_02.cst"),
            ("fes.int", "cnfes.int", "title.fes"),
        ] {
            let Some(chinese) = self.archive_named(translated) else { continue; };
            let Some(japanese) = self.archive_named(original) else { continue; };
            // These archives substitute the original slot, so a partial
            // overlay belongs in the ordinary localization manifest instead.
            let names: BTreeSet<_> = self.index.archives()[chinese].entries.iter()
                .map(|entry| entry.raw_name.to_ascii_lowercase()).collect();
            if !names.contains(marker.to_ascii_lowercase().as_bytes())
                || !self.index.archives()[japanese].entries.iter().all(|entry|
                    names.contains(&entry.raw_name.to_ascii_lowercase()))
            {
                continue;
            }
            let mut mounted = false;
            for slot in &mut self.router.slots {
                if let Some(mount) = &mut slot.archive && mount.archive == japanese {
                    mount.archive = chinese;
                    mounted = true;
                }
            }
            if mounted {
                if translated == "cnscene.int" {
                    self.router.island_chinese_scene = Some(chinese);
                } else {
                    self.router.island_chinese_fes = Some(chinese);
                }
            }
        }
    }

    pub(super) fn archive_named(&self, name: &str) -> Option<usize> {
        let path = self.base.join(name);
        self.index.archives().iter().position(|entry|
            physical_path_equal(&entry.path, &path) && entry.is_readable())
    }

    pub(super) fn archive_scene(&self, archive: usize, member: &str) -> Option<cs2_script::CstDocument> {
        let path = self.index.root().join(&self.index.archives()[archive].path);
        let candidate = self.index.archive_candidates(member).find(|candidate| {
            matches!(&candidate.location, crate::ResourceLocation::Archive { path: source, .. }
                if *source == path)
        })?;
        let bytes = self.index.read_candidate_bounded(candidate, 256 * 1024).ok()??;
        cs2_script::CstDocument::parse(&bytes).ok()
    }

    pub(super) fn gbk_scene_archive(&self, name: &str, probes: &[&str]) -> Option<usize> {
        let archive = self.archive_named(name)?;
        probes.iter().any(|name| {
            let Some(scene) = self.archive_scene(archive, name) else { return false; };
            let dialogue = scene.records.iter().filter(|line| matches!(line.kind, 0x20 | 0x21));
            dialogue.clone().any(|line|
                SHIFT_JIS.decode_without_bom_handling_and_without_replacement(&line.text).is_none())
                && dialogue.into_iter().all(|line|
                    GBK.decode_without_bom_handling_and_without_replacement(&line.text).is_some())
        }).then_some(archive)
    }

    pub(super) fn campanella_patch(&self) -> Option<usize> {
        let patch = self.archive_named(CAMPANELLA_GLYPH_PATCH)?;
        let scene = self.archive_named("scene.int")?;
        let transition = self.archive_scene(patch, "C301_02_end.cst")?;
        let destination = self.archive_scene(scene, "C301_03.cst")?;
        (transition.records.iter().any(|record| record.kind == 0x30 && record.text == b"next C301_03")
            && !destination.records.is_empty()
            && self.index.archives()[patch].entries.iter().any(|entry|
                entry.name.eq_ignore_ascii_case("C301_03.cst") && entry.size == 0))
            .then_some(patch)
    }

    pub(super) fn utate_glyph_patch(&self) -> Option<usize> {
        let archive = self.archive_named("update02.int")?;
        let entries = &self.index.archives()[archive].entries;
        if !entries.iter().any(|entry| entry.name.eq_ignore_ascii_case("01_end.cst"))
            || !entries.iter().all(|entry| entry.name.to_ascii_lowercase().ends_with(".cst"))
        {
            return None;
        }
        let local_file = |name: &str| {
            let path = self.base.join(name);
            self.index.files().iter().find(|file| physical_path_equal(&file.relative_path, &path))
        };
        local_file("UTATEMEGURI.id")?;
        local_file("UtateMeguriSimplifiedChinese.otf")?;
        let config = local_file("uif_config.json")?;
        let mut bytes = Vec::new();
        std::fs::File::open(self.index.root().join(&config.relative_path)).ok()?
            .take(64 * 1024 + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() > 64 * 1024 {
            return None;
        }
        let config: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        let substitutions = &config["character_substitution"];
        let source = substitutions["source_characters"].as_str()?;
        let target = substitutions["target_characters"].as_str()?;
        (substitutions["enable"].as_bool() == Some(true) && !source.is_empty()
            && source.chars().count() == target.chars().count())
            .then_some(archive)
    }


    pub(super) fn bind_builtin_profiles(&mut self) {
        let gbk_archives = GBK_SCENE_ARCHIVES.map(|(name, scenes)| self.gbk_scene_archive(name, scenes));
        let daydream = self.gbk_scene_archive(DAYDREAM_PATCH.0, DAYDREAM_PATCH.1);
        let campanella = self.campanella_patch();
        // This patch replaced the base scene archive on disk. Keep its codec
        // even in Japanese mode so the remaining installed text is readable.
        if let Some(archive) = gbk_archives[0] {
            self.router.localized_scene_encodings.push((archive, LocalizedSceneEncoding::Gbk));
        }
        if self.index.game_language() == GameLanguage::Japanese {
            let disabled = [gbk_archives[1], gbk_archives[2], campanella, self.utate_glyph_patch(), daydream];
            self.router.patches.retain(|mount| !disabled.contains(&Some(mount.archive)));
            return;
        }
        if self.router.localization_font_family.is_none() {
            self.router.localization_font_family = self.installed_uif_font_family();
        }
        self.router.campanella_glyph_patch = campanella;
        let labyrinth_patch = self.base.join(crate::resource::LABYRINTH_PATCH);
        if let Some((archive, entry)) = self.index.archives().iter().enumerate()
            .find(|(_, entry)| entry.is_readable() && physical_path_equal(&entry.path, &labyrinth_patch))
        {
            self.router.patches.insert(0, ArchiveMount {
                archive, path: entry.path.to_string_lossy().encode_utf16().collect(),
            });
            self.router.localized_scene_encodings.push((archive, LocalizedSceneEncoding::Gbk));
        }
        for archive in gbk_archives.into_iter().skip(1).flatten() {
            self.router.localized_scene_encodings.push((archive, LocalizedSceneEncoding::Gbk));
        }
        self.router.daydream_gbk_scene_archive = daydream;

    }
}
